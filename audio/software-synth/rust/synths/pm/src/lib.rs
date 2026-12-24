//! Physical Modeling Synth: port of `js/pm-processor.js`. The JS is the
//! reference; `tests/parity.mjs` renders both and requires them to agree.
//!
//! Extended Karplus-Strong (Jaffe & Smith 1983) for plucked, struck and
//! hammered strings, and a bowed string after the STK Bowed model (McIntyre,
//! Schumacher & Woodhouse friction curve, Smith's two-delay waveguide).
//!
//! The string loop, per sample:
//!
//! ```text
//!   delay[N] -> averaging filter (Brightness) -> one-pole lowpass (Damping)
//!            -> dispersion allpasses (Inharm) -> tuning allpass -> gain -> delay
//! ```
//!
//! Every filter in the loop adds phase delay at the fundamental, so the
//! integer length N and the tuning allpass are recomputed each block from the
//! filters' ACTUAL phase delays at f0 — that is what keeps the string in tune
//! whatever the knobs do. The loop gain is likewise solved from the filters'
//! magnitude at f0, so Decay is the fundamental's true T60 in seconds.
//!
//! Measured before the JS rewrite this ports (offline render of every factory
//! preset): decay was applied per trip but computed per sample, so notes rang
//! ~N times too long (180x at C4); the "body" was a pitch-tracking comb whose
//! resonance sat off the harmonic series and dominated the output; Inharm was
//! never read; key-up did nothing; and 8 of 12 presets hard-clipped on a chord.
//!
//! Storage mirrors the JS: the delay lines and the excitation scratch are
//! `Float32Array`s there, so `f32` here, and the output buffers are summed
//! into as `f32` per voice, as `outL[s] += …` does on a `Float32Array`. Every
//! delay line and the excitation scratch are allocated at their maximum
//! length up front; noise comes from `host::random()` in the order the JS
//! draws `Math.random()`.

use dsp::{js_round, FxChain, PI};
use host::{export_engine, random, Ctx, Engine, Outbox, Value};

const NUM_VOICES: usize = 8;
const MAX_DELAY: usize = 4096; // ~12 Hz at 48 kHz
const DISP_STAGES: usize = 8; // stiffness allpasses in the loop
const VOICE_GAIN: f64 = 0.2;
const SILENCE: f64 = 2e-5; // block peak below which a released voice stops

// ─── JS numeric helpers ─────────────────────────────────────────────────────

/// `Math.max(a, b)`: NaN wins.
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
/// `Math.min(a, b)`: NaN wins.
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
/// `x | 0`
fn to_int32(x: f64) -> i32 {
    if !x.is_finite() {
        return 0;
    }
    (x.trunc().rem_euclid(4_294_967_296.0) as u64 as u32) as i32
}
/// `x || d` on a number.
#[inline(always)]
fn or(x: f64, d: f64) -> f64 {
    if x != 0.0 && !x.is_nan() {
        x
    } else {
        d
    }
}
/// `this.voices[i]` exists.
#[inline(always)]
fn voice_index(v: &Value) -> Option<usize> {
    let i = match v {
        Value::Num(n) => *n,
        Value::Str(s) => s.parse::<f64>().unwrap_or(f64::NAN),
        _ => return None,
    };
    if i >= 0.0 && i < NUM_VOICES as f64 && i == i.trunc() {
        Some(i as usize)
    } else {
        None
    }
}

// ─── Filter helpers (all evaluated at the fundamental, w0 rad/sample) ──────

/// Phase delay, in samples, of the two-tap filter b0 + b1·z⁻¹ at w.
fn phase_delay_2tap(b0: f64, b1: f64, w: f64) -> f64 {
    let phi = (-b1 * w.sin()).atan2(b0 + b1 * w.cos());
    -phi / w
}
fn mag_2tap(b0: f64, b1: f64, w: f64) -> f64 {
    (b0 * b0 + b1 * b1 + 2.0 * b0 * b1 * w.cos()).sqrt()
}

/// One-pole lowpass y = (1-p)x + p·y[-1]: phase delay and magnitude at w.
fn phase_delay_one_pole(p: f64, w: f64) -> f64 {
    (p * w.sin()).atan2(1.0 - p * w.cos()) / w
}
fn mag_one_pole(p: f64, w: f64) -> f64 {
    (1.0 - p) / (1.0 - 2.0 * p * w.cos() + p * p).sqrt()
}

