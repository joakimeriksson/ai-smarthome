//! Drum Machine: port of `js/drum-processor.js` (10 voice types modelled on
//! the Roland TR-808, 8 channels, 16-step internal sequencer). The JS is the
//! reference; `tests/parity.mjs` renders both and requires them to agree.
//!
//! The 808 does not shape oscillators with envelopes. Almost every voice is a
//! *bridged-T network that rings*: a trigger pulse strikes the circuit, and the
//! decay, the attack shape and the harmonic content all fall out of the
//! network's resonance. Modelling that directly — a two-pole resonator excited
//! by an impulse — is what makes these sound like drums rather than like beeps
//! with a volume curve on them.
//!
//! The metallic voices (both hats, cymbal, cowbell) share one bank of six
//! square-wave oscillators, exactly as the hardware does. That shared source is
//! why they sound like they belong to the same machine, and why noise-based
//! hi-hats never sound like an 808.
//!
//! Port notes: every channel field is held as the number JS arithmetic would
//! coerce it to (`undefined` → NaN, `null` → 0, `true` → 1), except `type`,
//! which the JS compares with `===`/`switch`, so only an integral number
//! selects a voice; anything else renders the "no case" silence the JS does.
//! `Math.min`/`Math.max` propagate NaN ([`jmin`]/[`jmax`]), unlike `f64::min`.
//! `Math.random()` is drawn (via `host::random`) only in `trigger`, six metal
//! phases then the noise seed, in the order the JS draws them.

use dsp::fast_tanh;
use host::{export_engine, random, Ctx, Engine, Outbox, Value};
use std::f64::consts::{FRAC_1_SQRT_2, PI};

const TWO_PI: f64 = 2.0 * PI;
const NUM_CHANNELS: usize = 8;
const NUM_STEPS: usize = 16;

/// The six oscillator frequencies of the 808's metal tone source. These are the
/// machine's fingerprint — inharmonic on purpose, so the sum never settles into
/// a pitch. Every metallic voice is a filtered slice of this bank.
const METAL_FREQS: [f64; 6] = [205.3, 304.4, 369.6, 522.7, 540.0, 800.0];

/// Duty cycle of each metal oscillator.
///
/// A perfect 50% square has only ODD harmonics, and six of them give a comb
/// sparse enough to leave 17 dB notches where the real cymbal measures smooth.
/// The 808's oscillators are Schmitt-trigger relaxation circuits whose charge
/// and discharge legs are not symmetric, so none of them sits at exactly 50% —
/// which puts the even harmonics back and doubles the density of the comb.
const METAL_DUTY: [f64; 6] = [0.478, 0.512, 0.463, 0.529, 0.494, 0.451];

/// The cymbal's own output stage; see the note at the end of its voice.
/// DRIVE is the gain the fit harness applied between the voice and the bus
/// saturation (masterVolume 0.02 x 0.62 x centre pan 0.5), so the fitted
/// timbre is reproduced exactly; OUT sets its level against the rest of the kit.
const CYMBAL_DRIVE: f64 = 0.02 * 0.62 * 0.5;
const CYMBAL_OUT: f64 = 5.5;

/// JS `Math.min`: NaN if either side is NaN.
#[inline(always)]
fn jmin(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a < b {
        a
    } else {
        b
    }
}

/// JS `Math.max`: NaN if either side is NaN.
#[inline(always)]
fn jmax(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a > b {
        a
    } else {
        b
    }
}

/// Store a JS number into a `Uint8Array` slot (ToUint8: truncate, modulo 256).
fn to_u8(n: f64) -> u8 {
    if !n.is_finite() {
        return 0;
    }
    n.trunc().rem_euclid(256.0) as u8
}

/// `obj[key]`, with a missing key as `None` (JS `undefined`).
fn field<'a>(obj: &'a Value, key: &str) -> Option<&'a Value> {
    if obj.has(key) {
        Some(obj.get(key))
    } else {
        None
    }
}

/// JS `Number(x)` where `undefined` is NaN.
fn js_num(v: Option<&Value>) -> f64 {
    v.map_or(f64::NAN, |v| v.num())
}

/// An index a JS array lookup with this value would hit: an integral number.
fn as_index(v: &Value) -> Option<usize> {
    match v {
        Value::Num(n) if *n >= 0.0 && *n == n.trunc() && *n < 1e9 => Some(*n as usize),
        _ => None,
    }
}

/// JS `parseInt(s)` (radix 10, or 16 with an 0x prefix), as an array index.
fn parse_int_index(s: &str) -> Option<usize> {
    let s = s.trim_start();
    let (neg, s) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let (radix, s) = if s.starts_with("0x") || s.starts_with("0X") { (16, &s[2..]) } else { (10, s) };
    let mut val: u64 = 0;
    let mut any = false;
    for c in s.chars() {
        match c.to_digit(radix) {
            Some(d) => {
                any = true;
                val = val.saturating_mul(radix as u64).saturating_add(d as u64);
            }
            None => break,
        }
    }
    // parseInt("-0") is -0, which indexes element 0; any other negative misses.
    if !any || (neg && val != 0) {
        return None;
    }
    usize::try_from(val).ok()
}

// ─── Building blocks ────────────────────────────────────────────────────────

