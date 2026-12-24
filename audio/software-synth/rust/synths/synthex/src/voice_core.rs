//! Port of `synthex/packages/engine/src/dsp/voice-core.ts`: one Synthex
//! voice — the single implementation of the per-sample DSP.
//!
//! In the TS this class is shared by the AudioWorklet, the offline renderer
//! (tools/compare) and the tests; here it is the same state machine and the
//! same float arithmetic, in the same order, so that the Rust voice renders
//! what the TypeScript one does sample for sample.
//!
//! No allocation in `render()` — every buffer is created up front.

use crate::adsr::{Adsr, Stage};
use crate::js::{self, clamp};
use crate::lfo::Lfo;
use crate::noise::{PinkNoise, WhiteNoise};
use crate::patch::{GlideMode, LayerPatch, PatchTree, Performance, Wave};
use crate::polyblep::{Core, PolyBlepSaw, PolyBlepSquare, PolyBlepTriangle, SineOsc};
use crate::svf::{svf_coeffs, MultiModeFilter, SvfCoeffs};
use host::Value;
use std::f64::consts::PI;

#[inline]
fn note_to_hz(note: f64) -> f64 {
    440.0 * 2f64.powf((note - 69.0) / 12.0)
}

/// Filter coefficients are recomputed every this many samples. 128 matches the
/// AudioWorklet render quantum, so the offline renderer reproduces the app's
/// modulation stepping exactly (it used to use 32 and was subtly more precise
/// than the thing it was measuring).
pub const COEFF_BLOCK: u32 = 128;

/// Between block boundaries the coefficients are also recomputed as soon as
/// the cutoff has moved this far (semitones) from the note they were computed
/// for. The block cadence alone lets a fast filter envelope outrun the
/// filter: a 2 ms attack is shorter than a block, so the first 128 samples went
/// through a filter still set for the envelope at 0 while the amp envelope had
/// already opened. On Take-off (slot 42, HP12) that was a burst of raw square
/// on every note. The hardware's cutoff follows its envelope continuously;
/// with this bound the engine is never more than half a semitone behind, and
/// slow modulation still costs one coefficient set per block.
pub const CUTOFF_STEP: f64 = 0.5;

/// The amp envelope starts this long (seconds) after note-on; the filter
/// envelope starts at once. On the recording the VCA opens only after the
/// filter envelope has done its fastest attack: Take-off's HP12 does its
/// 2 ms attack and the note starts silent, with nothing of the unfiltered
/// square in its first 2 ms, while the static-filter presets open
/// to full level within half a millisecond once they start. With both
/// envelopes starting together the engine let the square through while the
/// filter was still low: a 1 ms tick 13 dB above the sound, on every note.
pub const AMP_ONSET_DELAY: f64 = 0.0015;

/// Corner (Hz) of the coupling between each oscillator, or the ring modulator's output, and the mixer. The pulse is
/// +-1 with duty pw, so it carries 2 pw - 1 of DC: -0.81 on Electric piano I's 9 % pulse, more than its
/// tone. Unblocked, that DC went through the lowpass and the VCA and came out as a thump under every
/// note (energy below 20 Hz 2 to 5 dB under the total on Brass II, Funky Clav., Electric piano I and the
/// other narrow pulses); the run-through has none (-34 dB and lower on all forty). 5 Hz is an assumed
/// coupling capacitor, not a measured one.
pub const AC_COUPLING_HZ: f64 = 5.0;

/// One instance of every shape per oscillator slot, kept alive so changing
/// `wave` mid-note doesn't reset state for the new shape and we avoid runtime
/// allocations.
struct OscBank {
    saw: PolyBlepSaw,
    square: PolyBlepSquare,
    triangle: PolyBlepTriangle,
    sine: SineOsc,
}

impl OscBank {
    fn new() -> Self {
        OscBank { saw: PolyBlepSaw::new(), square: PolyBlepSquare::new(), triangle: PolyBlepTriangle::new(), sine: SineOsc::new() }
    }

