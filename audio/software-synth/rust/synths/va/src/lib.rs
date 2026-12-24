//! VA Synth: port of `js/va-processor.js` (8-voice virtual analog: two
//! band-limited wavetable oscillators with unison, sync, ring and cross mod,
//! a PolyBLEP sub, noise, a 2x-oversampled Moog ladder or Chamberlin SVF, three
//! envelopes, two LFOs with delay/fade-in, a 4-slot mod matrix, analog drift,
//! then distortion → EQ → chorus → delay → reverb → soft clip).
//!
//! The JS is the reference; `tests/parity.mjs` renders both and requires them
//! to agree sample for sample. To get there this mirrors the JS line for line,
//! including what JavaScript does implicitly:
//!
//! * The voices accumulate into the worklet's `Float32Array` outputs, so every
//!   `outL[s] += ...` rounds to f32 per voice, and the DC blocker reads the
//!   rounded values back. [`VaSynth::process`] does the same in `l`/`r`.
//! * `switch` and `===` compare strictly: a parameter that is not a number
//!   never matches a case (stored as NaN here, see [`sw`]), while arithmetic
//!   and `>` coerce it (`Value::num`). Booleans used as flags use truthiness.
//! * `Math.max`/`Math.min` propagate NaN, unlike `f64::max`/`min` ([`js_max`]).
//! * `|0` is ToInt32 ([`to_int32`]); a table read past its guard sample is
//!   `undefined`, i.e. NaN ([`read_table`]) rather than a panic.
//! * `Math.random()` is drawn in the same places and order (`host::random`).
//! * The `active` flag of a voice is set on its first note and never cleared,
//!   so only a voice's very first note snaps its pitch; later notes glide from
//!   wherever the voice was when portamento is on. Kept as is.

use dsp::{fast_tanh, js_clamp1, Chorus, Envelope, Freeverb, Halfband2x, MoogFilter, SVFilter, StereoDelay, PI, TWO_PI};
mod jsmath;

use host::{export_engine, random, Ctx, Engine, Outbox, Value};

const NUM_VOICES: usize = 8;
/// 4x the highest harmonic kept, so linear interpolation adds no audible images.
const WAVETABLE_SIZE: usize = 4096;
const MAX_HARMONICS: usize = 1024;
/// One band-limited table per half octave.
const TABLES_PER_OCTAVE: usize = 2;
const NUM_TABLES: usize = 11 * TABLES_PER_OCTAVE;
const TABLE_BASE_FREQ: f64 = 16.3516; // C0
const MAX_UNISON: usize = 8;
/// Per-voice output gain (headroom for 8 voices into the soft clipper).
const VOICE_GAIN: f64 = 0.5;

// ---------------------------------------------------------------------------
// JavaScript semantics
// ---------------------------------------------------------------------------

/// `Math.max(a, b)`: NaN if either is NaN.
#[inline(always)]
fn js_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a > b {
        a
    } else {
        b
    }
}

/// `Math.min(a, b)`: NaN if either is NaN.
#[inline(always)]
fn js_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a < b {
        a
    } else {
        b
    }
}

/// ToInt32 (`x | 0`).
#[inline(always)]
fn to_int32(x: f64) -> i32 {
    if !x.is_finite() {
        return 0;
    }
    let t = x.trunc();
    if t.abs() < 2_147_483_648.0 {
        return t as i32;
    }
    let m = t.rem_euclid(4_294_967_296.0);
    (m as u64 as u32) as i32
}

/// The value as a `switch`/`===` operand: numbers as they are, anything else
/// NaN so that it matches no numeric case and is `!== 0`.
fn sw(v: &Value) -> f64 {
    match v {
        Value::Num(n) => *n,
        _ => f64::NAN,
    }
}

/// `Number(msg[key])` where an absent key is `undefined`, i.e. NaN.
fn field_num(msg: &Value, key: &str) -> f64 {
    if msg.has(key) {
        msg.get(key).num()
    } else {
        f64::NAN
    }
}

/// `parseInt(s)` (radix 10, or 16 after `0x`), NaN when there are no digits.
fn js_parse_int(s: Option<&str>) -> f64 {
    let Some(s) = s else { return f64::NAN };
    let s = s.trim_start();
    let (neg, s) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let (radix, s) = if s.starts_with("0x") || s.starts_with("0X") { (16, &s[2..]) } else { (10, s) };
    let mut v = 0.0f64;
    let mut any = false;
    for c in s.chars() {
        match c.to_digit(radix) {
            Some(d) => {
                v = v * radix as f64 + d as f64;
                any = true;
            }
            None => break,
        }
    }
    if !any {
        return f64::NAN;
    }
    if neg {
        -v
    } else {
        v
    }
}