/// Phase delay of the first-order allpass (C + z⁻¹)/(1 + C·z⁻¹) at w.
fn phase_delay_allpass(c: f64, w: f64) -> f64 {
    let phi = (-w.sin()).atan2(c + w.cos()) - (-c * w.sin()).atan2(1.0 + c * w.cos());
    -phi / w
}

/// Allpass coefficient whose PHASE DELAY at w equals `d` samples. The usual
/// C = (1-d)/(1+d) is only the DC limit; solving at the fundamental keeps the
/// top of the keyboard in tune too. Delay falls monotonically with C.
fn allpass_coef_for(d: f64, w: f64) -> f64 {
    let (mut lo, mut hi) = (-0.98f64, 0.98f64);
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        if phase_delay_allpass(mid, w) > d {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    (lo + hi) / 2.0
}

/// Bowed-string friction: reflection falls off as the bow slips.
#[inline(always)]
fn bow_table(dv: f64, slope: f64) -> f64 {
    let s = (dv * slope).abs() + 0.75;
    let r = 1.0 / (s * s * s * s);
    if r > 1.0 {
        1.0
    } else {
        r
    }
}

// ─── Parameters ─────────────────────────────────────────────────────────────

/// `this.params`. `color` and `release` are read with `?? default`, so a
/// null there is kept as None.
struct Params {
    exciter: f64,
    color: Option<f64>,
    brightness: f64,
    decay: f64,
    damping: f64,
    release: Option<f64>,
    body_amount: f64,
    body_size: f64,
    pickup: f64,
    inharm: f64,
    stereo_width: f64,
    master_volume: f64,
    pitch_bend: f64,
    pitch_bend_range: f64,
}

impl Params {
    fn set(&mut self, key: &str, v: &Value) {
        let opt = |v: &Value| if v.is_null() { None } else { Some(v.num()) };
        match key {
            "exciter" => self.exciter = v.num(),
            "color" => self.color = opt(v),
            "brightness" => self.brightness = v.num(),
            "decay" => self.decay = v.num(),
            "damping" => self.damping = v.num(),
            "release" => self.release = opt(v),
            "bodyAmount" => self.body_amount = v.num(),
            "bodySize" => self.body_size = v.num(),
            "pickup" => self.pickup = v.num(),
            "inharm" => self.inharm = v.num(),
            "stereoWidth" => self.stereo_width = v.num(),
            "masterVolume" => self.master_volume = v.num(),
            "pitchBend" => self.pitch_bend = v.num(),
            "pitchBendRange" => self.pitch_bend_range = v.num(),
            _ => {}
        }
    }
    fn color(&self) -> f64 {
        self.color.unwrap_or(0.5)
    }
    fn release(&self) -> f64 {
        self.release.unwrap_or(0.3)
    }
    fn bend(&self) -> f64 {
        2f64.powf(or(self.pitch_bend, 0.0) * or(self.pitch_bend_range, 2.0) / 12.0)
    }
}

// ─── String voice ───────────────────────────────────────────────────────────

struct KsVoice {
    sr: f64,
    active: bool,
    released: bool,
    note: f64,
    velocity: f64,
    freq: f64,
    bowed: bool,

    delay: Vec<f32>,
    delay_len: usize,
    write_idx: usize,

    lp_y: f64,                  // damping lowpass state
    disp_x: [f64; DISP_STAGES], // stiffness allpass states
    disp_y: [f64; DISP_STAGES],
    ap_x: f64, // tuning allpass
    ap_y: f64,
    dc_x: f64, // DC blocker
    dc_y: f64,

    // Bowed string: nut side and bridge side of the bow.
    neck: Vec<f32>,
    bridge: Vec<f32>,
    neck_idx: usize,
    bridge_idx: usize,
    neck_out: f64,
    bridge_out: f64,
    bow_filt: f64,
    bow_vel: f64,
    time: f64,
    quiet: f64,
}

impl KsVoice {
    fn new(sr: f64) -> Self {
        KsVoice {
            sr,
            active: false,
            released: false,
            note: 0.0,
            velocity: 0.0,
            freq: 440.0,
            bowed: false,
            delay: vec![0.0; MAX_DELAY],
            delay_len: 100,
            write_idx: 0,
            lp_y: 0.0,
            disp_x: [0.0; DISP_STAGES],
            disp_y: [0.0; DISP_STAGES],
            ap_x: 0.0,
            ap_y: 0.0,
            dc_x: 0.0,
            dc_y: 0.0,
            neck: vec![0.0; MAX_DELAY],
            bridge: vec![0.0; MAX_DELAY],
            neck_idx: 0,
            bridge_idx: 0,
            neck_out: 0.0,
            bridge_out: 0.0,
            bow_filt: 0.0,
            bow_vel: 0.0,
            time: 0.0,
            quiet: 0.0,
        }
    }

    /// `exc` stands in for the JS's `new Float32Array(N)`, preallocated at
    /// MAX_DELAY.
    fn note_on(&mut self, note: f64, velocity: f64, p: &Params, exc: &mut [f32]) {
        let was_active = self.active;
        self.active = true;
        self.released = false;
        self.note = note;
        self.velocity = velocity / 127.0;
        self.freq = 440.0 * 2f64.powf((note - 69.0) / 12.0);
        self.bowed = to_int32(p.exciter) == 2;
        self.time = 0.0;
        self.quiet = 0.0;

        if self.bowed {
            self.neck.fill(0.0);
            self.bridge.fill(0.0);
            self.neck_idx = 0;
            self.bridge_idx = 0;
            self.neck_out = 0.0;
            self.bridge_out = 0.0;
            self.bow_filt = 0.0;
            self.bow_vel = 0.0;
            self.dc_x = 0.0;
            self.dc_y = 0.0;
            return;
        }

        // Loop length for the current settings; refined every block.
        let len = jmax(2.0, jmin((MAX_DELAY - 2) as f64, (self.sr / self.freq).floor() - 1.0));
        if len.is_nan() {
            // The JS throws on `new Float32Array(NaN)` a few lines on; this
            // leaves the loop untouched instead.
            return;
        }
        self.delay_len = len as usize;
        let n = self.delay_len;

        // A retriggered string keeps a little of what it was doing — clearing
        // the loop outright is an audible click.
        if was_active {
            for d in self.delay.iter_mut() {
                *d = (*d as f64 * 0.25) as f32;
            }
        } else {
            self.delay.fill(0.0);
            self.lp_y = 0.0;
            self.ap_x = 0.0;
            self.ap_y = 0.0;
            self.dc_x = 0.0;
            self.dc_y = 0.0;
            self.disp_x = [0.0; DISP_STAGES];
            self.disp_y = [0.0; DISP_STAGES];
        }

        // Harder playing is brighter, as on any real string.
        let color = jmin(1.0, jmax(0.0, p.color() + (self.velocity - 0.6) * 0.4));
        let exc = &mut exc[..n];
        exc.fill(0.0);
        let ty = to_int32(p.exciter);
        if ty == 0 {
            // Pluck: a period of noise, lowpassed by Color.
            let a = 0.08 + 0.92 * color * color;
            let mut y = 0.0f64;
            for e in exc.iter_mut() {
                y += a * ((random() * 2.0 - 1.0) - y);
                *e = y as f32;
            }
        } else {
            // Strike (mallet) and Hammer (felt): a raised-cosine force pulse whose
            // width is the contact time — short = hard and bright, long = soft.
            let hammer = ty == 3;
            let max_w = self.sr * if hammer { 0.008 } else { 0.005 };
            let min_w = self.sr * if hammer { 0.0015 } else { 0.0003 };
            let wf = jmax(2.0, jmin(n as f64, js_round(max_w + (min_w - max_w) * color)));
            // `i < NaN` is false: a NaN width runs the loop zero times.
            let w_len = if wf.is_nan() { 0 } else { wf as usize };
            for (i, e) in exc.iter_mut().enumerate().take(w_len) {
                let w = 0.5 - 0.5 * (2.0 * PI * (i as f64 + 0.5) / wf).cos();
                *e = (w + if hammer { (random() * 2.0 - 1.0) * 0.15 * w } else { 0.0 }) as f32;
            }
        }
        // No DC into the loop (it would thump and then sit there), and a fixed
        // RMS so every exciter and every note starts at the same loudness.
        let nf = n as f64;
        let mut mean = 0.0f64;
        for e in exc.iter() {
            mean += *e as f64;
        }
        mean /= nf;
        let mut rms = 0.0f64;
        for e in exc.iter_mut() {
            *e = (*e as f64 - mean) as f32;
            let x = *e as f64;
            rms += x * x;
        }
        rms = (rms / nf).sqrt();
        if rms == 0.0 || rms.is_nan() {
            rms = 1.0; // `|| 1`
        }
        let gain = 0.5 * self.velocity / rms;
        for i in 0..n {
            self.delay[i] = (self.delay[i] as f64 + exc[i] as f64 * gain) as f32;
        }
        // The first read, N samples from now, is the start of the excitation.
        self.write_idx = n;
    }

    fn note_off(&mut self) {
        self.released = true;
    }
}

// ─── Body: fixed resonances, like a real soundboard ───────────────────────

/// Bandpass biquad (RBJ, 0 dB peak).
#[derive(Clone, Copy, Default)]
struct Resonator {
    b0: f64,
    a1: f64,
    a2: f64,
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

impl Resonator {
    fn set(&mut self, sr: f64, f: f64, q: f64) {
        let w = 2.0 * PI * jmin(f, sr * 0.45) / sr;
        let alpha = w.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        self.b0 = alpha / a0;
        self.a1 = -2.0 * w.cos() / a0;
        self.a2 = (1.0 - alpha) / a0;
    }
    #[inline(always)]
    fn tick(&mut self, x: f64) -> f64 {
        let y = self.b0 * (x - self.x2) - self.a1 * self.y1 - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// Mode frequencies and weights of a small acoustic body (air mode, top-plate
/// modes, a brighter plate mode); Size scales them over about 1.6 octaves.
const BODY_MODES: [[f64; 3]; 5] =
    [[100.0, 1.0, 9.0], [205.0, 0.8, 11.0], [390.0, 0.55, 10.0], [800.0, 0.35, 7.0], [2400.0, 0.2, 4.0]];

struct Body {
    sr: f64,
    modes: [Resonator; 5],
    size: f64,
}

impl Body {
    fn new(sr: f64) -> Self {
        Body { sr, modes: [Resonator::default(); 5], size: -1.0 }
    }
    fn set_size(&mut self, size: f64) {
        // `===`: a NaN size recomputes every block, as in the JS.
        if size == self.size {
            return;
        }
        self.size = size;
        let scale = 2f64.powf((0.5 - size) * 1.6);
        for (i, m) in self.modes.iter_mut().enumerate() {
            m.set(self.sr, BODY_MODES[i][0] * scale, BODY_MODES[i][2]);
        }
    }
    #[inline(always)]
    fn tick(&mut self, x: f64) -> f64 {
        let mut y = 0.0;
        for i in 0..5 {
            y += self.modes[i].tick(x) * BODY_MODES[i][1];
        }
        y
    }
}

// ─── Main Processor ─────────────────────────────────────────────────────────

pub struct PmSynth {
    sr: f64,
    voices: Vec<KsVoice>,
    params: Params,
    body_l: Body,
    body_r: Body,
    fx: FxChain,
    exc: Vec<f32>,
}

impl PmSynth {
    /// T60 in seconds the string should currently decay with.
    fn t60(p: &Params, voice: &KsVoice) -> f64 {
        let held = 0.1 + p.decay * 8.0;
        if !voice.released {
            return held;
        }
        jmin(held, 0.05 + p.release() * 3.0)
    }

    fn process_string(sr: f64, p: &Params, voice: &mut KsVoice, out_l: &mut [f32], out_r: &mut [f32]) {
        let bend = p.bend();
        let target = sr / (voice.freq * bend); // loop delay wanted
        let w0 = 2.0 * PI / target;

        // Loop filters and their delay / gain at the fundamental.
        let avg_mix = 1.0 - p.brightness * 0.9;
        let b0 = 1.0 - avg_mix * 0.5;
        let b1 = avg_mix * 0.5;
        let lp_p = jmin(0.85, jmax(0.0, p.damping) * 0.75);
        // Stiffness: allpasses with C < 0 delay low frequencies more than high
        // ones, so upper partials come round sooner and go sharp, as on a piano
        // wire or a metal bar. sqrt spreads the knob's useful range; the cap
        // keeps the dispersion's delay inside the loop at the top of the keyboard.
        let mut disp_c = -0.9 * jmin(1.0, jmax(0.0, p.inharm)).sqrt();
        let disp_max = (target * 0.6) / DISP_STAGES as f64; // per-stage DC delay cap
        let c_min = (1.0 - disp_max) / (1.0 + disp_max); // C giving that delay
        if disp_c < c_min {
            disp_c = jmin(0.0, c_min);
        }
        // The averaging filter's second tap reads one sample NEWER, so it
        // SHORTENS the loop by its phase delay; the others lengthen it.
        let filter_delay = -phase_delay_2tap(b0, b1, w0)
            + phase_delay_one_pole(lp_p, w0)
            + if disp_c != 0.0 { DISP_STAGES as f64 * phase_delay_allpass(disp_c, w0) } else { 0.0 };
        // Integer part in the buffer, 0.5..1.5 samples left for the allpass.
        let nf = jmax(2.0, jmin((MAX_DELAY - 2) as f64, (target - filter_delay - 0.5).floor()));
        // A NaN length would index `undefined` in the JS; keep the last one
        // rather than index out of range.
        let n = if nf.is_nan() { voice.delay_len } else { nf as usize };
        voice.delay_len = n;
        let ap_coef = allpass_coef_for(target - filter_delay - nf, w0);

        // Loop gain so the FUNDAMENTAL decays 60 dB in T60 seconds, whatever the
        // filters take off it.
        let per_trip = 0.001f64.powf(1.0 / (Self::t60(p, voice) * sr / target));
        let filter_mag = mag_2tap(b0, b1, w0) * mag_one_pole(lp_p, w0);
        let g = jmin(0.99995, per_trip / filter_mag);

        let pickup_offset = jmax(1.0, js_round(n as f64 * jmax(0.02, p.pickup)));
        let use_pickup = p.pickup > 0.02;
        // `(writeIdx - 1 - pickupOffset + MAX_DELAY) % MAX_DELAY`; an index the
        // JS would read as `undefined` (negative or NaN) gives NaN here.
        let pick_back = 1.0 + pickup_offset;
        let pick_ok = pick_back == pick_back.trunc() && pick_back < 1e9;
        let pick_back = if pick_ok { pick_back as i64 } else { 0 };
        let pan = ((voice.note % 12.0) / 12.0 - 0.5) * p.stereo_width;
        let g_l = VOICE_GAIN * (0.5 - pan) * 2.0;
        let g_r = VOICE_GAIN * (0.5 + pan) * 2.0;
        let mut peak = 0.0f64;

        for s in 0..out_l.len() {
            let read_idx = (voice.write_idx + MAX_DELAY - n) % MAX_DELAY;
            let s0 = voice.delay[read_idx] as f64;
            let s1 = voice.delay[(read_idx + 1) % MAX_DELAY] as f64;

            let mut x = b0 * s0 + b1 * s1; // Brightness
            voice.lp_y = (1.0 - lp_p) * x + lp_p * voice.lp_y; // Damping
            x = voice.lp_y;
            if disp_c != 0.0 {
                // Inharm
                for k in 0..DISP_STAGES {
                    let y = disp_c * x + voice.disp_x[k] - disp_c * voice.disp_y[k];
                    voice.disp_x[k] = x;
                    voice.disp_y[k] = y;
                    x = y;
                }
            }
            let ap = ap_coef * x + voice.ap_x - ap_coef * voice.ap_y; // tuning
            voice.ap_x = x;
            voice.ap_y = ap;

            voice.delay[voice.write_idx] = (ap * g) as f32;
            voice.write_idx = (voice.write_idx + 1) % MAX_DELAY;

            // Pickup position: a comb that notches the harmonics with a node there.
            let mut out = ap;
            if use_pickup {
                let j = voice.write_idx as i64 - pick_back + MAX_DELAY as i64;
                let tap = if pick_ok && j >= 0 { voice.delay[(j as usize) % MAX_DELAY] as f64 } else { f64::NAN };
                out = (out + tap) * 0.5;
            }

            voice.dc_y = out - voice.dc_x + 0.995 * voice.dc_y;
            voice.dc_x = out;
            let sample = voice.dc_y;
            let a = if sample < 0.0 { -sample } else { sample };
            if a > peak {
                peak = a;
            }
            out_l[s] = (out_l[s] as f64 + sample * g_l) as f32;
            out_r[s] = (out_r[s] as f64 + sample * g_r) as f32;
        }
        Self::retire_if_silent(voice, peak);
    }

    #[inline(always)]
    fn read_frac(buf: &[f32], idx: usize, len: f64) -> f64 {
        let pos = idx as f64 - len + (MAX_DELAY * 2) as f64;
        let i0 = pos.floor();
        let f = pos - i0;
        let i0 = i0 as usize;
        buf[i0 % MAX_DELAY] as f64 * (1.0 - f) + buf[(i0 + 1) % MAX_DELAY] as f64 * f
    }

    fn process_bowed(sr: f64, p: &Params, voice: &mut KsVoice, out_l: &mut [f32], out_r: &mut [f32]) {
        // STK Bowed: the bow splits the string into a nut side and a bridge side;
        // at the bow the string sticks or slips according to the friction curve.
        let bend = p.bend();
        let total = sr / (voice.freq * bend);
        let pole = 0.75 - 0.2 * 22050.0 / sr;
        // Loop = neck + bridge delays + the bridge filter's phase delay at f0.
        let base_delay = jmax(4.0, total - phase_delay_one_pole(pole, 2.0 * PI / total));
        let beta = 0.06 + jmin(0.5, jmax(0.0, p.pickup)) * 0.6; // bow position
        let bridge_len = jmax(1.5, base_delay * beta);
        let neck_len = jmax(1.5, base_delay - bridge_len);
        let loop_gain = 0.94 + 0.055 * jmin(1.0, jmax(0.0, p.decay));
        let slope = 5.0 - 4.0 * (0.35 + 0.4 * p.color()); // bow pressure
        let max_vel = 0.03 + 0.2 * voice.velocity;
        let attack = 1.0 / (sr * (0.03 + 0.1 * (1.0 - p.color())));
        let release_rate = 1.0 / (sr * (0.05 + p.release() * 0.6));
        let pan = ((voice.note % 12.0) / 12.0 - 0.5) * p.stereo_width;
        let g_l = VOICE_GAIN * 0.7 * (0.5 - pan) * 2.0;
        let g_r = VOICE_GAIN * 0.7 * (0.5 + pan) * 2.0;
        // A delay past both buffers (or NaN) reads `undefined` in the JS; this
        // port reads NaN in its place instead of indexing out of range.
        let lim = (MAX_DELAY * 2) as f64;
        let lens_ok = neck_len <= lim && bridge_len <= lim;
        let mut peak = 0.0f64;

        for s in 0..out_l.len() {
            if voice.released {
                voice.bow_vel = jmax(0.0, voice.bow_vel - max_vel * release_rate);
            } else {
                voice.bow_vel = jmin(max_vel, voice.bow_vel + max_vel * attack);
            }

            voice.bow_filt = (1.0 - pole) * voice.bridge_out * loop_gain + pole * voice.bow_filt;
            let bridge_refl = -voice.bow_filt;
            let nut_refl = -voice.neck_out;
            let string_vel = bridge_refl + nut_refl;
            let dv = voice.bow_vel - string_vel;
            let new_vel = if voice.bow_vel > 0.0 { dv * bow_table(dv, slope) } else { 0.0 };

            voice.neck[voice.neck_idx] = (bridge_refl + new_vel) as f32;
            voice.bridge[voice.bridge_idx] = (nut_refl + new_vel) as f32;
            voice.neck_idx = (voice.neck_idx + 1) % MAX_DELAY;
            voice.bridge_idx = (voice.bridge_idx + 1) % MAX_DELAY;
            if lens_ok {
                voice.neck_out = Self::read_frac(&voice.neck, voice.neck_idx, neck_len);
                voice.bridge_out = Self::read_frac(&voice.bridge, voice.bridge_idx, bridge_len);
            } else {
                voice.neck_out = f64::NAN;
                voice.bridge_out = f64::NAN;
            }

            let out = voice.bridge_out;
            voice.dc_y = out - voice.dc_x + 0.995 * voice.dc_y;
            voice.dc_x = out;
            let sample = voice.dc_y;
            let a = if sample < 0.0 { -sample } else { sample };
            if a > peak {
                peak = a;
            }
            out_l[s] = (out_l[s] as f64 + sample * g_l) as f32;
            out_r[s] = (out_r[s] as f64 + sample * g_r) as f32;
        }
        Self::retire_if_silent(voice, peak);
    }

    fn retire_if_silent(voice: &mut KsVoice, peak: f64) {
        voice.time += 1.0;
        // Only a string that is decaying on its own may stop; allow the attack.
        if peak < SILENCE && voice.time > 20.0 {
            voice.quiet += 1.0;
            if voice.quiet > 8.0 {
                voice.active = false;
            }
        } else {
            voice.quiet = 0.0;
        }
    }
}

/// Soft knee above -1 dB instead of a hard clip.
#[inline(always)]
fn soft_limit(x: f64) -> f64 {
    let a = if x < 0.0 { -x } else { x };
    if a <= 0.89 {
        return x;
    }
    let y = 0.89 + 0.11 * ((a - 0.89) / 0.11).tanh();
    if x < 0.0 {
        -y
    } else {
        y
    }
}

impl Engine for PmSynth {
    fn new(sr: f64) -> Self {
        PmSynth {
            sr,
            voices: (0..NUM_VOICES).map(|_| KsVoice::new(sr)).collect(),
            params: Params {
                exciter: 0.0,       // 0=pluck, 1=strike, 2=bow, 3=hammer
                color: Some(0.5),   // exciter brightness 0-1
                brightness: 0.5,    // loop averaging filter: 0=dark, 1=bright
                decay: 0.7,         // fundamental T60, 0.1..8.1 s
                damping: 0.3,       // how much faster the highs die than the fundamental
                release: Some(0.3), // ring after key-up, 0.05..3 s (never longer than decay)
                body_amount: 0.0,   // body resonance mix 0-1
                body_size: 0.5,     // body resonator size
                pickup: 0.13,       // pickup position along string (0-0.5)
                inharm: 0.0,        // string stiffness: upper partials go sharp
                stereo_width: 0.3,
                master_volume: 0.8,
                pitch_bend: 0.0,
                pitch_bend_range: 2.0,
            },
            body_l: Body::new(sr),
            body_r: Body::new(sr),
            fx: FxChain::new(sr),
            exc: vec![0.0; MAX_DELAY],
        }
    }

    fn message(&mut self, msg: &Value, _out: &mut Outbox) {
        match msg.get("type").str_or("") {
            "noteOn" => {
                if let Some(i) = voice_index(msg.get("voice")) {
                    let (note, vel) = (msg.get("note").num(), msg.get("velocity").num());
                    self.voices[i].note_on(note, vel, &self.params, &mut self.exc);
                }
            }
            "noteOff" => {
                if let Some(i) = voice_index(msg.get("voice")) {
                    self.voices[i].note_off();
                }
            }
            "param" => {
                let Some(param) = msg.get("param").as_str() else { return };
                let value = msg.get("value");
                if param.starts_with("fx.") {
                    self.fx.set_param(param, value);
                } else {
                    self.params.set(param, value);
                }
            }
            "preset" => {
                let params = msg.get("params");
                if params.truthy() {
                    for (k, v) in params.fields() {
                        self.params.set(k, v);
                    }
                }
                // Object.assign onto each unit, with no reset to its defaults.
                let fx = msg.get("fx");
                if fx.truthy() {
                    let c = fx.get("chorus");
                    if c.truthy() {
                        self.fx.chorus.assign(c);
                    }
                    let d = fx.get("delay");
                    if d.truthy() {
                        self.fx.delay.assign(d);
                    }
                    let r = fx.get("reverb");
                    if r.truthy() {
                        self.fx.reverb.assign(r);
                    }
                }
            }
            _ => {}
        }
    }

    fn process(&mut self, out_l: &mut [f32], out_r: &mut [f32], _ctx: &Ctx, _out: &mut Outbox) {
        out_l.fill(0.0);
        out_r.fill(0.0);
        let sr = self.sr;
        for v in self.voices.iter_mut() {
            if !v.active {
                continue;
            }
            if v.bowed {
                Self::process_bowed(sr, &self.params, v, out_l, out_r);
            } else {
                Self::process_string(sr, &self.params, v, out_l, out_r);
            }
        }

        let p = &self.params;
        let body = if p.body_amount > 0.01 { p.body_amount } else { 0.0 };
        if body != 0.0 {
            self.body_l.set_size(p.body_size);
            self.body_r.set_size(p.body_size);
        }
        let vol = p.master_volume;
        for s in 0..out_l.len() {
            let mut l = out_l[s] as f64;
            let mut r = out_r[s] as f64;
            if body != 0.0 {
                l += self.body_l.tick(l) * body;
                r += self.body_r.tick(r) * body;
            }
            l *= vol;
            r *= vol;
            let (l, r) = self.fx.process(l, r);
            out_l[s] = soft_limit(l) as f32;
            out_r[s] = soft_limit(r) as f32;
        }
    }
}

export_engine!(PmSynth);