    /// `active(wave)`: the shape's phase/sync state. Noise keeps the sine's
    /// (unused; type-stable). An unknown wave would be `undefined` in the TS
    /// and throw on its first use; here it also reads the sine's.
    #[inline]
    fn active(&mut self, wave: Wave) -> &mut Core {
        match wave {
            Wave::Sawtooth => &mut self.saw.c,
            Wave::Square => &mut self.square.c,
            Wave::Triangle => &mut self.triangle.c,
            Wave::Sine | Wave::Noise | Wave::Other => &mut self.sine.c,
        }
    }

    fn reset_all(&mut self) {
        self.saw.c.reset(0.0);
        self.square.reset(0.0);
        self.triangle.c.reset(0.0);
        self.sine.c.reset(0.0);
    }
}

pub struct VoiceCore {
    tree: PatchTree,
    pub patch: LayerPatch,

    sr: f64,
    bank1: OscBank,
    bank2: OscBank,
    noise_w1: WhiteNoise,
    noise_w2: WhiteNoise,
    noise_p: PinkNoise,

    env1: Adsr,
    env2: Adsr,
    lfo1: Lfo,
    lfo2: Lfo,
    filter: MultiModeFilter,

    current_note: f64,
    target_note: f64,
    velocity: f64,
    pitch_bend_semis: f64,
    joy_x: f64,
    joy_y: f64,
    /// Joystick depths — panel controls, not patch memory (see patch.ts).
    perf: Performance,
    glide_coef: f64,

    // Glide pitch envelope: on note-on, `pitchOffset` is set to the glide
    // amount (semitones) and decays exponentially to 0 each sample. Fed by
    // Panel Glide (glide.amount/time) and the per-osc glides.
    osc1_pitch_offset: f64,
    osc2_pitch_offset: f64,
    osc1_glide_coef: f64,
    osc2_glide_coef: f64,

    // Latched LFO samples used in the block-rate filter coeff computation.
    lfo1_sample: f64,
    lfo2_sample: f64,

    // Carried across render() calls so cross-mod is continuous regardless of
    // how the host chunks its buffers.
    prev_osc1: f64,
    prev_osc2: f64,
    block_phase: u32,
    coeffs: SvfCoeffs,
    /// Cutoff note the current coefficients were computed for.
    coeff_note: f64,
    /// Samples left until the amp envelope is gated on (AMP_ONSET_DELAY).
    amp_gate_in: f64,
    input_atten: f64,
    /// The oscillators' DC, tracked by their output coupling (AC_COUPLING_HZ).
    dc1: f64,
    dc2: f64,
    /// The ring modulator's own DC: its output is coupled like an oscillator's.
    dc_ring: f64,
    dc_coef: f64,
}

impl VoiceCore {
    pub fn new(sample_rate: f64, patch: Value) -> Self {
        // Field initialisers in the TS's order: only the first WhiteNoise draws
        // its seed from Math.random().
        let bank1 = OscBank::new();
        let bank2 = OscBank::new();
        let noise_w1 = WhiteNoise::new_random();
        let noise_w2 = WhiteNoise::new(0xdeadbeefu32 as i32);
        let noise_p = PinkNoise::new(0xfeedfaceu32 as i32);
        let typed = LayerPatch::from_value(&patch);
        let mut v = VoiceCore {
            tree: PatchTree(patch),
            patch: typed,
            sr: sample_rate,
            bank1,
            bank2,
            noise_w1,
            noise_w2,
            noise_p,
            env1: Adsr::new(sample_rate),
            env2: Adsr::new(sample_rate),
            lfo1: Lfo::new(sample_rate),
            lfo2: Lfo::new(sample_rate),
            filter: MultiModeFilter::default(),
            current_note: 60.0,
            target_note: 60.0,
            velocity: 1.0,
            pitch_bend_semis: 0.0,
            joy_x: 0.0,
            joy_y: 0.0,
            perf: Performance::default_perf(),
            glide_coef: 0.0,
            osc1_pitch_offset: 0.0,
            osc2_pitch_offset: 0.0,
            osc1_glide_coef: 0.0,
            osc2_glide_coef: 0.0,
            lfo1_sample: 0.0,
            lfo2_sample: 0.0,
            prev_osc1: 0.0,
            prev_osc2: 0.0,
            block_phase: 0,
            coeffs: svf_coeffs(note_to_hz(84.0), sample_rate, 0.7),
            coeff_note: -1e9,
            amp_gate_in: 0.0,
            input_atten: 1.0,
            dc1: 0.0,
            dc2: 0.0,
            dc_ring: 0.0,
            dc_coef: 1.0 - (-2.0 * PI * AC_COUPLING_HZ / sample_rate).exp(),
        };
        v.compute_glide_coef();
        v
    }