/// A JS array index from a number: `Some(i)` when `arr[x]` names element i.
fn index_of(x: f64, len: usize) -> Option<usize> {
    if x >= 0.0 && x == x.trunc() && x < len as f64 {
        Some(x as usize)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// PolyBLEP, wavetables
// ---------------------------------------------------------------------------

#[inline(always)]
fn poly_blep(mut t: f64, dt: f64) -> f64 {
    if t < dt {
        t /= dt;
        return t + t - t * t - 1.0;
    }
    if t > 1.0 - dt {
        t = (t - 1.0) / dt;
        return t * t + t + t + 1.0;
    }
    0.0
}

/// Table i serves fundamentals in [F_i, F_i * 2^(1/2)), F_i = C0 * 2^(i/2).
/// Its harmonic count is chosen for the TOP of that range, so nothing a table
/// is used for can put energy where it folds back into the audible band.
#[inline(always)]
fn table_index(freq: f64) -> usize {
    let i = (TABLES_PER_OCTAVE as f64 * (freq.abs() / TABLE_BASE_FREQ + 1e-9).log2()).floor();
    if i < 0.0 {
        0
    } else if i >= NUM_TABLES as f64 {
        NUM_TABLES - 1
    } else if i.is_nan() {
        // The JS indexes `tables.saw[NaN]` and throws; any table will do.
        0
    } else {
        i as usize
    }
}

struct Tables {
    saw: Vec<Vec<f32>>,
    triangle: Vec<Vec<f32>>,
    sine: Vec<f32>,
}

fn generate_wavetables(sample_rate: f64) -> Tables {
    let n = WAVETABLE_SIZE;
    let sin: Vec<f64> = (0..n).map(|i| (TWO_PI * i as f64 / n as f64).sin()).collect();
    let sine: Vec<f32> = (0..=n).map(|i| sin[i % n] as f32).collect();
    // Highest frequency a harmonic may have: folds to >= 20 kHz. At low sample
    // rates, fall back to Nyquist.
    let f_limit = js_max(sample_rate / 2.0, sample_rate - 20000.0);
    let mut saws = Vec::with_capacity(NUM_TABLES);
    let mut tris = Vec::with_capacity(NUM_TABLES);
    for t in 0..NUM_TABLES {
        let top = TABLE_BASE_FREQ * jsmath::pow(2.0, (t + 1) as f64 / TABLES_PER_OCTAVE as f64);
        let max_h = js_max(1.0, js_min(MAX_HARMONICS as f64, (f_limit / top).floor()));
        // Gentle raised-cosine taper over the top quarter of the harmonics only,
        // to tame Gibbs ringing without dulling the audible band.
        let taper = |h: f64| {
            let x = (h - 0.75 * max_h) / (0.25 * max_h + 1.0);
            if x <= 0.0 {
                1.0
            } else {
                0.5 + 0.5 * (PI * js_min(1.0, x)).cos()
            }
        };
        let mut saw = vec![0.0f64; n];
        let mut tri = vec![0.0f64; n];
        let max_hi = max_h as usize;
        for h in 1..=max_hi {
            let hf = h as f64;
            let g = taper(hf);
            let a_saw = g * 2.0 / (PI * hf) * (if h % 2 == 0 { -1.0 } else { 1.0 });
            let a_tri = if h % 2 == 1 {
                g * 8.0 / (PI * PI * hf * hf) * (if ((h - 1) / 2) % 2 == 0 { 1.0 } else { -1.0 })
            } else {
                0.0
            };
            let mut k = 0usize;
            for i in 0..n {
                saw[i] += a_saw * sin[k];
                if a_tri != 0.0 {
                    tri[i] += a_tri * sin[k];
                }
                k = (k + h) & (n - 1);
            }
        }
        // One guard sample so the reader never has to wrap the index.
        let mut s32: Vec<f32> = saw.iter().map(|&x| x as f32).collect();
        s32.push(saw[0] as f32);
        let mut t32: Vec<f32> = tri.iter().map(|&x| x as f32).collect();
        t32.push(tri[0] as f32);
        saws.push(s32);
        tris.push(t32);
    }
    Tables { saw: saws, triangle: tris, sine }
}

/// Soft-knee output clipper: identity up to CLIP_KNEE, then a tanh curve with
/// matching slope that approaches +/-1. (A plain tanh bent every sample and
/// its distortion folded back as aliasing.)
const CLIP_KNEE: f64 = 0.5;
#[inline(always)]
fn soft_clip(x: f64) -> f64 {
    let a = if x < 0.0 { -x } else { x };
    if a <= CLIP_KNEE {
        return x;
    }
    let y = CLIP_KNEE + (1.0 - CLIP_KNEE) * ((a - CLIP_KNEE) / (1.0 - CLIP_KNEE)).tanh();
    if x < 0.0 {
        -y
    } else {
        y
    }
}

/// Linear-interpolated read of a table with a guard sample; phase in [0, 1).
/// Out of range (a phase of exactly 1.0 after a wrap) reads `undefined`: NaN.
#[inline(always)]
fn read_table(table: &[f32], phase: f64) -> f64 {
    let pos = phase * WAVETABLE_SIZE as f64;
    let idx = to_int32(pos);
    let frac = pos - idx as f64;
    let at = |i: i64| -> f64 {
        if i >= 0 && (i as usize) < table.len() {
            table[i as usize] as f64
        } else {
            f64::NAN
        }
    };
    let a = at(idx as i64);
    a + frac * (at(idx as i64 + 1) - a)
}

// ---------------------------------------------------------------------------
// LFO
// ---------------------------------------------------------------------------

struct Lfo {
    sr: f64,
    phase: f64,
    rate: f64,
    /// 0=sine, 1=tri, 2=saw, 3=square, 4=S&H, 5=random smooth (strict compare).
    waveform: f64,
    /// Reset phase on noteOn.
    sync: bool,
    value: f64,
    sh_value: f64,
    sh_target: f64,
    prev_phase: f64,
    delay: f64,
    fade_in: f64,
    elapsed: f64,
    fade_level: f64,
}

impl Lfo {
    fn new(sr: f64) -> Self {
        Lfo {
            sr,
            phase: 0.0,
            rate: 2.0,
            waveform: 0.0,
            sync: true,
            value: 0.0,
            sh_value: 0.0,
            sh_target: 0.0,
            prev_phase: 0.0,
            delay: 0.0,
            fade_in: 0.0,
            elapsed: 0.0,
            fade_level: 1.0,
        }
    }

    fn reset(&mut self) {
        if self.sync {
            self.phase = 0.0;
        }
        self.elapsed = 0.0;
        self.fade_level = if self.delay > 0.001 || self.fade_in > 0.001 { 0.0 } else { 1.0 };
    }

    #[inline(always)]
    fn process(&mut self) -> f64 {
        let dt = self.rate / self.sr;
        self.prev_phase = self.phase;
        self.phase += dt;
        if self.phase >= 1.0 {
            self.phase -= 1.0;
        }

        // Delay / fade-in
        self.elapsed += 1.0 / self.sr;
        if self.elapsed < self.delay {
            self.fade_level = 0.0;
        } else if self.fade_in > 0.001 {
            let fade_elapsed = self.elapsed - self.delay;
            self.fade_level = js_min(1.0, fade_elapsed / self.fade_in);
        } else {
            self.fade_level = 1.0;
        }

        // `switch` with strict equality: any other value keeps the last value.
        let w = self.waveform;
        if w == 0.0 {
            self.value = (TWO_PI * self.phase).sin();
        } else if w == 1.0 {
            self.value = if self.phase < 0.5 { 4.0 * self.phase - 1.0 } else { 3.0 - 4.0 * self.phase };
        } else if w == 2.0 {
            self.value = 2.0 * self.phase - 1.0;
        } else if w == 3.0 {
            self.value = if self.phase < 0.5 { 1.0 } else { -1.0 };
        } else if w == 4.0 {
            if self.phase < self.prev_phase {
                self.sh_value = random() * 2.0 - 1.0;
            }
            self.value = self.sh_value;
        } else if w == 5.0 {
            if self.phase < self.prev_phase {
                self.sh_target = random() * 2.0 - 1.0;
            }
            // Glide toward each new target with a time constant of a quarter
            // period (it was a fixed 2 ms slew, a clicky sample & hold).
            self.sh_value += (self.sh_target - self.sh_value) * js_min(1.0, 4.0 * self.rate / self.sr);
            self.value = self.sh_value;
        }
        self.value *= self.fade_level;
        self.value
    }
}

// ---------------------------------------------------------------------------
// Voice
// ---------------------------------------------------------------------------

struct Voice {
    sr: f64,
    /// Set by the first noteOn and never cleared (as in the JS).
    active: bool,
    note: f64,
    velocity: f64,
    target_note: f64,
    current_pitch: f64,
    sub_phase: f64,
    /// xorshift32 state; JS bit operators work on int32.
    noise_state: i32,
    detune_offset: f64,
    dc_bias: f64,
    filter_cutoff_variation: f64,
    drift_current: f64,
    drift_target: f64,
    drift_timer: f64,
    drift_smoothing: f64,
    amp_env: Envelope,
    filter_env: Envelope,
    mod_env: Envelope,
    // The R-side pair is only used while unison is spread in stereo: each
    // side then gets its own filter, as two voice cards would.
    moog_filter: MoogFilter,
    sv_filter: SVFilter,
    moog_filter_r: MoogFilter,
    sv_filter_r: SVFilter,
    hpf_state: f64,
    hpf_state_r: f64,
    // Key pressure (aftertouch) and per-voice bend glide linearly to their
    // targets and start at 0 on every new key press.
    pressure: f64,
    pressure_target: f64,
    pressure_step: f64,
    bend: f64,
    bend_target: f64,
    bend_step: f64,
    lfo1: Lfo,
    lfo2: Lfo,
    /// Per unison copy. f64: an f32 phase accumulator drifts in pitch.
    phases1: [f64; MAX_UNISON],
    phases2: [f64; MAX_UNISON],
}

impl Voice {
    fn new(sr: f64) -> Self {
        // Analog imperfections, drawn in the JS constructor's order. The static
        // detune is scaled by driftAmount at the use site.
        let detune_offset = (random() - 0.5) * 6.0;
        let dc_bias = (random() - 0.5) * 0.01;
        let filter_cutoff_variation = 0.97 + random() * 0.06;
        Voice {
            sr,
            active: false,
            note: 0.0,
            velocity: 0.0,
            target_note: 0.0,
            current_pitch: 0.0,
            sub_phase: 0.0,
            noise_state: 0xACE1,
            detune_offset,
            dc_bias,
            filter_cutoff_variation,
            drift_current: 0.0,
            drift_target: 0.0,
            drift_timer: 0.0,
            drift_smoothing: 0.00005,
            amp_env: Envelope::new(sr),
            filter_env: Envelope::new(sr),
            mod_env: Envelope::new(sr),
            moog_filter: MoogFilter::new(),
            sv_filter: SVFilter::new(),
            moog_filter_r: MoogFilter::new(),
            sv_filter_r: SVFilter::new(),
            hpf_state: 0.0,
            hpf_state_r: 0.0,
            pressure: 0.0,
            pressure_target: 0.0,
            pressure_step: 0.0,
            bend: 0.0,
            bend_target: 0.0,
            bend_step: 0.0,
            lfo1: Lfo::new(sr),
            lfo2: Lfo::new(sr),
            phases1: [0.0; MAX_UNISON],
            phases2: [0.0; MAX_UNISON],
        }
    }

    fn reset_filters(&mut self) {
        self.moog_filter.reset();
        self.sv_filter.reset();
        self.moog_filter_r.reset();
        self.sv_filter_r.reset();
        self.hpf_state = 0.0;
        self.hpf_state_r = 0.0;
    }

    fn note_on(&mut self, note: f64, velocity: f64, legato: bool, drift_amount: f64) {
        let was_active = self.active;
        if !legato {
            self.pressure = 0.0;
            self.pressure_target = 0.0;
            self.pressure_step = 0.0;
            self.bend = 0.0;
            self.bend_target = 0.0;
            self.bend_step = 0.0;
        }
        self.active = true;
        self.note = note;
        self.target_note = note;
        self.velocity = velocity / 127.0;

        if legato && was_active {
            // Legato: don't retrigger envelopes, just change the note target.
        } else {
            if !was_active {
                self.current_pitch = note; // snap pitch on a fresh voice
            }
            self.amp_env.gate(true);
            self.filter_env.gate(true);
            self.mod_env.gate(true);
            self.lfo1.reset();
            self.lfo2.reset();
            // The seed target honours driftAmount like the running walk does.
            self.drift_current = 0.0;
            self.drift_target = (random() - 0.5) * 10.0 * drift_amount;
            self.drift_timer = random() * self.sr * 3.0;
            self.dc_bias = (random() - 0.5) * 0.01;
        }
    }

    fn note_off(&mut self) {
        self.amp_env.gate(false);
        self.filter_env.gate(false);
        self.mod_env.gate(false);
    }

    #[inline]
    fn is_active(&self) -> bool {
        self.amp_env.is_active()
    }
}

// ---------------------------------------------------------------------------
// Effects
// ---------------------------------------------------------------------------

/// A -12 dBFS sine keeps its RMS at every drive.
const DIST_REF: f64 = 0.25;

/// Waveshaping at 4x through two halfband stages, loudness-matched (it used to
/// shape at the base rate with no makeup: any drive made a patch 4-14 dB louder
/// and aliased).
struct Distortion {
    drive: f64,
    post_gain: f64,
    /// 0=tanh, anything else atan (`this.type === 0`).
    type_: f64,
    enabled: bool,
    /// [L, R] × [outer, inner].
    stages: [[Halfband2x; 2]; 2],
    /// `this.drive + ':' + this.type`, as the numbers it was built from.
    makeup_for: Option<(f64, f64)>,
    makeup: f64,
}

impl Distortion {
    fn new() -> Self {
        Distortion {
            drive: 1.0,
            post_gain: 1.0,
            type_: 0.0,
            enabled: false,
            stages: [[Halfband2x::new(), Halfband2x::new()], [Halfband2x::new(), Halfband2x::new()]],
            makeup_for: None,
            makeup: 1.0,
        }
    }

    fn set(&mut self, k: &str, v: &Value) {
        match k {
            "drive" => self.drive = v.num(),
            "postGain" => self.post_gain = v.num(),
            "type" => self.type_ = sw(v),
            "enabled" => self.enabled = v.truthy(),
            _ => {}
        }
    }

    #[inline(always)]
    fn shape(drive: f64, type_: f64, x: f64) -> f64 {
        if type_ == 0.0 {
            (x * drive).tanh()
        } else {
            (2.0 / PI) * (x * drive).atan()
        }
    }

    fn update_makeup(&mut self) {
        let same = |a: f64, b: f64| a == b || (a.is_nan() && b.is_nan());
        if let Some((d, t)) = self.makeup_for {
            if same(d, self.drive) && same(t, self.type_) {
                return;
            }
        }
        self.makeup_for = Some((self.drive, self.type_));
        // RMS of the shaped reference sine over one period, against the input's.
        let mut sum = 0.0;
        let n = 256;
        for i in 0..n {
            let s = Self::shape(self.drive, self.type_, DIST_REF * (2.0 * PI * i as f64 / n as f64).sin());
            sum += s * s;
        }
        let mut rms_out = (sum / n as f64).sqrt();
        if !(rms_out != 0.0 && !rms_out.is_nan()) {
            rms_out = 1e-9; // `|| 1e-9`
        }
        self.makeup = (DIST_REF / std::f64::consts::SQRT_2) / rms_out;
    }

    #[inline(always)]
    fn channel(drive: f64, type_: f64, x: f64, st: &mut [Halfband2x; 2]) -> f64 {
        let [outer, inner] = st;
        let u = outer.upsample(x);
        let (u0, u1) = (u[0], u[1]);
        let a = inner.upsample(u0);
        let a0 = Self::shape(drive, type_, a[0]);
        let a1 = Self::shape(drive, type_, a[1]);
        let b = inner.upsample(u1);
        let b0 = Self::shape(drive, type_, b[0]);
        let b1 = Self::shape(drive, type_, b[1]);
        let da = inner.downsample(a0, a1);
        let db = inner.downsample(b0, b1);
        outer.downsample(da, db)
    }

    #[inline]
    fn process(&mut self, in_l: f64, in_r: f64) -> (f64, f64) {
        if !self.enabled {
            return (in_l, in_r);
        }
        self.update_makeup();
        let g = self.makeup * self.post_gain;
        let (d, t) = (self.drive, self.type_);
        let [sl, sr] = &mut self.stages;
        let l = Self::channel(d, t, in_l, sl) * g;
        let r = Self::channel(d, t, in_r, sr) * g;
        (l, r)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum BandType {
    LowShelf,
    HighShelf,
    /// Any other `type` value takes the peaking branch.
    Peaking,
}

#[derive(Clone, Copy)]
struct Band {
    freq: f64,
    gain: f64,
    type_: BandType,
    /// `b.q || 1`: the coerced value and whether it was truthy.
    q: f64,
    q_truthy: bool,
}

impl Band {
    fn set(&mut self, k: &str, v: &Value) {
        match k {
            "freq" => self.freq = v.num(),
            "gain" => self.gain = v.num(),
            "type" => {
                self.type_ = match v.as_str() {
                    Some("lowshelf") => BandType::LowShelf,
                    Some("highshelf") => BandType::HighShelf,
                    _ => BandType::Peaking,
                }
            }
            "q" => {
                self.q = v.num();
                self.q_truthy = v.truthy();
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Coeffs {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

struct BiquadEq {
    sr: f64,
    enabled: bool,
    bands: [Band; 3],
    coeffs: [Coeffs; 3],
    /// x1, x2, y1, y2 per band.
    state_l: [[f64; 4]; 3],
    state_r: [[f64; 4]; 3],
}

impl BiquadEq {
    fn new(sr: f64) -> Self {
        let mut eq = BiquadEq {
            sr,
            enabled: false,
            // Low shelf 200 Hz, mid peak 1 kHz, high shelf 5 kHz. The shelves
            // have no `q` (undefined, falsy).
            bands: [
                Band { freq: 200.0, gain: 0.0, type_: BandType::LowShelf, q: f64::NAN, q_truthy: false },
                Band { freq: 1000.0, gain: 0.0, type_: BandType::Peaking, q: 1.0, q_truthy: true },
                Band { freq: 5000.0, gain: 0.0, type_: BandType::HighShelf, q: f64::NAN, q_truthy: false },
            ],
            coeffs: [Coeffs::default(); 3],
            state_l: [[0.0; 4]; 3],
            state_r: [[0.0; 4]; 3],
        };
        eq.recalc_all();
        eq
    }

    fn recalc_all(&mut self) {
        for i in 0..3 {
            self.calc_coeffs(i);
        }
    }

    fn calc_coeffs(&mut self, idx: usize) {
        let b = self.bands[idx];
        let a = jsmath::pow(10.0, b.gain / 40.0);
        let w0 = TWO_PI * b.freq / self.sr;
        let cosw = w0.cos();
        let sinw = w0.sin();
        let (a0, a1, a2, b0, b1, b2);
        match b.type_ {
            BandType::LowShelf => {
                let alpha = sinw / 2.0 * 2f64.sqrt();
                let sq_a = a.sqrt();
                b0 = a * ((a + 1.0) - (a - 1.0) * cosw + 2.0 * sq_a * alpha);
                b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cosw);
                b2 = a * ((a + 1.0) - (a - 1.0) * cosw - 2.0 * sq_a * alpha);
                a0 = (a + 1.0) + (a - 1.0) * cosw + 2.0 * sq_a * alpha;
                a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cosw);
                a2 = (a + 1.0) + (a - 1.0) * cosw - 2.0 * sq_a * alpha;
            }
            BandType::HighShelf => {
                let alpha = sinw / 2.0 * 2f64.sqrt();
                let sq_a = a.sqrt();
                b0 = a * ((a + 1.0) + (a - 1.0) * cosw + 2.0 * sq_a * alpha);
                b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cosw);
                b2 = a * ((a + 1.0) + (a - 1.0) * cosw - 2.0 * sq_a * alpha);
                a0 = (a + 1.0) - (a - 1.0) * cosw + 2.0 * sq_a * alpha;
                a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cosw);
                a2 = (a + 1.0) - (a - 1.0) * cosw - 2.0 * sq_a * alpha;
            }
            BandType::Peaking => {
                let q = if b.q_truthy { b.q } else { 1.0 };
                let alpha = sinw / (2.0 * q);
                b0 = 1.0 + alpha * a;
                b1 = -2.0 * cosw;
                b2 = 1.0 - alpha * a;
                a0 = 1.0 + alpha / a;
                a1 = -2.0 * cosw;
                a2 = 1.0 - alpha / a;
            }
        }
        self.coeffs[idx] = Coeffs { b0: b0 / a0, b1: b1 / a0, b2: b2 / a0, a1: a1 / a0, a2: a2 / a0 };
    }

    #[inline]
    fn process(&mut self, in_l: f64, in_r: f64) -> (f64, f64) {
        if !self.enabled {
            return (in_l, in_r);
        }
        let (mut out_l, mut out_r) = (in_l, in_r);
        for i in 0..3 {
            let c = self.coeffs[i];
            let s = &mut self.state_l[i];
            let y = c.b0 * out_l + c.b1 * s[0] + c.b2 * s[1] - c.a1 * s[2] - c.a2 * s[3];
            s[1] = s[0];
            s[0] = out_l;
            s[3] = s[2];
            s[2] = y;
            out_l = y;
            let s = &mut self.state_r[i];
            let y = c.b0 * out_r + c.b1 * s[0] + c.b2 * s[1] - c.a1 * s[2] - c.a2 * s[3];
            s[1] = s[0];
            s[0] = out_r;
            s[3] = s[2];
            s[2] = y;
            out_r = y;
        }
        (out_l, out_r)
    }
}

// ---------------------------------------------------------------------------
// Parameters
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum ModSrc {
    Off,
    Lfo1,
    Lfo2,
    ModEnv,
    Pressure,
    Velocity,
    KeyFollow,
    Other,
}

#[derive(Clone, Copy, PartialEq)]
enum ModDst {
    Off,
    Pitch,
    Osc2Pitch,
    Cutoff,
    Pwm,
    Amp,
    Pan,
    Lfo1Rate,
    Lfo2Rate,
    Resonance,
    Other,
}

fn mod_src(v: &Value) -> ModSrc {
    match v.as_str() {
        Some("off") => ModSrc::Off,
        Some("lfo1") => ModSrc::Lfo1,
        Some("lfo2") => ModSrc::Lfo2,
        Some("modEnv") => ModSrc::ModEnv,
        Some("pressure") => ModSrc::Pressure,
        Some("velocity") => ModSrc::Velocity,
        Some("keyFollow") => ModSrc::KeyFollow,
        _ => ModSrc::Other,
    }
}

fn mod_dst(v: &Value) -> ModDst {
    match v.as_str() {
        Some("off") => ModDst::Off,
        Some("pitch") => ModDst::Pitch,
        Some("osc2Pitch") => ModDst::Osc2Pitch,
        Some("cutoff") => ModDst::Cutoff,
        Some("pwm") => ModDst::Pwm,
        Some("amp") => ModDst::Amp,
        Some("pan") => ModDst::Pan,
        Some("lfo1Rate") => ModDst::Lfo1Rate,
        Some("lfo2Rate") => ModDst::Lfo2Rate,
        Some("resonance") => ModDst::Resonance,
        _ => ModDst::Other,
    }
}

#[derive(Clone, Copy)]
struct ModSlot {
    src: ModSrc,
    dst: ModDst,
    /// Coerced for arithmetic.
    amount: f64,
    /// `slot.amount === 0`
    amount_zero: bool,
}

impl ModSlot {
    const OFF: ModSlot = ModSlot { src: ModSrc::Off, dst: ModDst::Off, amount: 0.0, amount_zero: true };

    fn set(&mut self, field: &str, v: &Value) {
        match field {
            "src" => self.src = mod_src(v),
            "dst" => self.dst = mod_dst(v),
            "amount" => {
                self.amount = v.num();
                self.amount_zero = sw(v) == 0.0;
            }
            _ => {}
        }
    }

    /// A slot object from a preset's `mod` array; absent fields are undefined.
    fn from_value(o: &Value) -> Self {
        ModSlot {
            src: mod_src(o.get("src")),
            dst: mod_dst(o.get("dst")),
            amount: field_num(o, "amount"),
            amount_zero: sw(o.get("amount")) == 0.0,
        }
    }
}

/// `this.params`. Fields compared with `===`/`switch` hold [`sw`] values;
/// flags hold truthiness; everything else the coerced number.
struct Params {
    osc1_waveform: f64,
    osc2_waveform: f64,
    osc1_level: f64,
    osc2_level: f64,
    osc2_detune: f64,
    osc2_octave: f64,
    pulse_width: f64,
    sub_level: f64,
    osc_sync: bool,
    ring_mod: bool,
    filter_type: f64,
    filter_mode: f64,
    filter_cutoff: f64,
    filter_resonance: f64,
    filter_env_amount: f64,
    filter_key_track: f64,
    amp_attack: f64,
    amp_decay: f64,
    amp_sustain: f64,
    amp_release: f64,
    filter_attack: f64,
    filter_decay: f64,
    filter_sustain: f64,
    filter_release: f64,
    mod_attack: f64,
    mod_decay: f64,
    mod_sustain: f64,
    mod_release: f64,
    lfo1_rate: f64,
    lfo1_waveform: f64,
    lfo1_sync: bool,
    lfo2_rate: f64,
    lfo2_waveform: f64,
    lfo2_sync: bool,
    mods: [ModSlot; 4],
    drift_amount: f64,
    saturation_drive: f64,
    unison_count: f64,
    unison_detune: f64,
    unison_spread: f64,
    pitch_bend: f64,
    /// `p.pitchBend !== 0`
    pitch_bend_sw: f64,
    pitch_bend_range: f64,
    portamento: bool,
    portamento_time: f64,
    cross_mod_amount: f64,
    hpf_cutoff: f64,
    noise_level: f64,
    lfo1_delay: f64,
    lfo1_fade_in: f64,
    lfo2_delay: f64,
    lfo2_fade_in: f64,
    master_volume: f64,
    master_pan: f64,
}

impl Params {
    fn new() -> Self {
        Params {
            osc1_waveform: 0.0,
            osc2_waveform: 0.0,
            osc1_level: 1.0,
            osc2_level: 0.0,
            osc2_detune: 0.0,
            osc2_octave: 0.0,
            pulse_width: 0.5,
            sub_level: 0.0,
            osc_sync: false,
            ring_mod: false,
            filter_type: 0.0,
            filter_mode: 0.0,
            filter_cutoff: 8000.0,
            filter_resonance: 0.0,
            filter_env_amount: 0.0,
            filter_key_track: 0.0,
            amp_attack: 0.03045,
            amp_decay: 1.382,
            amp_sustain: 0.7,
            amp_release: 2.072,
            filter_attack: 0.03045,
            filter_decay: 2.072,
            filter_sustain: 0.3,
            filter_release: 2.072,
            mod_attack: 0.03045,
            mod_decay: 2.072,
            mod_sustain: 0.0,
            mod_release: 0.6908,
            lfo1_rate: 2.0,
            lfo1_waveform: 0.0,
            lfo1_sync: true,
            lfo2_rate: 0.5,
            lfo2_waveform: 0.0,
            lfo2_sync: true,
            mods: [ModSlot::OFF; 4],
            drift_amount: 0.3,
            saturation_drive: 1.0,
            unison_count: 1.0,
            unison_detune: 10.0,
            unison_spread: 0.5,
            pitch_bend: 0.0,
            pitch_bend_sw: 0.0,
            pitch_bend_range: 2.0,
            portamento: false,
            portamento_time: 0.1,
            cross_mod_amount: 0.0,
            hpf_cutoff: 20.0,
            noise_level: 0.0,
            lfo1_delay: 0.0,
            lfo1_fade_in: 0.0,
            lfo2_delay: 0.0,
            lfo2_fade_in: 0.0,
            master_volume: 0.7,
            master_pan: 0.0,
        }
    }

    /// `this.params[key] = v`. Keys the processor never reads are dropped.
    fn set(&mut self, key: &str, v: &Value) {
        let n = v.num();
        match key {
            "osc1Waveform" => self.osc1_waveform = sw(v),
            "osc2Waveform" => self.osc2_waveform = sw(v),
            "osc1Level" => self.osc1_level = n,
            "osc2Level" => self.osc2_level = n,
            "osc2Detune" => self.osc2_detune = n,
            "osc2Octave" => self.osc2_octave = n,
            "pulseWidth" => self.pulse_width = n,
            "subLevel" => self.sub_level = n,
            "oscSync" => self.osc_sync = v.truthy(),
            "ringMod" => self.ring_mod = v.truthy(),
            "filterType" => self.filter_type = sw(v),
            "filterMode" => self.filter_mode = sw(v),
            "filterCutoff" => self.filter_cutoff = n,
            "filterResonance" => self.filter_resonance = n,
            "filterEnvAmount" => self.filter_env_amount = n,
            "filterKeyTrack" => self.filter_key_track = n,
            "ampAttack" => self.amp_attack = n,
            "ampDecay" => self.amp_decay = n,
            "ampSustain" => self.amp_sustain = n,
            "ampRelease" => self.amp_release = n,
            "filterAttack" => self.filter_attack = n,
            "filterDecay" => self.filter_decay = n,
            "filterSustain" => self.filter_sustain = n,
            "filterRelease" => self.filter_release = n,
            "modAttack" => self.mod_attack = n,
            "modDecay" => self.mod_decay = n,
            "modSustain" => self.mod_sustain = n,
            "modRelease" => self.mod_release = n,
            "lfo1Rate" => self.lfo1_rate = n,
            "lfo1Waveform" => self.lfo1_waveform = sw(v),
            "lfo1Sync" => self.lfo1_sync = v.truthy(),
            "lfo2Rate" => self.lfo2_rate = n,
            "lfo2Waveform" => self.lfo2_waveform = sw(v),
            "lfo2Sync" => self.lfo2_sync = v.truthy(),
            "mod" => {
                // The array replaces the four slots (a shorter one would make
                // the JS throw in process(); its missing slots read as off).
                for i in 0..4 {
                    let o = v.idx(i);
                    self.mods[i] = if o.is_obj() { ModSlot::from_value(o) } else { ModSlot::OFF };
                }
            }
            "driftAmount" => self.drift_amount = n,
            "saturationDrive" => self.saturation_drive = n,
            "unisonCount" => self.unison_count = n,
            "unisonDetune" => self.unison_detune = n,
            "unisonSpread" => self.unison_spread = n,
            "pitchBend" => {
                self.pitch_bend = n;
                self.pitch_bend_sw = sw(v);
            }
            "pitchBendRange" => self.pitch_bend_range = n,
            "portamento" => self.portamento = v.truthy(),
            "portamentoTime" => self.portamento_time = n,
            "crossModAmount" => self.cross_mod_amount = n,
            "hpfCutoff" => self.hpf_cutoff = n,
            "noiseLevel" => self.noise_level = n,
            "lfo1Delay" => self.lfo1_delay = n,
            "lfo1FadeIn" => self.lfo1_fade_in = n,
            "lfo2Delay" => self.lfo2_delay = n,
            "lfo2FadeIn" => self.lfo2_fade_in = n,
            "masterVolume" => self.master_volume = n,
            "masterPan" => self.master_pan = n,
            _ => {}
        }
    }
}

/// An oscillator `switch` case: 0=saw, 1=pulse, 2=tri, 3=sine, 4=noise, 5=none.
#[inline]
fn wave_code(w: f64) -> u8 {
    if w == 0.0 {
        0
    } else if w == 1.0 {
        1
    } else if w == 2.0 {
        2
    } else if w == 3.0 {
        3
    } else if w == 4.0 {
        4
    } else {
        5
    }
}

/// White noise (xorshift on the JS int32 semantics of `^`, `<<`, `>>`).
#[inline(always)]
fn xorshift(state: &mut i32) -> f64 {
    let mut s = *state;
    s ^= s.wrapping_shl(13);
    s ^= s >> 17;
    s ^= s.wrapping_shl(5);
    *state = s;
    (s & 0xFFFF) as f64 / 32768.0 - 1.0
}

/// One oscillator sample from the band-limited table `ti`.
#[inline(always)]
fn oscillator(t: &Tables, noise_state: &mut i32, ti: usize, phase: f64, wave: u8, pw: f64) -> f64 {
    match wave {
        0 => read_table(&t.saw[ti], phase),
        1 => {
            // Difference of two band-limited saws: high for a fraction `pw` of
            // the cycle, DC-free at every width, alias-free like the saw.
            let mut ph2 = phase - pw;
            if ph2 < 0.0 {
                ph2 += 1.0;
            }
            read_table(&t.saw[ti], ph2) - read_table(&t.saw[ti], phase)
        }
        2 => read_table(&t.triangle[ti], phase),
        3 => read_table(&t.sine, phase),
        4 => xorshift(noise_state),
        _ => 0.0,
    }
}

// ---------------------------------------------------------------------------
// Processor
// ---------------------------------------------------------------------------

pub struct VaSynth {
    sr: f64,
    tables: Tables,
    voices: Vec<Voice>,
    params: Params,
    distortion: Distortion,
    eq: BiquadEq,
    chorus: Chorus,
    delay: StereoDelay,
    reverb: Freeverb,
    unison: Unison,
    dc_r: f64,
    dc_xl: f64,
    dc_yl: f64,
    dc_xr: f64,
    dc_yr: f64,
}

/// Per-block scratch for the unison stack (shared by all voices, as the JS's
/// `_uRatio` & co. are).
struct Unison {
    ratio: [f64; MAX_UNISON],
    gain_l: [f64; MAX_UNISON],
    gain_r: [f64; MAX_UNISON],
}

impl VaSynth {
    #[inline(always)]
    fn mod_value(src: ModSrc, v: &Voice) -> f64 {
        match src {
            ModSrc::Lfo1 => v.lfo1.value,
            ModSrc::Lfo2 => v.lfo2.value,
            ModSrc::ModEnv => v.mod_env.level,
            ModSrc::Pressure => v.pressure,
            ModSrc::Velocity => v.velocity,
            ModSrc::KeyFollow => (v.note - 60.0) / 60.0, // normalised around C4
            _ => 0.0,
        }
    }

    /// Saturation -> HPF -> VCF for one side of a voice.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn voice_channel(p: &Params, sr: f64, svf_mode: i32, v: &mut Voice, mut sample: f64, cutoff: f64, res: f64, right: bool) -> f64 {
        if p.saturation_drive > 1.001 {
            sample = fast_tanh(sample * p.saturation_drive);
        }
        // High-pass filter (pre-VCF, like the Jupiter-8's HPF)
        if p.hpf_cutoff > 25.0 {
            let c = (-TWO_PI * p.hpf_cutoff / sr).exp();
            let st = if right { v.hpf_state_r } else { v.hpf_state };
            let lp = sample * (1.0 - c) + st * c;
            if right {
                v.hpf_state_r = lp;
            } else {
                v.hpf_state = lp;
            }
            sample -= st;
        }
        if p.filter_type == 0.0 {
            let f = if right { &mut v.moog_filter_r } else { &mut v.moog_filter };
            f.set_params(cutoff, res, sr);
            return f.process(sample);
        }
        let f = if right { &mut v.sv_filter_r } else { &mut v.sv_filter };
        f.mode = svf_mode;
        f.set_params(cutoff, res, sr);
        f.process(sample)
    }

    fn process_voice(v: &mut Voice, p: &Params, t: &Tables, uni: &mut Unison, out_l: &mut [f32], out_r: &mut [f32], sr: f64) {
        if !v.is_active() {
            return;
        }

        // Pitch bend multiplier (applied to all frequencies)
        let bend_mult = if p.pitch_bend_sw != 0.0 { jsmath::pow(2.0, p.pitch_bend * p.pitch_bend_range / 12.0) } else { 1.0 };
        // Portamento rate coefficient (per sample)
        let porta_coeff = if p.portamento && p.portamento_time > 0.001 {
            1.0 - (-1.0 / (p.portamento_time * sr)).exp()
        } else {
            1.0
        };

        // LFO rate and shape follow the knobs while a note is held (they used
        // to be latched at note-on).
        v.lfo1.rate = p.lfo1_rate;
        v.lfo1.waveform = p.lfo1_waveform;
        v.lfo2.rate = p.lfo2_rate;
        v.lfo2.waveform = p.lfo2_waveform;

        // Unison: n stacked copies of the oscillator section, detuned across
        // +/- unisonDetune/2 cents and panned across unisonSpread.
        let n = js_max(1.0, js_min(MAX_UNISON as f64, to_int32(p.unison_count) as f64)) as usize;
        for u in 0..n {
            let pos = if n > 1 { u as f64 / (n - 1) as f64 - 0.5 } else { 0.0 };
            uni.ratio[u] = jsmath::pow(2.0, pos * p.unison_detune / 1200.0);
            let pan = pos * p.unison_spread;
            uni.gain_l[u] = (1.0 - 2.0 * pan).sqrt(); // equal power:
            uni.gain_r[u] = (1.0 + 2.0 * pan).sqrt(); // L^2 + R^2 = 2
        }
        // Detuned copies add in power, so 1/sqrt(n) keeps a single voice's level.
        let u_norm = 1.0 / (n as f64).sqrt();
        let stereo = n > 1 && p.unison_spread > 0.001;

        let use_osc2 = p.osc2_level > 0.001 || p.cross_mod_amount > 0.001 || (p.ring_mod && p.osc2_level > 0.001);
        let osc2_semi = p.osc2_octave + p.osc2_detune / 100.0;
        let osc2_ratio = jsmath::pow(2.0, osc2_semi / 12.0);
        let v_detune = v.detune_offset * p.drift_amount / 100.0;

        // SVF stability: the Chamberlin core (2x oversampled) diverges once
        // f = 2 sin(pi fc / 2sr) exceeds sqrt(q^2 + 4) - q; at low resonance
        // that is below the generic 0.45*sr clamp. Keep 5% margin.
        let mut svf_max = sr * 0.45;
        if p.filter_type != 0.0 {
            let res = js_max(0.0, js_min(1.0, p.filter_resonance));
            let q = 1.0 - res * 0.95;
            let f_max = 0.95 * ((q * q + 4.0).sqrt() - q);
            svf_max = js_min(svf_max, (2.0 * sr / PI) * js_min(1.0, f_max / 2.0).asin());
        }

        // Params cannot change inside a block, so the switches resolve once.
        let wave1 = wave_code(p.osc1_waveform);
        let wave2 = wave_code(p.osc2_waveform);
        let m = p.filter_mode;
        let svf_mode = if m == 1.0 {
            1
        } else if m == 2.0 {
            2
        } else if m == 3.0 {
            3
        } else {
            0
        };
        let ring = p.ring_mod && p.osc2_level > 0.001;

        for s in 0..out_l.len() {
            // Portamento: glide currentPitch toward targetNote
            if v.current_pitch != v.target_note {
                if porta_coeff >= 1.0 {
                    v.current_pitch = v.target_note;
                } else {
                    v.current_pitch += (v.target_note - v.current_pitch) * porta_coeff;
                    if (v.current_pitch - v.target_note).abs() < 0.001 {
                        v.current_pitch = v.target_note;
                    }
                }
            }

            if v.bend_step != 0.0 {
                v.bend += v.bend_step;
                if (v.bend_step > 0.0) == (v.bend >= v.bend_target) {
                    v.bend = v.bend_target;
                    v.bend_step = 0.0;
                }
            }
            let base_freq1 = 440.0 * jsmath::pow(2.0, (v.current_pitch + v.bend - 69.0 + v_detune) / 12.0) * bend_mult;

            // Drift
            v.drift_timer -= 1.0;
            if v.drift_timer <= 0.0 {
                v.drift_target = (random() - 0.5) * 10.0 * p.drift_amount;
                v.drift_timer = (sr * (1.0 + random() * 4.0)).floor();
            }
            v.drift_current += (v.drift_target - v.drift_current) * v.drift_smoothing;

            if v.pressure_step != 0.0 {
                v.pressure += v.pressure_step;
                if (v.pressure_step > 0.0) == (v.pressure >= v.pressure_target) {
                    v.pressure = v.pressure_target;
                    v.pressure_step = 0.0;
                }
            }
            v.lfo1.process();
            v.lfo2.process();

            // Envelopes
            let amp_level = v.amp_env.process();
            let filter_level = v.filter_env.process();
            v.mod_env.process();

            // Mod matrix accumulation
            let (mut pitch_mod, mut osc2_pitch_mod, mut cutoff_mod, mut pw_mod, mut amp_mod, mut pan_mod, mut res_mod) =
                (0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64);
            for slot in p.mods.iter() {
                if slot.src == ModSrc::Off || slot.dst == ModDst::Off || slot.amount_zero {
                    continue;
                }
                let val = Self::mod_value(slot.src, v) * slot.amount;
                match slot.dst {
                    ModDst::Pitch => pitch_mod += val * 2.0,          // ±2 semitones
                    ModDst::Osc2Pitch => osc2_pitch_mod += val * 24.0, // ±24 semitones
                    ModDst::Cutoff => cutoff_mod += val,
                    ModDst::Pwm => pw_mod += val * 0.4,
                    ModDst::Amp => amp_mod += val,
                    ModDst::Pan => pan_mod += val,
                    ModDst::Lfo1Rate => v.lfo1.rate = p.lfo1_rate * jsmath::pow(2.0, val * 2.0),
                    ModDst::Lfo2Rate => v.lfo2.rate = p.lfo2_rate * jsmath::pow(2.0, val * 2.0),
                    ModDst::Resonance => res_mod += val * 0.3,
                    _ => {}
                }
            }

            // Apply drift to frequency
            let drift_mult = jsmath::pow(2.0, v.drift_current / 1200.0);
            let pitch_mult_mod = if pitch_mod != 0.0 { jsmath::pow(2.0, pitch_mod / 12.0) } else { 1.0 };
            let osc2_pitch_mult = if osc2_pitch_mod != 0.0 { jsmath::pow(2.0, osc2_pitch_mod / 12.0) } else { 1.0 };
            let freq1 = base_freq1 * drift_mult * pitch_mult_mod;
            let freq2 = freq1 * osc2_ratio * osc2_pitch_mult;
            let pw = js_max(0.05, js_min(0.95, p.pulse_width + pw_mod));
            let ti1 = table_index(freq1);
            let ti2 = table_index(freq2);
            let dt1_base = freq1 / sr;
            let dt2_base = freq2 / sr;

            // Oscillator section, once per unison copy.
            let (mut sum_l, mut sum_r) = (0.0f64, 0.0f64);
            for u in 0..n {
                let r = uni.ratio[u];
                let dt1 = dt1_base * r;
                let dt2 = dt2_base * r;
                let mut ph1 = v.phases1[u];
                let mut ph2 = v.phases2[u];

                // Osc 2 first so it can modulate osc 1.
                let mut osc2 = 0.0;
                if use_osc2 {
                    if p.osc_sync && ph1 < dt1 {
                        ph2 = ph1 * (dt2 / dt1); // hard sync to osc 1's last wrap
                    }
                    osc2 = oscillator(t, &mut v.noise_state, ti2, ph2, wave2, pw);
                    ph2 += dt2;
                    if ph2 >= 1.0 {
                        ph2 -= ph2.floor();
                    }
                }

                // Osc 1, optionally frequency-modulated by osc 2. The deviation
                // can exceed the carrier, so the phase wraps both ways (it used
                // to wrap only upward and produced NaN from cross-mod 0.5 up).
                let mut dt1_eff = dt1;
                let mut ti = ti1;
                if p.cross_mod_amount > 0.001 && osc2 != 0.0 {
                    dt1_eff = dt1 * (1.0 + osc2 * p.cross_mod_amount * 4.0);
                    ti = table_index(dt1_eff * sr);
                }
                let osc1 = oscillator(t, &mut v.noise_state, ti, ph1, wave1, pw);
                ph1 += dt1_eff;
                if ph1 >= 1.0 || ph1 < 0.0 {
                    ph1 -= ph1.floor();
                }

                v.phases1[u] = ph1;
                v.phases2[u] = ph2;

                let x = if ring { osc1 * osc2 } else { osc1 * p.osc1_level + osc2 * p.osc2_level };
                sum_l += x * uni.gain_l[u];
                sum_r += x * uni.gain_r[u];
            }
            sum_l *= u_norm;
            sum_r *= u_norm;

            // Sub oscillator: square an octave below osc 1, PolyBLEP-corrected.
            let mut common = 0.0;
            if p.sub_level > 0.001 {
                let dt_s = dt1_base * 0.5;
                let sp = v.sub_phase;
                let mut sub = if sp < 0.5 { 1.0 } else { -1.0 };
                sub += poly_blep(sp, dt_s);
                let mut sp2 = sp + 0.5;
                if sp2 >= 1.0 {
                    sp2 -= 1.0;
                }
                sub -= poly_blep(sp2, dt_s);
                v.sub_phase += dt_s;
                if v.sub_phase >= 1.0 {
                    v.sub_phase -= 1.0;
                }
                common += sub * p.sub_level;
            }

            // Noise mixer (independent of the osc waveform selection)
            if p.noise_level > 0.001 {
                common += xorshift(&mut v.noise_state) * p.noise_level;
            }

            // Filter settings (shared by both sides)
            let base_cutoff = p.filter_cutoff * v.filter_cutoff_variation;
            let key_track_mod = p.filter_key_track * (v.note - 60.0) / 12.0;
            let env_mod = p.filter_env_amount * filter_level;
            let mut eff_cutoff = base_cutoff * jsmath::pow(2.0, key_track_mod + env_mod * 4.0 + cutoff_mod * 4.0);
            eff_cutoff = js_max(20.0, js_min(if p.filter_type == 0.0 { sr * 0.45 } else { svf_max }, eff_cutoff));
            let eff_res = js_max(0.0, js_min(1.0, p.filter_resonance + res_mod));

            let dc_bias = v.dc_bias;
            let sample_l = Self::voice_channel(p, sr, svf_mode, v, sum_l + common + dc_bias, eff_cutoff, eff_res, false);
            let sample_r = if stereo {
                Self::voice_channel(p, sr, svf_mode, v, sum_r + common + dc_bias, eff_cutoff, eff_res, true)
            } else {
                sample_l
            };

            // Amplitude
            let amp = amp_level * v.velocity * (1.0 + amp_mod) * VOICE_GAIN;

            // Pan
            let pan = js_clamp1(p.master_pan + pan_mod);
            let pan_l = ((pan + 1.0) * PI / 4.0).cos();
            let pan_r = ((pan + 1.0) * PI / 4.0).sin();

            // The outputs are Float32Arrays: each voice's sum rounds to f32.
            out_l[s] = (out_l[s] as f64 + sample_l * amp * pan_l) as f32;
            out_r[s] = (out_r[s] as f64 + sample_r * amp * pan_r) as f32;
        }
    }

    fn set_fx_param(&mut self, key: &str, value: &Value) {
        let mut it = key.split('.');
        let fx = it.next().unwrap_or("");
        let param = it.next();
        let third = it.next();
        let len = if param.is_none() { 1 } else if third.is_none() { 2 } else { 3 + it.count() };
        let param_s = param.unwrap_or("undefined");
        match fx {
            "dist" => self.distortion.set(param_s, value),
            "chorus" => self.chorus.set(param_s, value),
            "delay" => self.delay.set(param_s, value),
            "reverb" => self.reverb.set(param_s, value),
            "eq" => {
                // 'eq.<band>.<field>' - the page's EQ sliders.
                let band = if len == 3 { index_of(Value::Str(param_s.to_string()).num(), 3) } else { None };
                if let (Some(b), Some(field)) = (band, third) {
                    self.eq.bands[b].set(field, value);
                    self.eq.calc_coeffs(b);
                } else if param_s == "enabled" {
                    self.eq.enabled = value.truthy();
                }
            }
            _ => {}
        }
    }
}

impl Engine for VaSynth {
    fn new(sr: f64) -> Self {
        let tables = generate_wavetables(sr);
        let voices = (0..NUM_VOICES).map(|_| Voice::new(sr)).collect();
        VaSynth {
            sr,
            tables,
            voices,
            params: Params::new(),
            distortion: Distortion::new(),
            eq: BiquadEq::new(sr),
            chorus: Chorus::new(sr),
            delay: StereoDelay::new(sr),
            reverb: Freeverb::new(sr),
            unison: Unison { ratio: [0.0; MAX_UNISON], gain_l: [0.0; MAX_UNISON], gain_r: [0.0; MAX_UNISON] },
            // Output DC blocker (one-pole high-pass at ~5 Hz)
            dc_r: 1.0 - TWO_PI * 5.0 / sr,
            dc_xl: 0.0,
            dc_yl: 0.0,
            dc_xr: 0.0,
            dc_yr: 0.0,
        }
    }

    fn message(&mut self, msg: &Value, _out: &mut Outbox) {
        let voice = index_of(sw(msg.get("voice")), NUM_VOICES);
        match msg.get("type").str_or("") {
            "noteOn" => {
                let Some(vi) = voice else { return };
                let p = &self.params;
                let v = &mut self.voices[vi];
                let legato = msg.get("legato").truthy();
                if !legato {
                    // Set LFO params BEFORE noteOn so reset() sees delay/fadeIn.
                    v.lfo1.rate = p.lfo1_rate;
                    v.lfo1.waveform = p.lfo1_waveform;
                    v.lfo1.sync = p.lfo1_sync;
                    v.lfo1.delay = p.lfo1_delay;
                    v.lfo1.fade_in = p.lfo1_fade_in;
                    v.lfo2.rate = p.lfo2_rate;
                    v.lfo2.waveform = p.lfo2_waveform;
                    v.lfo2.sync = p.lfo2_sync;
                    v.lfo2.delay = p.lfo2_delay;
                    v.lfo2.fade_in = p.lfo2_fade_in;
                }
                // A voice still sounding (retrigger, steal, portamento) keeps
                // its oscillator and filter state: zeroing a filter carrying
                // signal is a step in the output.
                let was_sounding = v.is_active();
                v.note_on(field_num(msg, "note"), field_num(msg, "velocity"), legato, p.drift_amount);
                if !legato {
                    // Envelope params with analog jitter, floored at 1 ms after
                    // the jitter (below that the Envelope jumps in one sample).
                    let jitter = || 0.95 + random() * 0.1;
                    let t = |x: f64| js_max(0.001, x);
                    let a = t(p.amp_attack * jitter());
                    let d = t(p.amp_decay * jitter());
                    let r = t(p.amp_release * jitter());
                    v.amp_env.set_params(a, d, p.amp_sustain, r);
                    let a = t(p.filter_attack * jitter());
                    let d = t(p.filter_decay * jitter());
                    let r = t(p.filter_release * jitter());
                    v.filter_env.set_params(a, d, p.filter_sustain, r);
                    v.mod_env.set_params(t(p.mod_attack), t(p.mod_decay), p.mod_sustain, t(p.mod_release));
                    if !was_sounding {
                        // Free-running oscillators; stacked unison voices start
                        // at random phases so the stack is not phase-locked.
                        if p.unison_count > 1.0 {
                            for u in 0..MAX_UNISON {
                                v.phases1[u] = random();
                                v.phases2[u] = random();
                            }
                        }
                        v.reset_filters();
                    }
                }
            }
            "noteOff" => {
                if let Some(vi) = voice {
                    self.voices[vi].note_off();
                }
            }
            "bend" => {
                // One voice's pitch: glide to `value` semitones over `time` s.
                if let Some(vi) = voice {
                    let v = &mut self.voices[vi];
                    v.bend_target = field_num(msg, "value");
                    let time = msg.get("time");
                    let n = (if time.truthy() { time.num() } else { 0.0 }) * self.sr;
                    if n < 1.0 {
                        v.bend = v.bend_target;
                        v.bend_step = 0.0;
                    } else {
                        v.bend_step = (v.bend_target - v.bend) / n;
                    }
                }
            }
            "pressure" => {
                // Aftertouch for one voice: glide to `value` (0..1) over `time` s.
                if let Some(vi) = voice {
                    let v = &mut self.voices[vi];
                    v.pressure_target = js_max(0.0, js_min(1.0, field_num(msg, "value")));
                    let time = msg.get("time");
                    let n = js_max(1.0, (if time.truthy() { time.num() } else { 0.0 }) * self.sr);
                    v.pressure_step = (v.pressure_target - v.pressure) / n;
                }
            }
            "param" => {
                // A non-string param makes the JS throw: nothing changes.
                let Some(param) = msg.get("param").as_str() else { return };
                // An absent value is `undefined`: NaN in arithmetic, falsy, !== 0.
                let undef = Value::Num(f64::NAN);
                let value = if msg.has("value") { msg.get("value") } else { &undef };
                if param.starts_with("mod.") {
                    // e.g. mod.0.src, mod.1.dst, mod.2.amount
                    let mut parts = param.split('.').skip(1);
                    let idx = js_parse_int(parts.next());
                    if let (Some(i), Some(field)) = (index_of(idx, 4), parts.next()) {
                        self.params.mods[i].set(field, value);
                    }
                } else if param.starts_with("eq.") {
                    let band = js_parse_int(param.split('.').nth(1));
                    if let Some(b) = index_of(band, 3) {
                        self.eq.bands[b].set("gain", value);
                        self.eq.calc_coeffs(b);
                    }
                } else if let Some(rest) = param.strip_prefix("fx.") {
                    self.set_fx_param(rest, value);
                } else {
                    self.params.set(param, value);
                }
            }
            "preset" => {
                // Object.assign(this.params, msg.params): no reset to defaults.
                for (k, v) in msg.get("params").fields() {
                    self.params.set(k, v);
                }
                let fx = msg.get("fx");
                if fx.truthy() {
                    let d = fx.get("distortion");
                    if d.truthy() {
                        for (k, v) in d.fields() {
                            self.distortion.set(k, v);
                        }
                    }
                    let c = fx.get("chorus");
                    if c.truthy() {
                        self.chorus.assign(c);
                    }
                    let dl = fx.get("delay");
                    if dl.truthy() {
                        self.delay.assign(dl);
                    }
                    let r = fx.get("reverb");
                    if r.truthy() {
                        self.reverb.assign(r);
                    }
                    let eq = fx.get("eq");
                    if eq.truthy() {
                        self.eq.enabled = eq.get("enabled").truthy();
                        let bands = eq.get("bands");
                        if bands.truthy() && bands.is_arr() {
                            let list = bands.arr();
                            for (i, b) in list.iter().take(3).enumerate() {
                                for (k, v) in b.fields() {
                                    self.eq.bands[i].set(k, v);
                                }
                            }
                            // A fourth band makes Object.assign(undefined) throw
                            // before the recalc.
                            if list.len() <= 3 {
                                self.eq.recalc_all();
                            }
                        }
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
            Self::process_voice(v, &self.params, &self.tables, &mut self.unison, out_l, out_r, sr);
        }

        // Master volume
        let vol = self.params.master_volume;
        let dc_r = self.dc_r;
        // Effects chain: Distortion → EQ → Chorus → Delay → Reverb
        for s in 0..out_l.len() {
            // DC blocker ahead of the effects: per-note dcBias, the filter's
            // asymmetric saturation and asymmetric waveforms otherwise sum
            // into an offset that pushes the output clipper off-centre.
            let xl = out_l[s] as f64;
            let xr = out_r[s] as f64;
            self.dc_yl = xl - self.dc_xl + dc_r * self.dc_yl;
            self.dc_xl = xl;
            self.dc_yr = xr - self.dc_xr + dc_r * self.dc_yr;
            self.dc_xr = xr;
            let l = self.dc_yl * vol;
            let r = self.dc_yr * vol;

            let (l, r) = self.distortion.process(l, r);
            let (l, r) = self.eq.process(l, r);
            let (l, r) = self.chorus.process(l, r);
            let (l, r) = self.delay.process(l, r);
            let (l, r) = self.reverb.process(l, r);

            // Output protection: linear below the knee, tanh-shaped above it.
            out_l[s] = soft_clip(l) as f32;
            out_r[s] = soft_clip(r) as f32;
        }
    }
}

export_engine!(VaSynth);