/// Two-pole resonator: strike it with an impulse and it rings at `freq`,
/// decaying to 1/e after `decay` seconds. This stands in for the bridged-T
/// networks behind the kick, snare, toms and rimshot.
#[derive(Clone, Copy)]
struct Resonator {
    sr: f64,
    y1: f64,
    y2: f64,
    a1: f64,
    a2: f64,
    gain: f64,
}

impl Resonator {
    fn new(sr: f64) -> Self {
        Resonator { sr, y1: 0.0, y2: 0.0, a1: 0.0, a2: 0.0, gain: 1.0 }
    }

    fn set(&mut self, freq: f64, decay: f64) {
        let w = TWO_PI * jmin(freq, self.sr * 0.49) / self.sr;
        let r = (-1.0 / (jmax(0.001, decay) * self.sr)).exp();
        self.a1 = 2.0 * r * w.cos();
        self.a2 = -r * r;
        // An impulse into a two-pole rings at about 1/sin(w) times its amplitude —
        // ~128x at 55 Hz. Without this the kick just pins the output stage.
        self.gain = w.sin();
    }

    fn reset(&mut self) {
        self.y1 = 0.0;
        self.y2 = 0.0;
    }

    #[inline(always)]
    fn process(&mut self, x: f64) -> f64 {
        let y = x * self.gain + self.a1 * self.y1 + self.a2 * self.y2;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// Topology-preserving state-variable filter (Zavalishin). Used for every noise
/// and metal path.
///
/// Two reasons for this form rather than the cheaper Chamberlin one: it stays
/// stable all the way to Nyquist — the hi-hats filter at 6–9 kHz, where the
/// Chamberlin version blows up to NaN — and its cutoff stays accurate up there
/// instead of warping downward.
#[derive(Clone, Copy)]
struct Svf {
    ic1: f64,
    ic2: f64,
    a1: f64,
    a2: f64,
    a3: f64,
    k: f64,
    hp: f64,
    bp: f64,
}

impl Svf {
    fn new() -> Self {
        Svf { ic1: 0.0, ic2: 0.0, a1: 0.0, a2: 0.0, a3: 0.0, k: 1.0, hp: 0.0, bp: 0.0 }
    }

    fn set(&mut self, sr: f64, freq: f64, q: f64) {
        let g = (PI * jmin(jmax(freq, 10.0), sr * 0.49) / sr).tan();
        self.k = 1.0 / jmax(0.35, q);
        self.a1 = 1.0 / (1.0 + g * (g + self.k));
        self.a2 = g * self.a1;
        self.a3 = g * self.a2;
    }

    fn reset(&mut self) {
        self.ic1 = 0.0;
        self.ic2 = 0.0;
        self.hp = 0.0;
        self.bp = 0.0;
    }

    /// Returns the highpass; `band()` gives the bandpass from the same pass.
    #[inline(always)]
    fn process(&mut self, x: f64) -> f64 {
        let v3 = x - self.ic2;
        let v1 = self.a1 * self.ic1 + self.a2 * v3;
        let v2 = self.ic2 + self.a2 * self.ic1 + self.a3 * v3;
        self.ic1 = 2.0 * v1 - self.ic1;
        self.ic2 = 2.0 * v2 - self.ic2;
        self.bp = v1;
        self.hp = x - self.k * v1 - v2;
        self.hp
    }

    #[inline(always)]
    fn band(&self) -> f64 {
        self.bp
    }
}

/// Asymmetric soft saturation with a DC blocker.
///
/// A resonator on its own rings as a near-pure sine — for the kick that means
/// 55 Hz and essentially nothing else. But a pure 55 Hz sine has no punch on any
/// speaker that cannot reproduce 55 Hz, which is most of them; what you hear as
/// the weight of an 808 kick is largely its HARMONICS, from which the ear
/// reconstructs a fundamental it never actually receives.
///
/// On the hardware those harmonics come from the transistor stages after the
/// bridged-T network, which clip one half of the wave harder than the other.
/// The squared term below is that asymmetry. It also generates DC, hence the
/// blocker — the even harmonics are wanted, the offset is not.
#[derive(Clone, Copy)]
struct Saturator {
    x1: f64,
    y1: f64,
}

impl Saturator {
    fn new() -> Self {
        Saturator { x1: 0.0, y1: 0.0 }
    }

    fn reset(&mut self) {
        self.x1 = 0.0;
        self.y1 = 0.0;
    }

    #[inline(always)]
    fn process(&mut self, x: f64, drive: f64) -> f64 {
        let s = fast_tanh(x * drive + x * x * drive * 0.6);
        let y = s - self.x1 + 0.9985 * self.y1;
        self.x1 = s;
        self.y1 = y;
        y
    }
}

// ─── Channel parameters ─────────────────────────────────────────────────────

/// One channel's fields, as the voice reads them.
#[derive(Clone, Copy)]
struct Channel {
    /// The `switch (type)` case, or -1 when `type` is not an integral number
    /// 0..=11 (strict equality: no case matches and the voice renders 0).
    ty: i32,
    tone: f64,
    decay: f64,
    color: f64,
    /// `params.blend !== undefined ? params.blend : 0.5`, already resolved.
    blend: f64,
    level: f64,
}

impl Channel {
    const fn new(ty: i32, tone: f64, decay: f64, color: f64, level: f64) -> Self {
        Channel { ty, tone, decay, color, blend: 0.5, level }
    }

    /// `{...c}` of a preset's channel object: absent fields are `undefined`.
    const fn empty() -> Self {
        Channel { ty: -1, tone: f64::NAN, decay: f64::NAN, color: f64::NAN, blend: 0.5, level: f64::NAN }
    }

    /// `this.channels[ch][field] = value` (`None` = `undefined`). Returns the
    /// number `+pan` gives when the field is `pan`.
    fn set(&mut self, field: &str, v: Option<&Value>) -> Option<f64> {
        match field {
            "type" => {
                self.ty = match v {
                    Some(Value::Num(n)) if *n == n.trunc() && *n >= 0.0 && *n <= 11.0 => *n as i32,
                    _ => -1,
                }
            }
            "tone" => self.tone = js_num(v),
            "decay" => self.decay = js_num(v),
            "color" => self.color = js_num(v),
            "blend" => self.blend = v.map_or(0.5, |v| v.num()),
            "level" => self.level = js_num(v),
            "pan" => return Some(js_num(v)),
            _ => {}
        }
        None
    }
}

// ─── Drum voice ─────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
struct DrumVoice {
    sr: f64,
    active: bool,
    time: u32,
    velocity: f64,
    noise_state: i32,

    res1: Resonator,
    res2: Resonator,
    svf1: Svf,
    svf2: Svf,
    svf3: Svf,
    sat: Saturator,

    /// Phases for the shared metal oscillator bank.
    metal: [f64; 6],

    lp_state: f64,

    // Choke envelope: an open hat cut short by a closed one must fade over a
    // few milliseconds, not stop dead, or it clicks.
    choke_gain: f64,
    choking: bool,
    env: f64,
}

impl DrumVoice {
    fn new(sr: f64) -> Self {
        DrumVoice {
            sr,
            active: false,
            time: 0,
            velocity: 0.0,
            noise_state: 0x12345,
            res1: Resonator::new(sr),
            res2: Resonator::new(sr),
            svf1: Svf::new(),
            svf2: Svf::new(),
            svf3: Svf::new(),
            sat: Saturator::new(),
            metal: [0.0; 6],
            lp_state: 0.0,
            choke_gain: 1.0,
            choking: false,
            env: 0.0,
        }
    }

    fn trigger(&mut self, velocity: f64) {
        self.active = true;
        self.time = 0;
        self.velocity = velocity;
        self.choke_gain = 1.0;
        self.choking = false;
        self.env = 1.0;
        self.res1.reset();
        self.res2.reset();
        self.svf1.reset();
        self.svf2.reset();
        self.svf3.reset();
        self.sat.reset();
        // Free-running metal phases on the real machine, so each hit lands on a
        // different part of the beat pattern between the six oscillators. That
        // variation is most of why two consecutive 808 hats never sound identical.
        for m in self.metal.iter_mut() {
            *m = random();
        }
        // `(Math.random() * 0xFFFFFF) | 1`: below 2^24, so the i32 cast is exact.
        self.noise_state = ((random() * 16777215.0) as i32) | 1;
    }

    /// Cut this voice short over ~4 ms (closed hat muting an open one).
    fn choke(&mut self) {
        if self.active {
            self.choking = true;
        }
    }

    /// xorshift32 on JS int32 semantics (`<<` wraps, `>>` is arithmetic).
    #[inline(always)]
    fn noise(&mut self) -> f64 {
        self.noise_state ^= self.noise_state.wrapping_shl(13);
        self.noise_state ^= self.noise_state >> 17;
        self.noise_state ^= self.noise_state.wrapping_shl(5);
        (self.noise_state & 0xFFFF) as f64 / 32768.0 - 1.0
    }

    /// Sum of the six square oscillators, advanced one sample. `ratio` tunes.
    #[inline(always)]
    fn metal_tone(&mut self, ratio: f64) -> f64 {
        let mut sum = 0.0;
        for i in 0..METAL_FREQS.len() {
            self.metal[i] += METAL_FREQS[i] * ratio / self.sr;
            if self.metal[i] >= 1.0 {
                self.metal[i] -= self.metal[i].floor();
            }
            sum += if self.metal[i] < METAL_DUTY[i] { 1.0 } else { -1.0 };
        }
        sum * (1.0 / METAL_FREQS.len() as f64)
    }

    fn process(&mut self, params: &Channel) -> f64 {
        if !self.active {
            return 0.0;
        }

        let t = self.time as f64 / self.sr;
        let first = self.time == 0;
        // A one-sample impulse is the trigger pulse that strikes the network.
        let strike = if first { 1.0 } else { 0.0 };
        self.time = self.time.wrapping_add(1);

        // ACCENT. On the 808 an accented step does not merely get louder — the
        // accent bus opens the voices up, so hits get brighter and snappier too.
        let accent = 0.55 + self.velocity * 0.45;

        let dcy = params.decay;
        let tone = params.tone;
        let color = params.color;
        let sr = self.sr;
        let mut out = 0.0;

        match params.ty {
            0 => {
                // BASS DRUM
                // The 808's kick rings at ~55 Hz for a long time. Its pitch drop is
                // slight — a few percent over the first cycles — unlike the octave-wide
                // sweep of a 909 or an electro kick, which is what makes it sit under
                // a mix instead of announcing itself.
                let decay = 0.015 + dcy * 0.42; // -60 dB at 0.10 s .. 3.0 s, per the kit
                // Retune only while the sweep is moving; after that the coefficients
                // are constant and the resonator just rings.
                if first {
                    self.res1.set(tone * 1.32, decay);
                    self.res2.set(tone * 5.5, 0.006);
                } else if t < 0.06 && (self.time & 15) == 1 {
                    let sweep = 1.0 + 0.32 * (-t / 0.012).exp();
                    self.res1.set(tone * sweep, decay);
                }
                let r = self.res1.process(strike * 0.9);
                let body = self.sat.process(r, 2.0);

                // The attack is the trigger pulse itself passing through the network —
                // a pitched knock with body, not a thin tick. This is the part you hear
                // on a small speaker, so it carries most of the perceived impact.
                let knock = self.res2.process(strike) * (-t / 0.006).exp() * (0.35 + color * 0.9);
                let click = self.noise() * (-t / 0.0014).exp() * color * 0.35;

                out = body * 1.35 + (knock + click) * accent;
            }

            1 => {
                // SNARE DRUM
                // Structure per the service-manual analyses (Werner's circuit model):
                // two bridged-T oscillators an octave apart; the TONE knob is a
                // voltage divider CROSSFADING between them (pitch never moves); the
                // SNAPPY knob only scales the noise, which passes a fixed highpass
                // and a gentle output lowpass. Oscillator tuning varies per unit —
                // ours follows the sampled machine (172/345 Hz), not the schematic's
                // nominal 238/476.
                // COLOR is the panel's SNAPPY: the balance between shell and wires.
                // TONE crossfade: 0 = all fundamental, 1 = all second oscillator.
                let blend = params.blend;
                if first {
                    let body_decay = 0.008 + dcy * 0.028;
                    self.res1.set(tone, body_decay);
                    // The 808 "tak": the second oscillator starts loud and dies much
                    // faster than the fundamental (kit: -4 dB in the first 30 ms,
                    // -22 dB after). Quiet-and-lingering here is what makes a
                    // synthesised snare read as a tom with noise on it.
                    self.res2.set(tone * 2.0, body_decay * 0.35);
                    // Fixed noise highpass — SNAPPY does not move it, only the level.
                    self.svf1.set(sr, 1600.0, 0.8);
                    self.lp_state = 0.0;
                }
                // Shaped like the kick's: the real shell carries real harmonic content
                // (-15 dB at 600 Hz, where an unshaped pair of resonators gives -26).
                let a = self.res1.process(strike) * (1.0 - blend) * 1.2;
                let b = self.res2.process(strike) * blend * 2.5;
                let body = self.sat.process(a + b, 1.9);

                // The wires have their own, longer envelope — they ring on after the
                // shell has stopped, which is the part that reads as "snare".
                let rattle_env = (-t / (0.010 + dcy * 0.045)).exp();
                // Fixed highpass, then a one-pole lowpass standing in for the output
                // buffer — band-limited noise, tilted up, exactly not a narrow band.
                let n = self.noise();
                let hp = self.svf1.process(n);
                self.lp_state += 0.55 * (hp - self.lp_state);
                let rattle = self.lp_state * rattle_env;

                out = body * 1.1 + rattle * (0.12 + color * 3.6) * accent;
            }

            2 => {
                // CLOSED HI-HAT
                // Six squares through a steep highpass — the 808's hat is metal, not
                // noise. TONE tunes the bank, COLOR opens the highpass.
                if first {
                    let hp = 5200.0 + color * 2600.0 * accent;
                    self.svf1.set(sr, hp, 0.7);
                    self.svf2.set(sr, hp * 1.35, 0.7);
                }
                let env = (-t / (0.003 + dcy * 0.032)).exp();
                let metal = self.metal_tone(tone / 300.0);
                let h = self.svf1.process(metal);
                out = self.svf2.process(h) * env * 5.5;
            }

            3 => {
                // OPEN HI-HAT
                // Same source and filter as the closed hat — on the hardware they are
                // literally the same circuit with a longer envelope, which is why the
                // pair sounds coherent. Two-stage decay: a bright ping, then the tail.
                if first {
                    let hp = 4600.0 + color * 2400.0 * accent;
                    self.svf1.set(sr, hp, 0.7);
                    self.svf2.set(sr, hp * 1.35, 0.7);
                }
                let env = 0.45 * (-t / 0.012).exp() + (-t / (0.013 + dcy * 0.073)).exp();
                let metal = self.metal_tone(tone / 300.0);
                let h = self.svf1.process(metal);
                out = self.svf2.process(h) * env * 4.2;
            }

            4 => {
                // HAND CLAP
                // Three fast noise bursts about 10 ms apart, then a decaying tail —
                // through a resonant band near 1 kHz. That resonance is the clap; a
                // flat filter here is what makes most software claps sound like hiss.
                if first {
                    self.svf1.set(sr, 1100.0 + tone * 2.4, 2.2 + color * 2.4);
                }
                let env = if t < 0.026 {
                    let in_burst = t < 0.0028 || (t > 0.009 && t < 0.0118) || (t > 0.018 && t < 0.0208);
                    if in_burst {
                        1.0
                    } else {
                        0.02
                    }
                } else {
                    (-(t - 0.026) / (0.02 + dcy * 0.2)).exp()
                };
                let n = self.noise();
                self.svf1.process(n * env);
                out = self.svf1.band() * 2.2 * accent;
            }

            5 => {
                // TOM
                // Bridged-T body with a short pitch drop, plus a little noise for the
                // head. COLOR is how much skin you hear against the shell.
                // The kit's toms ring longer the lower they are tuned — 0.58 s at the
                // low tom's 90 Hz against 0.30 s at the high tom's 190 Hz. That is what
                // a fixed-Q resonator does, so the decay scales as 1/f rather than
                // being one number for all three.
                let decay = (0.02 + dcy * 0.10) * (110.0 / jmax(40.0, tone));
                // The real pitch drop is slight. A half-octave sweep put the low tom's
                // energy at 130 Hz when the reference peaks at 90.
                if first {
                    // Must run on the first sample: the retune branch below also matches
                    // time===1 (time increments before the check), so an else-if here is
                    // dead code — that latent bug left the skin filter uninitialised.
                    self.res1.set(tone * 1.12, decay);
                    self.svf1.set(sr, tone * 4.0, 1.2);
                } else if t < 0.04 && (self.time & 15) == 1 {
                    self.res1.set(tone * (1.0 + 0.12 * (-t / 0.02).exp()), decay);
                }
                let r = self.res1.process(strike);
                let body = self.sat.process(r, 6.0) * 1.2;
                // Barely any skin, banded at tone*4.
                let n = self.noise();
                let skin = self.svf1.process(n) * (-t / 0.006).exp() * color * 0.05;
                out = body + skin * accent;
            }

            6 => {
                // RIM SHOT
                // Very short, very dry. The real rimshot is BROAD, not two tones: a
                // hump spanning 300 Hz to 4 kHz peaking near 1.9 kHz, with a 450 Hz
                // body that lingers a few milliseconds longer, gone in under 20 ms.
                // High-Q resonators gave two spikes with 20 dB holes between them,
                // which is why this was the worst-fitting voice.
                if first {
                    self.res1.set(tone, 0.005 + dcy * 0.006); // the body that lingers
                    self.svf1.set(sr, 1750.0, 1.4); // the broad click band
                    self.svf2.set(sr, 3400.0, 0.6); // upper shoulder
                }
                let n = self.noise();
                let excite = strike * 5.0 + n * (-t / 0.0016).exp() * 2.2;
                self.svf1.process(excite);
                self.svf2.process(excite);
                let body_r = self.res1.process(strike) * 1.0;
                // Fitted against the kit (npm run drum-fit RS). The body is far quieter
                // than it looks like it should be: the rimshot reads as a click with a
                // pitch in it, not as a low tone, and over-weighting the 440 Hz
                // resonance was most of what made this the worst-fitting voice.
                out = (body_r * 0.35 + self.svf1.band() * 2.8 + self.svf2.band() * 1.0) * 2.0 * accent;
            }

            7 => {
                // COWBELL
                // Two oscillators from the same metal bank the hats use — 540 Hz and
                // 800 Hz — through a band. Sharing the source is what keeps it in the
                // same family as the hats instead of sounding bolted on.
                // The reference is focused on its two oscillators — 600 Hz at -12 dB and
                // 900 Hz at the peak — and is 26 dB down by 3.2 kHz. Passing the raw
                // squares through carried all their harmonics and made it peak up at
                // 3.2 kHz instead, so the band sits between the two fundamentals and a
                // lowpass takes the harmonics off the direct path.
                if first {
                    self.svf1.set(sr, 1180.0, 2.8); // fitted; npm run drum-fit CB
                    self.svf2.set(sr, 1250.0, 0.7);
                }
                let ratio = tone / 540.0;
                let mut sq = 0.0;
                for i in [4usize, 5] {
                    self.metal[i] += METAL_FREQS[i] * ratio / sr;
                    if self.metal[i] >= 1.0 {
                        self.metal[i] -= self.metal[i].floor();
                    }
                    sq += if self.metal[i] < METAL_DUTY[i] { 1.0 } else { -1.0 };
                }
                // The 808 cowbell's attack is percussive, the body sustains briefly.
                let env = 0.6 * (-t / 0.004).exp() + (-t / (0.018 + dcy * 0.17)).exp();
                let shaped = sq * 0.5 * env;
                self.svf1.process(shaped);
                self.svf2.process(shaped);
                // The JS runs svf2 a second time here; reproduced on purpose.
                let lp = shaped - self.svf2.process(shaped); // drop the top harmonics
                out = (self.svf1.band() * 1.6 + lp * 0.10) * 1.5 * accent;
            }

            8 => {
                // CYMBAL
                // The whole metal bank, band-limited and left to ring. Measured from
                // the kit, and the opposite of the obvious guess: the real cymbal's
                // TOP dies fast while its MID rings on. At 8.3 kHz it is 20 dB down
                // after 0.07 s; at 1.4 kHz that takes 1.37 s. So this is a bright
                // strike over a long mid wash, not a shimmer that outlasts the body.
                if first {
                    self.svf1.set(sr, 1500.0, 0.6); // drop the body
                    self.svf2.set(sr, 3000.0, 0.7); // the wash
                    self.svf3.set(sr, 9800.0 + color * 2400.0, 1.2); // the strike
                }
                // Six PERFECT squares give a sparse comb — odd harmonics only — which
                // left notches 25 dB deep where the real cymbal is smooth. The hardware
                // is not that clean: its oscillators drive transistor stages that
                // intermodulate and fill the gaps in. Saturating the bank does the same.
                let m = self.metal_tone(tone / 300.0);
                let metal = self.sat.process(m, 2.4);
                // The two envelopes differ only moderately. Over 1.4 s the top loses
                // about 14 dB RELATIVE to the mid, which works out at tau ~0.35 s
                // against ~0.6 s — not the near-instant top an absolute decay
                // measurement first suggested.
                let strike_env = (-t / (0.05 + dcy * 0.9)).exp();
                let wash_env = (-t / (0.12 + dcy * 0.95)).exp();
                let hp = self.svf1.process(metal);
                self.svf2.process(hp);
                self.svf3.process(hp);
                // The top band needs a lot of gain, and that is not a fudge: six square
                // waves have roughly 45 dB less energy at 8 kHz than at 2.7 kHz, while
                // the real cymbal measures nearly flat between them. The hardware's
                // filter network supplies that lift (fitted: npm run drum-fit CY).
                //
                // Those gains leave the band sum ~25 dB hotter than any other voice.
                // The fit was run at masterVolume 0.02, where the output tanh rounded
                // the strike's peaks just enough — and that rounding is part of the
                // fitted sound. So the cymbal gets its own saturator at exactly the
                // drive the fit heard, then an output gain that sits it with the kit.
                let raw = (self.svf3.band() * (strike_env * 180.0 + wash_env * 12.0)
                    + self.svf2.band() * wash_env * 3.2)
                    * accent;
                out = fast_tanh(raw * CYMBAL_DRIVE) * CYMBAL_OUT;
            }

            10 => {
                // CONGA
                // On the hardware this IS the tom circuit — the panel switches each
                // tom channel between LOW TOM and LOW CONGA. Same bridged-T body, but
                // tuned higher, with a faster strike and essentially no pitch sweep,
                // which is what turns the tom's "doom" into the conga's "tock".
                let decay = (0.008 + dcy * 0.05) * (281.0 / jmax(80.0, tone));
                if first {
                    self.res1.set(tone * 1.03, decay);
                }
                let r = self.res1.process(strike);
                out = self.sat.process(r, 3.0) * 1.5;
            }

            11 => {
                // CLAVES
                // Shares the rimshot circuit on the real machine: one high bridged-T
                // ping near 2.4 kHz with a faint upper partial, gone in ~35 ms. The
                // reference is very clean away from the ping (-49 dB three octaves
                // down); a lone two-pole's skirts are too shallow for that, so the
                // ping also passes through a bandpass at the same frequency, doubling
                // the rolloff.
                if first {
                    self.res1.set(tone, 0.004 + dcy * 0.004);
                    self.res2.set(tone * 1.32, 0.002 + dcy * 0.002);
                    self.svf1.set(sr, tone, 1.2);
                }
                let ping = self.res1.process(strike) + self.res2.process(strike) * 0.15;
                self.svf1.process(ping);
                out = self.svf1.band() * 5.5 * accent;
            }

            9 => {
                // MARACA
                // Noise through a high band, very short. The 808's shaker, useful for
                // the off-beats a hat would crowd. The reference maraca's spectrum
                // rises all the way to 12 kHz, so this sits high and gentle rather
                // than being a band in the middle.
                if first {
                    self.svf1.set(sr, 13000.0 + tone * 5.0, 0.35);
                }
                let env = (-t / (0.0015 + dcy * 0.0115)).exp();
                let n = self.noise();
                out = self.svf1.process(n) * env * 1.3 * accent;
            }

            _ => {}
        }

        // Choke fade — ~4 ms, so a muted open hat stops without a click.
        if self.choking {
            self.choke_gain -= 1.0 / (0.004 * sr);
            if self.choke_gain <= 0.0 {
                self.choke_gain = 0.0;
                self.active = false;
                return 0.0;
            }
            out *= self.choke_gain;
        }

        // Retire the voice on its ENVELOPE, not on the current sample. Reading the
        // instantaneous value switched off anything that oscillates — a 50 Hz kick
        // and every metal voice cross zero constantly — so hits were cut off within
        // a few tens of milliseconds no matter what the decay knob said.
        let a = out.abs();
        self.env = if a > self.env { a } else { self.env + (a - self.env) * 0.0008 };
        if t > 0.05 && self.env < 0.00002 {
            self.active = false;
        } else if t > 6.0 {
            // The 6 s ceiling fades like a choke instead of cutting: a long cymbal
            // is still ringing there, and stopping it dead was a click.
            self.choking = true;
        }

        out * self.velocity
    }
}

// ─── Main processor ─────────────────────────────────────────────────────────

pub struct DrumMachine {
    sr: f64,
    drum_voices: [DrumVoice; NUM_CHANNELS],
    /// One spare voice per channel. A retrigger used to reset the ringing
    /// voice in place, so whatever it was doing stopped dead: a tom re-hit
    /// 60 ms in jumped by 0.95 of its peak in one sample, ten times the
    /// largest step in a clean hit. Now the ringing voice becomes the tail and
    /// fades over the choke's ~4 ms while the new hit starts on the other.
    tails: [DrumVoice; NUM_CHANNELS],
    channels: [Channel; NUM_CHANNELS],

    // Sequencer
    pattern: [[u8; NUM_STEPS]; NUM_CHANNELS],
    playing: bool,
    bpm: f64,
    swing: f64,
    current_step: usize,
    sample_counter: f64,
    samples_per_step: f64,

    master_volume: f64,

    // Equal-power pan gains per channel, recomputed whenever pan is written
    // (the JS caches them against the last pan it saw; same numbers).
    pan_l: [f64; NUM_CHANNELS],
    pan_r: [f64; NUM_CHANNELS],
}

impl DrumMachine {
    fn calc_timing(&mut self) {
        // 16th notes: 4 steps per beat. Kept fractional — the countdown below
        // carries the remainder, so the grid never drifts. Rounding it here lost
        // up to half a sample per step (118 BPM: 15 samples late by bar 4).
        self.samples_per_step = self.sr * 60.0 / (self.bpm * 4.0);
    }

    /// Equal-power pan, scaled so the centre is 0.5 per side — centred voices
    /// keep their level. The old linear law put the centre 3 dB (power) below
    /// the edges, so panning a voice made it louder. `pan` is `+pan`.
    fn pan(&mut self, ch: usize, pan: f64) {
        let p0 = if pan.is_nan() { 0.0 } else { pan }; // `+pan || 0`
        let p = jmin(1.0, jmax(-1.0, p0));
        let th = (p + 1.0) * PI / 4.0;
        self.pan_l[ch] = th.cos() * FRAC_1_SQRT_2;
        self.pan_r[ch] = th.sin() * FRAC_1_SQRT_2;
    }

    /// Hi-hat choke. On the 808 the closed and open hats are one circuit, so a
    /// closed hit mutes a ringing open one. Matched by voice *type* rather than
    /// by channel index, so it still works if the channels are reassigned.
    fn choke_hats(&mut self, ch: usize) {
        if self.channels[ch].ty != 2 {
            return;
        }
        for i in 0..NUM_CHANNELS {
            if i != ch && self.channels[i].ty == 3 {
                self.drum_voices[i].choke();
                self.tails[i].choke();
            }
        }
    }

    /// Strike a channel: hand a still-ringing voice to the tail, then trigger.
    fn hit(&mut self, ch: usize, velocity: f64) {
        if self.drum_voices[ch].active {
            std::mem::swap(&mut self.drum_voices[ch], &mut self.tails[ch]);
            self.tails[ch].choke();
        }
        self.drum_voices[ch].trigger(velocity);
        self.choke_hats(ch);
    }

    /// `this.pattern[ch][s] = msg.pattern[ch] ? (msg.pattern[ch][s] || 0) : 0`
    fn load_pattern(&mut self, pat: &Value) {
        for ch in 0..NUM_CHANNELS {
            let row = pat.idx(ch);
            for s in 0..NUM_STEPS {
                let v = row.idx(s);
                self.pattern[ch][s] = if row.truthy() && v.truthy() { to_u8(v.num()) } else { 0 };
            }
        }
    }
}

impl Engine for DrumMachine {
    fn new(sr: f64) -> Self {
        let mut m = DrumMachine {
            sr,
            drum_voices: [DrumVoice::new(sr); NUM_CHANNELS],
            tails: [DrumVoice::new(sr); NUM_CHANNELS],
            channels: [
                // Tuned near the 808's own voices: 55 Hz kick, 180 Hz snare shell, the
                // metal bank at its native pitch (tone 300 = ratio 1.0). Only the
                // snare has a `blend` field in the JS; the others read `undefined`,
                // which the voice turns into the same 0.5.
                Channel::new(0, 55.0, 0.55, 0.35, 0.9),  // Kick
                Channel::new(1, 172.0, 0.45, 0.55, 0.75), // Snare
                Channel::new(2, 300.0, 0.3, 0.5, 0.55),  // Closed HH
                Channel::new(3, 300.0, 0.5, 0.5, 0.5),   // Open HH
                Channel::new(4, 200.0, 0.5, 0.4, 0.7),   // Clap
                Channel::new(5, 110.0, 0.5, 0.4, 0.7),   // Tom
                Channel::new(6, 436.0, 0.35, 0.5, 0.6),  // Rim
                Channel::new(7, 540.0, 0.45, 0.5, 0.5),  // Cowbell
            ],
            pattern: [[0; NUM_STEPS]; NUM_CHANNELS],
            playing: false,
            bpm: 120.0,
            swing: 0.0,
            current_step: 0,
            sample_counter: 0.0,
            samples_per_step: 0.0,
            master_volume: 0.8,
            pan_l: [0.0; NUM_CHANNELS],
            pan_r: [0.0; NUM_CHANNELS],
        };
        m.calc_timing();
        let pans = [0.0, 0.0, 0.15, 0.15, -0.15, -0.25, 0.2, 0.3];
        for (ch, p) in pans.iter().enumerate() {
            m.pan(ch, *p);
        }
        m
    }

    fn message(&mut self, msg: &Value, _out: &mut Outbox) {
        match msg.get("type").str_or("") {
            "trigger" => {
                if let Some(ch) = as_index(msg.get("channel")) {
                    if ch < NUM_CHANNELS {
                        // `msg.velocity || 1.0`
                        let v = msg.get("velocity");
                        self.hit(ch, if v.truthy() { v.num() } else { 1.0 });
                    }
                }
            }
            "setPattern" => {
                // Set full pattern: msg.pattern = array of 8 arrays of 16 values
                let pat = msg.get("pattern");
                if pat.truthy() {
                    self.load_pattern(pat);
                }
            }
            "setStep" => {
                // A non-integral channel throws in the JS (undefined[step]); a
                // non-integral step is a no-op store on the Uint8Array.
                if let (Some(ch), Some(s)) = (as_index(msg.get("channel")), as_index(msg.get("step"))) {
                    if ch < NUM_CHANNELS && s < NUM_STEPS {
                        self.pattern[ch][s] = to_u8(js_num(field(msg, "value")));
                    }
                }
            }
            "play" => {
                self.playing = true;
                self.current_step = 0;
                self.sample_counter = 0.0;
            }
            "stop" => self.playing = false,
            "param" => {
                // A non-string param throws at `param.startsWith` in the JS.
                let Some(param) = msg.get("param").as_str() else { return };
                let value = field(msg, "value");
                if param == "bpm" {
                    self.bpm = js_num(value);
                    self.calc_timing();
                } else if param == "swing" {
                    self.swing = js_num(value);
                } else if param == "masterVolume" {
                    self.master_volume = js_num(value);
                } else if param.starts_with("ch.") {
                    let mut parts = param.split('.');
                    parts.next();
                    let ch = parts.next().and_then(parse_int_index);
                    let fld = parts.next().unwrap_or("undefined");
                    if let Some(ch) = ch {
                        if ch < NUM_CHANNELS {
                            if let Some(p) = self.channels[ch].set(fld, value) {
                                self.pan(ch, p);
                            }
                        }
                    }
                }
            }
            "preset" => {
                let chans = msg.get("channels");
                if chans.truthy() {
                    // `msg.channels.map(...)` throws on a non-array, aborting the rest.
                    if !chans.is_arr() {
                        return;
                    }
                    // A short array leaves the JS reading `undefined` channels (it
                    // throws in process); keep the old ones there instead.
                    for (ch, c) in chans.arr().iter().take(NUM_CHANNELS).enumerate() {
                        let mut nc = Channel::empty();
                        let mut pan = f64::NAN;
                        for (k, v) in c.fields() {
                            if let Some(p) = nc.set(k, Some(v)) {
                                pan = p;
                            }
                        }
                        self.channels[ch] = nc;
                        self.pan(ch, pan);
                    }
                }
                let pat = msg.get("pattern");
                if pat.truthy() {
                    self.load_pattern(pat);
                }
                let bpm = msg.get("bpm");
                if bpm.truthy() {
                    self.bpm = bpm.num();
                    self.calc_timing();
                }
            }
            _ => {}
        }
    }

    fn process(&mut self, out_l: &mut [f32], out_r: &mut [f32], _ctx: &Ctx, out: &mut Outbox) {
        for s in 0..out_l.len() {
            // Sequencer tick
            if self.playing {
                // The epsilon absorbs float residue from summing fractional steps, so
                // a step that lands exactly on a sample fires on it, not one late.
                if self.sample_counter <= 1e-6 {
                    let step = self.current_step;
                    for ch in 0..NUM_CHANNELS {
                        let v = self.pattern[ch][step];
                        if v != 0 {
                            self.hit(ch, v as f64 / 127.0);
                        }
                    }
                    out.msg("step").num("step", step as f64).end();

                    // Swing delays the off-beat 16ths (odd steps) and leaves the
                    // on-beats on the grid: even->odd is long, odd->even short by the
                    // same amount, so every pair still spans two steps. The old code
                    // lengthened only the odd->even interval — which delayed the
                    // DOWNBEATS, played the off-beat early, and slowed the tempo.
                    // swing 0..0.5 spans straight to 75%, the MPC range.
                    let d = jmin(0.5, jmax(0.0, self.swing)) * self.samples_per_step;
                    let even = step % 2 == 0;
                    self.sample_counter += self.samples_per_step + if even { d } else { -d };
                    self.current_step = (step + 1) % NUM_STEPS;
                }
                self.sample_counter -= 1.0;
            }

            // Mix all drum voices
            let mut l = 0.0;
            let mut r = 0.0;
            for ch in 0..NUM_CHANNELS {
                let c = self.channels[ch];
                let sample = self.drum_voices[ch].process(&c) + self.tails[ch].process(&c);
                l += sample * c.level * self.pan_l[ch];
                r += sample * c.level * self.pan_r[ch];
            }

            // The 808's output stage rounds peaks rather than squaring them off, and
            // that gentle saturation is part of why a loud pattern glues together
            // instead of splintering. Hard clipping here sounded brittle.
            out_l[s] = fast_tanh(l * self.master_volume * 0.62) as f32;
            out_r[s] = fast_tanh(r * self.master_volume * 0.62) as f32;
        }
    }
}

export_engine!(DrumMachine);