    pub fn idle(&self) -> bool {
        self.env2.stage == Stage::Idle && self.amp_gate_in == 0.0
    }

    // --- Control -------------------------------------------------------------

    pub fn set_patch(&mut self, p: Value) {
        self.patch = LayerPatch::from_value(&p);
        self.tree = PatchTree(p);
        self.compute_glide_coef();
    }

    /// Dot-path parameter write, e.g. `filter.cutoff` or `modMatrix.lfo1ToCutoff`.
    pub fn set_param(&mut self, path: &str, value: Option<&Value>) {
        // The whole typed patch is re-derived from the JSON tree rather than one
        // field written: there is then a single place that applies the TS's
        // coercions to every field, so a param edit and a whole-patch message can
        // never disagree. Measured 2026-12-24: 3.2 us per message in Node (0.9 us
        // of that is the JSON crossing every message pays), so a knob dragged
        // across 8 voices at UI rate costs well under 0.1 % of a core.
        self.tree.set_path(path, value);
        self.patch = LayerPatch::from_value(&self.tree.0);
        if path == "glide.time" || path == "glide.mode" {
            self.compute_glide_coef();
        }
    }

    pub fn set_joy(&mut self, x: f64, y: f64) {
        self.joy_x = x;
        self.joy_y = y;
    }
    pub fn set_performance(&mut self, perf: Performance) {
        self.perf = perf;
    }
    pub fn set_pitch_bend(&mut self, semitones: f64) {
        self.pitch_bend_semis = semitones;
    }

    /// The Synthex has one LFO per layer, running whether or not a key is down; each voice here carries a
    /// copy, and since a silent voice keeps advancing its copy (render), the copies of a layer stay in phase.
    /// The firmware strobes the LFO board's SYNC line, which restarts both the oscillator and the delay ramp,
    /// when a key goes down while no other key of the layer is held, and only if the DELAY knob is off its
    /// stop ($F5FD-$F61B: the layer's gate mask must be empty, and $019F holds "delay byte > $F4" per layer).
    /// So a patch without delay has an LFO that no key ever restarts, and a patch with delay fades its LFO in
    /// once per phrase, not once per note. The voices' owner calls this on every voice of the layer then.
    pub fn sync_lfo(&mut self) {
        self.lfo1.sync(self.patch.lfo1.shape);
    }

    pub fn note_on(&mut self, note: f64, velocity: f64) {
        let from_idle = self.env2.stage == Stage::Idle;
        let mode = self.patch.glide_mode;
        self.target_note = note;
        // Only 'portamento' slides between notes; everything else jumps.
        if !(mode == GlideMode::Portamento && !from_idle) {
            self.current_note = note;
        }
        self.velocity = velocity;

        if from_idle || self.patch.multi_trigger {
            self.env1.note_on();
            self.amp_gate_in = js::max(1.0, js::round(AMP_ONSET_DELAY * self.sr));
        }
        if self.patch.lfo1.sync {
            self.lfo1.trigger();
        }
        if self.patch.lfo2.sync {
            self.lfo2.trigger();
        }
        // Oscillator phases start from 0 only when the voice is silent. A voice
        // that is stolen mid-release, or retriggered legato, keeps its phases
        // like the hardware's free-running oscillators do: a reset while the
        // amp envelope is up is a step in the waveform, i.e. a click.
        if from_idle {
            if !self.patch.osc2.sync {
                self.bank1.reset_all();
            }
            self.bank2.reset_all();
            // The hardware's oscillators run all the time, so their coupling has long settled when a key goes
            // down: start the tracker at the waveform's mean (a pulse's 2 pw - 1), not at 0.
            let p = &self.patch;
            self.dc1 = if p.osc1.wave == Wave::Square { 2.0 * p.osc1.pwm - 1.0 } else { 0.0 };
            self.dc2 = if p.osc2.wave == Wave::Square { 2.0 * p.osc2.pwm - 1.0 } else { 0.0 };
            self.dc_ring = if p.osc2.wave == Wave::Square { self.dc2 } else { self.dc1 * self.dc2 };
        }
        self.compute_glide_coef();

        // Per-osc glide always fires if its amount is set; Panel Glide adds on
        // top for whichever oscillators it is routed to.
        let p = self.patch;
        self.osc1_pitch_offset = p.osc1.glide_amount;
        self.osc2_pitch_offset = p.osc2.glide_amount;
        self.osc1_glide_coef = self.glide_decay_coef(p.osc1.glide_speed);
        self.osc2_glide_coef = self.glide_decay_coef(p.osc2.glide_speed);
        if mode == GlideMode::Glide {
            if p.glide_osc1 {
                self.osc1_pitch_offset += p.glide_amount;
                self.osc1_glide_coef = self.glide_decay_coef(p.glide_time);
            }
            if p.glide_osc2 {
                self.osc2_pitch_offset += p.glide_amount;
                self.osc2_glide_coef = self.glide_decay_coef(p.glide_time);
            }
        }
    }

    pub fn note_off(&mut self) {
        self.env1.note_off();
        if self.amp_gate_in > 0.0 {
            // a note shorter than the delay still sounds
            self.amp_gate_in = 0.0;
            self.env2.note_on();
        }
        self.env2.note_off();
    }

    fn compute_glide_coef(&mut self) {
        let t = js::max(self.patch.glide_time, 0.0001);
        self.glide_coef = 1.0 - (-1.0 / (t * self.sr)).exp();
    }

    /// Per-sample multiplier decaying the Glide pitch offset toward 0 over
    /// `speed` seconds — after that many seconds it is at ~37% of its start.
    fn glide_decay_coef(&self, speed: f64) -> f64 {
        (-1.0 / (js::max(speed, 0.001) * self.sr)).exp()
    }

    // --- Audio ---------------------------------------------------------------

    /// The modulated cutoff, as a MIDI note, from the current modulation sources.
    #[inline]
    fn cutoff_note(&self, env1_level: f64) -> f64 {
        let p = &self.patch;
        let m = &p.mm;
        let base_cutoff_note = 24.0 + p.cutoff * 96.0;
        let cutoff_mod = m.lfo1_to_cutoff * self.lfo1_sample * 60.0 * p.lfo1.depth_b
            + m.lfo2_to_cutoff * self.lfo2_sample * 60.0 * p.lfo2.depth_b
            + m.joy_y_to_cutoff * self.joy_y * 48.0
            // Joystick vertical bend, routed by horizontal position: held toward
            // TO FILTER (right), up opens the filter and down closes it. Held left,
            // the same motion bends pitch instead (see joy_pitch in render()).
            + self.joy_y * self.perf.bend_filt * 60.0 * ((1.0 + self.joy_x) / 2.0)
            // Joystick right: LFO2 → cutoff (wah-wah), depth from TO FILTER slider.
            + js::max(0.0, self.joy_x) * self.perf.lfo2_filt * self.lfo2_sample * 60.0
            + m.vel_to_cutoff * (self.velocity - 0.5) * 60.0
            + p.env_amount * env1_level * 60.0
            + m.env1_to_cutoff * (env1_level - 0.5) * 96.0
            + p.key_track * (self.current_note - 60.0);
        clamp(base_cutoff_note + cutoff_mod, 0.0, 132.0)
    }

    /// Recompute the filter coefficients for `cutoff_note`. Called at the top of
    /// every block, and in between whenever the cutoff has moved more than
    /// CUTOFF_STEP since the last call (see there).
    #[inline]
    fn update_coeffs(&mut self, cutoff_note: f64) {
        self.coeff_note = cutoff_note;
        // Q: 0..1 → 0.5..25. Above ~10 the filter verges on self-oscillation.
        // Q from the panel's resonance. On the recording the resonant peak is 5 to 10 dB (Q 2 to 3) on
        // every preset with the knob between 0.2 and 0.6 (Pianet 0.21, Pan flutes 0.28, Fast decay 0.33,
        // Filtered chorus 0.44, Wash of sound 0.50, Phased sweep 0.57), where a square law gave Q 1.6 to
        // 8.5 and peaks of 12 to 25 dB; the top of the knob still self-oscillates. So: a flat middle and a
        // steep end. (2026-10-31; the old curve was 0.5 + 24.5 r^2.)
        let r = self.patch.resonance;
        let r2 = r * r;
        let r4 = r2 * r2;
        let q = 0.5 + 2.2 * r.powf(0.75) + 22.0 * r4 * r4;
        self.coeffs = svf_coeffs(note_to_hz(cutoff_note), self.sr, q);
        // Drop input as resonance climbs so the peak stays near unity.
        self.input_atten = 1.0 - self.patch.resonance * 0.6;
    }

    /// Render `out.len()` samples into `out`. Safe to call with any chunk size —
    /// coefficient updates are driven by an internal sample counter, so output
    /// does not depend on how the host slices time.
    pub fn render(&mut self, out: &mut [f32]) {
        let p = self.patch;
        let length = out.len();
        if self.idle() {
            out.fill(0.0);
            // The layer's LFOs do not stop with the voice (see sync_lfo).
            self.lfo1.advance(p.lfo1.rate, p.lfo1.shape, p.lfo1.delay, length);
            self.lfo2.advance(p.lfo2.rate, p.lfo2.shape, p.lfo2.delay, length);
            return;
        }

        let m = p.mm;
        let oct1 = 2f64.powf(p.osc1.octave);
        let oct2 = 2f64.powf(p.osc2.octave);
        let ring_enabled = p.ring_mod;
        let cross_mod_amt = p.cross_mod; // OSC1 → OSC2 PWM
        let cross_mod2_amt = p.cross_mod2; // OSC2 → OSC1 PWM
        let detune_semis = p.osc2.detune / 100.0;
        let wave1 = p.osc1.wave;
        let wave2 = p.osc2.wave;
        let lfo1_a = p.lfo1.depth_a;
        let lfo2_a = p.lfo2.depth_a;
        let lfo1_b = p.lfo1.depth_b;
        let lfo2_b = p.lfo2.depth_b;
        let filter_mode = p.filter_mode;
        let sr = self.sr;

        for o in out.iter_mut() {
            let block_start = self.block_phase == 0;
            self.block_phase = (self.block_phase + 1) % COEFF_BLOCK;

            self.current_note += self.glide_coef * (self.target_note - self.current_note);
            if self.amp_gate_in > 0.0 {
                self.amp_gate_in -= 1.0;
                if self.amp_gate_in == 0.0 {
                    self.env2.note_on();
                }
            }

            let e1 = self.env1.step(&p.env_filter);
            let e2 = self.env2.step(&p.env_amp);
            let l1 = self.lfo1.step(p.lfo1.rate, p.lfo1.shape, p.lfo1.delay) * (1.0 + m.joy_x_to_lfo1_depth * self.joy_x);
            let l2 = self.lfo2.step(p.lfo2.rate, p.lfo2.shape, p.lfo2.delay) * (1.0 + m.joy_x_to_lfo2_depth * self.joy_x);
            self.lfo1_sample = l1;
            self.lfo2_sample = l2;

            let cn = self.cutoff_note(e1);
            if block_start || (cn - self.coeff_note).abs() > CUTOFF_STEP {
                self.update_coeffs(cn);
            }

            self.osc1_pitch_offset *= self.osc1_glide_coef;
            self.osc2_pitch_offset *= self.osc2_glide_coef;

            // Joystick (manual §§2-4): horizontal position routes the vertical
            // bend — left bends pitch (±7 st × BEND slider), right moves the
            // cutoff instead, centre splits both. Left also fades LFO2 into pitch.
            let joy_pitch = self.joy_y * self.perf.bend_osc * 7.0 * ((1.0 - self.joy_x) / 2.0)
                + js::max(0.0, -self.joy_x) * self.perf.lfo2_osc * l2 * 2.0;
            let pitch1_mod = m.lfo1_to_osc1_pitch * l1 * 12.0 * lfo1_a
                + m.lfo2_to_osc1_pitch * l2 * 12.0 * lfo2_a
                + joy_pitch
                + self.osc1_pitch_offset;
            let pitch2_mod = m.lfo1_to_osc2_pitch * l1 * 12.0 * lfo1_a
                + m.lfo2_to_osc2_pitch * l2 * 12.0 * lfo2_a
                + m.env1_to_osc2_pitch * (e1 - 0.5) * 24.0
                + joy_pitch
                + self.osc2_pitch_offset;
            let note = self.current_note + self.pitch_bend_semis;
            let f1 = note_to_hz(note + pitch1_mod) * oct1;
            let f2 = note_to_hz(note + pitch2_mod + detune_semis) * oct2;
            let dt1 = js::min(f1 / sr, 0.45);
            let dt2 = js::min(f2 / sr, 0.45);

            let mut pwm1 = p.osc1.pwm
                + m.lfo1_to_osc1_pwm * l1 * 0.45 * lfo1_a
                + m.lfo2_to_osc1_pwm * l2 * 0.45 * lfo2_a
                + cross_mod2_amt * self.prev_osc2 * 0.45;
            let mut pwm2 = p.osc2.pwm
                + m.lfo1_to_osc2_pwm * l1 * 0.45 * lfo1_a
                + m.lfo2_to_osc2_pwm * l2 * 0.45 * lfo2_a
                + cross_mod_amt * self.prev_osc1 * 0.45;
            pwm1 = clamp(pwm1, 0.05, 0.95);
            pwm2 = clamp(pwm2, 0.05, 0.95);

            let mut s1 = match wave1 {
                Wave::Sawtooth => self.bank1.saw.next(dt1),
                Wave::Square => self.bank1.square.next(dt1, pwm1, false),
                Wave::Triangle => self.bank1.triangle.next(dt1),
                Wave::Sine => self.bank1.sine.next(dt1),
                Wave::Noise => self.noise_w1.next(),
                Wave::Other => 0.0,
            };

            // Hard sync: osc1 wrapped between this sample and the next, (1 - phase/dt1)
            // samples from now; osc2 restarts its cycle there, band-limited (polyblep.rs).
            let (osc1_wrapped, osc1_phase) = {
                let a = self.bank1.active(wave1);
                (a.wrapped, a.phase)
            };
            if p.osc2.sync && osc1_wrapped {
                self.bank2.active(wave2).sync(1.0 - osc1_phase / dt1);
            }

            let mut s2 = match wave2 {
                Wave::Sawtooth => self.bank2.saw.next(dt2),
                Wave::Square => self.bank2.square.next(dt2, pwm2, ring_enabled),
                Wave::Triangle => self.bank2.triangle.next(dt2),
                Wave::Sine => self.bank2.sine.next(dt2),
                Wave::Noise => self.noise_w2.next(),
                Wave::Other => 0.0,
            };

            // The ring modulator takes the oscillators as they are; the mixer gets
            // them, and the ring modulator's output, through the coupling, without their DC.
            //
            // The Synthex's ring modulator is digital (board 410CST5800). An oscillator is a counter whose
            // bits pass through XOR gates into the waveform DAC; with RING MOD on, the gates' other input is
            // the other oscillator's output pulse, so the ramp runs backwards while that pulse is high. The
            // pulse comparator behind the DAC then gives pulse(pw) or its mirror image, -pulse(1 - pw):
            //   ring = (A - A') / 2 + s1 (A + A') / 2,   A = pulse(pw), A' = pulse(1 - pw), s1 = OSC1's pulse
            // one amplitude throughout, a part of OSC2 that OSC1 does not touch (none at pw = 0.5, where this
            // is the plain product s1 A), and no DC of its own beyond OSC2's. Multiplying the coupled signals
            // instead (2026-11-10) made the product swell with a narrow pulse's long half (+0.57 / -1.43 at
            // Ring mod.'s 72 %: 8 dB louder for 4 ms of each cycle of a C2, a click 10 ms into every note; the
            // run-through's treble is level within 3 dB there). Which way round OSC1's pulse switches is not
            // read off the sheet; the other waveforms are still the plain product.
            //
            // Cross-mod (the MOD switch into the pulse comparator, 10K / 10K with the PW voltage) does not
            // take the other oscillator's output either but its DAC wave, in front of the comparator: the
            // counter's ramp folded into a triangle by the oscillator's own flip-flop, or, on the ringed
            // oscillator, the ramp as the other pulse flips it. Its polarity is fitted (Metallic, Ring mod.).
            self.prev_osc1 = if wave1 == Wave::Noise { s1 } else { 4.0 * (osc1_phase - 0.5).abs() - 1.0 };
            let osc2_phase = self.bank2.active(wave2).phase;
            if wave2 == Wave::Noise {
                self.prev_osc2 = s2;
            } else if ring_enabled && wave2 == Wave::Square {
                self.prev_osc2 = (if s1 > 0.0 { -1.0 } else { 1.0 }) * (2.0 * osc2_phase - 1.0);
            } else {
                self.prev_osc2 = 4.0 * (osc2_phase - 0.5).abs() - 1.0;
            }
            let mut ring = s1 * s2;
            if ring_enabled && wave2 == Wave::Square {
                let mr = self.bank2.square.mirror;
                ring = (s2 - mr) / 2.0 + s1 * (s2 + mr) / 2.0;
            }
            self.dc_ring += self.dc_coef * (ring - self.dc_ring);
            ring -= self.dc_ring;
            self.dc1 += self.dc_coef * (s1 - self.dc1);
            self.dc2 += self.dc_coef * (s2 - self.dc2);
            s1 -= self.dc1;
            s2 -= self.dc2;

            let noise_sample = if p.noise_pink { self.noise_p.next() } else { self.noise_w2.next() };

            let mut mixed = s1 * p.mix_osc1 + (if ring_enabled { ring * p.mix_osc2 } else { s2 * p.mix_osc2 }) + noise_sample * p.mix_noise;
            mixed *= self.input_atten;

            mixed = self.filter.step(mixed, filter_mode, &self.coeffs);

            let amp_mod = 1.0 + m.lfo1_to_amp * l1 * lfo1_b + m.lfo2_to_amp * l2 * lfo2_b;
            let vel_amp = 1.0 + m.vel_to_amp * (self.velocity - 1.0);
            *o = (mixed * e2 * amp_mod * vel_amp * 0.5) as f32;
        }
    }
}
