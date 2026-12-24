//! WaveSynth: port of `js/ws-processor.js` (Wavestation-inspired wavetable /
//! wave-sequence synth: 20 band-limited base waves × 11 octave tables, two
//! oscillators each in single / scan / sequence mode, Moog ladder or TPT SVF,
//! four envelopes, two LFOs, a 4-slot mod matrix, chorus → delay → reverb and
//! a soft limiter). The JS is the reference; `tests/parity.mjs` renders both
//! and requires them to agree sample for sample.
//!
//! Precision follows the JS: everything computes in f64, the wave tables and
//! the per-block smoothed knob buffers are f32 (they are `Float32Array`s in
//! the JS), and the voices accumulate straight into the f32 output block
//! (`outL[s] += …` on a `Float32Array`), so every voice sum is rounded to f32
//! exactly where the JS rounds it.
//!
//! JS value semantics reproduced: fields compared with `===` (osc `mode`,
//! `filterType`, `filterMode`, LFO `waveform`, sequence `loopMode`, mod-slot
//! `amount === 0`) are kept as "strict numbers" (NaN for any non-number, so
//! no comparison matches); fields used in arithmetic go through ToNumber; a
//! field missing from a message object is `undefined`, i.e. NaN.

use dsp::{js_clamp1, Envelope, FxChain, MoogFilter, PI, TWO_PI};
use host::{export_engine, random, Ctx, Engine, Outbox, Value};

const NUM_VOICES: usize = 8;
const WAVE_SIZE: usize = 2048;
const NUM_WAVES: usize = 20;
const NUM_OCTAVES: usize = 11;
const MAX_HARMONICS: usize = WAVE_SIZE / 2 - 1;
/// One guard sample per table so interpolation needs no wrap mask.
const TBL: usize = WAVE_SIZE + 1;
const BASE_FREQ: f64 = 16.3516; // C0: table k covers C(k)..C(k+1)
const DECLICK_TAU: f64 = 0.0015; // s, bleed-off of a retrigger jump
const SMOOTH_TAU: f64 = 0.005; // s, knob de-zipper
const NUM_SMOOTH: usize = 6; // logCut, scanA, scanB, levA, levB, vol
const SM_LOGCUT: usize = 0;
const SM_SCAN_A: usize = 1;
const SM_SCAN_B: usize = 2;
const SM_LEV_A: usize = 3;
const SM_LEV_B: usize = 4;
const SM_VOL: usize = 5;

// ─── JS semantics helpers ───────────────────────────────────────────────────

/// `Math.max(a, b)`: NaN wins, +0 beats -0.
#[inline(always)]
fn js_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a > b {
        a
    } else if b > a {
        b
    } else if a.is_sign_positive() {
        a
    } else {
        b
    }
}

/// `Math.min(a, b)`: NaN wins, -0 beats +0.
#[inline(always)]
fn js_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a < b {
        a
    } else if b < a {
        b
    } else if a.is_sign_negative() {
        a
    } else {
        b
    }
}

/// `x | 0` (ToInt32 of a number).
#[inline]
fn to_int32(x: f64) -> i32 {
    if !x.is_finite() {
        return 0;
    }
    let m = x.trunc().rem_euclid(4_294_967_296.0);
    (m as u32) as i32
}

/// JS truthiness of a number.
#[inline(always)]
fn truthy_num(x: f64) -> bool {
    x != 0.0 && !x.is_nan()
}

/// A value compared with `===` against numbers: non-numbers match nothing.
fn strict(v: &Value) -> f64 {
    match v {
        Value::Num(n) => *n,
        _ => f64::NAN,
    }
}

/// `obj.key` used in arithmetic: absent is `undefined` → NaN.
fn field_num(obj: &Value, key: &str) -> f64 {
    if obj.has(key) {
        obj.get(key).num()
    } else {
        f64::NAN
    }
}

/// `parseInt(s)` for the decimal indices of `mod.<i>.<field>`.
fn parse_int(s: &str) -> Option<i64> {
    let t = s.trim_start();
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let mut n: i64 = 0;
    let mut any = false;
    for b in digits.bytes() {
        if !b.is_ascii_digit() {
            break;
        }
        any = true;
        n = n.saturating_mul(10).saturating_add((b - b'0') as i64);
    }
    if !any {
        None
    } else if neg {
        Some(-n)
    } else {
        Some(n)
    }
}

/// `this.voices[msg.voice]`: an integer number or its canonical string.
fn voice_index(v: &Value) -> Option<usize> {
    let n = match v {
        Value::Num(n) => *n,
        Value::Str(s) => {
            let i = s.parse::<usize>().ok()?;
            if i.to_string() != *s {
                return None;
            }
            i as f64
        }
        _ => return None,
    };
    if n >= 0.0 && n < NUM_VOICES as f64 && n == n.trunc() {
        Some(n as usize)
    } else {
        None
    }
}

// ─── FFT (radix-2, in place) — only used to build the wave bank ────────────

fn fft(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -TWO_PI / len as f64;
        let (wr, wi) = (ang.cos(), ang.sin());
        let half = len >> 1;
        let mut i = 0;
        while i < n {
            let (mut cr, mut ci) = (1.0f64, 0.0f64);
            for k in 0..half {
                let a = i + k;
                let b = a + half;
                let vr = re[b] * cr - im[b] * ci;
                let vi = re[b] * ci + im[b] * cr;
                re[b] = re[a] - vr;
                im[b] = im[a] - vi;
                re[a] += vr;
                im[a] += vi;
                let t = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = t;
            }
            i += len;
        }
        len <<= 1;
    }
}

// ─── Wave Bank Generation (band-limited per octave) ─────────────────────────
// Stored flat: table (wave w, octave k) starts at (w * NUM_OCTAVES + k) * TBL.
//
// Table k serves C(k)..C(k+1) and is crossfaded into table k+1 across that
// octave, so it must be alias-free up to the TOP of the octave. Harmonics may
// reach sr - 20 kHz rather than sr/2: anything between folds back above
// 20 kHz, which is inaudible. Every table of a wave shares one gain (the
// full-band table's peak), so the fundamental keeps its level up the keyboard.

const FORMULA_SIZE: usize = 16384; // fine enough that the analysis itself does not alias

fn make_wave(n: usize, f: impl Fn(f64) -> f64) -> Vec<f64> {
    (0..n).map(|i| f(i as f64 / n as f64)).collect()
}

fn additive_wave(amps: &[f64]) -> Vec<f64> {
    make_wave(4096, |t| {
        let mut s = 0.0;
        for (i, &a) in amps.iter().enumerate() {
            if a != 0.0 {
                s += a * (TWO_PI * (i + 1) as f64 * t).sin();
            }
        }
        s
    })
}

/// `Array.from({length: n}, (_, i) => f(i + 1))`
fn amps(n: usize, f: impl Fn(f64) -> f64) -> Vec<f64> {
    (0..n).map(|i| f((i + 1) as f64)).collect()
}

fn base_waves() -> Vec<Vec<f64>> {
    let fs = FORMULA_SIZE;
    vec![
        // 0: Sine
        make_wave(fs, |t| (TWO_PI * t).sin()),
        // 1: Triangle
        make_wave(fs, |t| if t < 0.5 { 4.0 * t - 1.0 } else { 3.0 - 4.0 * t }),
        // 2: Saw
        make_wave(fs, |t| 1.0 - 2.0 * t),
        // 3: Square
        make_wave(fs, |t| if t < 0.5 { 1.0 } else { -1.0 }),
        // 4: Pulse 25%
        make_wave(fs, |t| if t < 0.25 { 1.0 } else { -1.0 }),
        // 5: Pulse 12%
        make_wave(fs, |t| if t < 0.125 { 1.0 } else { -1.0 }),
        // 6: Half Sine
        make_wave(fs, |t| (PI * t).sin()),
        // 7: Rectified Sine
        make_wave(fs, |t| js_max(0.0, (TWO_PI * t).sin())),
        // 8: Organ 1
        additive_wave(&[1.0, 0.8, 0.6, 0.4, 0.0, 0.0, 0.0, 0.15]),
        // 9: Organ 2 (hollow)
        additive_wave(&[1.0, 0.0, 0.7, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0, 0.0, 0.2]),
        // 10: Organ 3 (full)
        additive_wave(&[1.0, 1.0, 1.0, 0.8, 0.6, 0.5, 0.4, 0.3, 0.2]),
        // 11: Brass
        additive_wave(&amps(24, |n| 1.0 / n.powf(0.6))),
        // 12: Strings
        additive_wave(&amps(32, |n| (if n % 2.0 == 0.0 { 0.7 } else { 1.0 }) / n.powf(0.8))),
        // 13: Choir (formant peaks at harmonics 4-6, 10-12)
        additive_wave(&amps(24, |n| {
            if (4.0..=6.0).contains(&n) {
                0.8 / n
            } else if (10.0..=12.0).contains(&n) {
                0.5 / n
            } else {
                0.2 / n
            }
        })),
        // 14: Bell
        additive_wave(&amps(16, |n| match n as u32 {
            1 => 1.0,
            3 => 0.8,
            5 => 0.6,
            9 => 0.5,
            13 => 0.3,
            _ => 0.05,
        })),
        // 15: Metallic (every 3rd harmonic boosted)
        additive_wave(&amps(24, |n| if n % 3.0 == 0.0 { 0.8 / n.sqrt() } else { 0.15 / n })),
        // 16: Digital 1
        additive_wave(&amps(24, |n| (if n % 2.0 == 0.0 { 0.3 } else { 1.0 }) / n.powf(0.7))),
        // 17: Digital 2 (odd harmonics, flat)
        additive_wave(&amps(16, |n| if n % 2.0 == 0.0 { 0.0 } else { 0.5 })),
        // 18: FM
        make_wave(fs, |t| (TWO_PI * t + (TWO_PI * 3.0 * t).sin() * 2.0).sin()),
        // 19: Noise (frozen random, smoothed) — defined at 4096 points; the
        // smoothing passes set its spectrum, so the size is part of the sound.
        {
            let mut w = vec![0.0f64; 4096];
            let mut seed: i32 = 0xDEAD;
            for x in w.iter_mut() {
                // JS int32 xorshift: `<<` wraps to 32 bits, `>>` is arithmetic.
                seed ^= seed.wrapping_shl(13);
                seed ^= seed >> 17;
                seed ^= seed.wrapping_shl(5);
                *x = (seed & 0xFFFF) as f64 / 32768.0 - 1.0;
            }
            for _ in 0..4 {
                for i in 1..4096 - 1 {
                    w[i] = w[i] * 0.5 + (w[i - 1] + w[i + 1]) * 0.25;
                }
            }
            w
        },
    ]
}

fn generate_wave_bank(sr: f64) -> Vec<f32> {
    let base = base_waves();
    let limit_hz = js_max(sr / 2.0, sr - 20000.0);
    let mut bank = vec![0.0f32; NUM_WAVES * NUM_OCTAVES * TBL];
    let mut re = vec![0.0f64; WAVE_SIZE];
    let mut im = vec![0.0f64; WAVE_SIZE];

    for (w, src) in base.iter().enumerate() {
        let n = src.len();
        let nf = n as f64;
        let mut xr = src.clone();
        let mut xi = vec![0.0f64; n];
        fft(&mut xr, &mut xi);
        let max_h = MAX_HARMONICS.min(n / 2 - 1);

        // Phase-align: time-shift so the fundamental is in sine phase, so a
        // crossfade between waves does not rotate the fundamental's phase
        // (a pitch bend and a level dip in the middle of every crossfade).
        let (fr, fi) = (xr[1], xi[1]);
        let mut shift = 0.0;
        if fr.hypot(fi) > 1e-6 * nf {
            shift = (fi.atan2(fr) + PI / 2.0) / TWO_PI;
        }

        let mut gain = 0.0f64;
        for oct in 0..NUM_OCTAVES {
            let top_freq = BASE_FREQ * 2f64.powf((oct + 1) as f64);
            let h_lim = (limit_hz / top_freq).floor();
            let h_max = js_max(1.0, js_min(max_h as f64, h_lim)) as usize;
            re.fill(0.0);
            im.fill(0.0);
            for h in 1..=h_max {
                // X[h]·e^{-i2πh·shift}, then conj for the inverse-by-forward trick.
                let a = -TWO_PI * h as f64 * shift;
                let (c, s) = (a.cos(), a.sin());
                let zr = xr[h] * c - xi[h] * s;
                let zi = xr[h] * s + xi[h] * c;
                re[h] = zr;
                im[h] = -zi;
                re[WAVE_SIZE - h] = zr;
                im[WAVE_SIZE - h] = zi;
            }
            fft(&mut re, &mut im);
            let off = (w * NUM_OCTAVES + oct) * TBL;
            let table = &mut bank[off..off + TBL];
            for i in 0..WAVE_SIZE {
                table[i] = (re[i] / nf) as f32;
            }
            table[WAVE_SIZE] = table[0];
            if oct == 0 {
                for &x in table[..WAVE_SIZE].iter() {
                    gain = js_max(gain, (x as f64).abs());
                }
                gain = if gain > 1e-6 { 1.0 / gain } else { 1.0 };
            }
            for x in table.iter_mut() {
                *x = (*x as f64 * gain) as f32;
            }
        }
    }
    bank
}

// ─── Read from wavetable ────────────────────────────────────────────────────
// `oct` is the pitch in octaves above C0 (fractional); the two tables either
// side of it are crossfaded so brightness is continuous in pitch. Where the
// JS would index past a table (NaN phase/pitch; it then reads `undefined` or
// throws) this returns NaN.

#[inline(always)]
fn read_wave(bank: &[f32], wave: usize, phase: f64, oct: f64) -> f64 {
    let (k, t) = if oct <= 0.0 {
        (0usize, 0.0)
    } else if oct >= (NUM_OCTAVES - 1) as f64 {
        (NUM_OCTAVES - 1, 0.0)
    } else if oct.is_nan() {
        return f64::NAN;
    } else {
        let kf = oct.floor();
        (kf as usize, oct - kf)
    };
    let pos = phase * WAVE_SIZE as f64;
    let i0 = to_int32(pos);
    if !(0..WAVE_SIZE as i32).contains(&i0) {
        return f64::NAN;
    }
    let i0 = i0 as usize;
    let frac = pos - i0 as f64;
    let w0 = (wave * NUM_OCTAVES + k) * TBL + i0;
    let (p0, p1) = (bank[w0] as f64, bank[w0 + 1] as f64);
    let a = p0 + frac * (p1 - p0);
    if t == 0.0 {
        return a;
    }
    let w1 = w0 + TBL; // same wave, octave k + 1
    let (q0, q1) = (bank[w1] as f64, bank[w1 + 1] as f64);
    let b = q0 + frac * (q1 - q0);
    a + (b - a) * t
}

/// Crossfade between two adjacent waves based on fractional position.
#[inline]
fn read_wave_scan(bank: &[f32], position: f64, phase: f64, oct: f64) -> f64 {
    let max_idx = NUM_WAVES - 1;
    let pos = js_max(0.0, js_min(1.0, position)) * max_idx as f64;
    if pos.is_nan() {
        return f64::NAN; // the JS indexes bank[NaN] and throws
    }
    let idx_a = pos.floor();
    let ia = idx_a as usize;
    let ib = (ia + 1).min(max_idx);
    let mix = pos - idx_a;
    let a = read_wave(bank, ia, phase, oct);
    if mix == 0.0 {
        return a;
    }
    let b = read_wave(bank, ib, phase, oct);
    a + (b - a) * mix
}

/// `this.bank[i]` for a sequence wave (`wave % NUM_WAVES`). The JS throws on
/// a non-integer or negative index; bank 0 stands in.
#[inline(always)]
fn seq_wave_index(a: f64) -> usize {
    if a >= 0.0 && a < NUM_WAVES as f64 && a == a.trunc() {
        a as usize
    } else {
        0
    }
}

// ─── State-variable filter (12 dB) ──────────────────────────────────────────
// Trapezoidal / zero-delay-feedback SVF (Zavalishin; Simper's formulation).
// Replaces dsp-lib's Chamberlin SVFilter in this synth only: that loop goes
// unstable (NaN) above ~sr/3 with low resonance, reachable with key tracking
// and envelope. Same modes, Q mapping (k = 1 - 0.95·res) and bandpass gain.

struct TptSvf {
    ic1: f64,
    ic2: f64,
    mode: f64, // strict: 1=HP, 2=BP, 3=Notch, anything else LP
    k: f64,
    a1: f64,
    a2: f64,
    a3: f64,
}

impl TptSvf {
    fn new() -> Self {
        TptSvf { ic1: 0.0, ic2: 0.0, mode: 0.0, k: 1.0, a1: 1.0, a2: 0.0, a3: 0.0 }
    }
    fn reset(&mut self) {
        self.ic1 = 0.0;
        self.ic2 = 0.0;
    }
    #[inline]
    fn set_params(&mut self, cutoff: f64, resonance: f64, sr: f64) {
        let fc = js_min(cutoff, sr * 0.49);
        let g = (PI * fc / sr).tan();
        let k = 1.0 - resonance * 0.95;
        self.k = k;
        self.a1 = 1.0 / (1.0 + g * (g + k));
        self.a2 = g * self.a1;
        self.a3 = g * self.a2;
    }
    #[inline]
    fn process(&mut self, v0: f64) -> f64 {
        let v3 = v0 - self.ic2;
        let v1 = self.a1 * self.ic1 + self.a2 * v3;
        let v2 = self.ic2 + self.a2 * self.ic1 + self.a3 * v3;
        self.ic1 = 2.0 * v1 - self.ic1;
        self.ic2 = 2.0 * v2 - self.ic2;
        let m = self.mode;
        if m == 1.0 {
            v0 - self.k * v1 - v2
        } else if m == 2.0 {
            v1
        } else if m == 3.0 {
            v0 - self.k * v1
        } else {
            v2
        }
    }
}

// ─── LFO ────────────────────────────────────────────────────────────────────

struct Lfo {
    sr: f64,
    phase: f64,
    rate: f64,
    waveform: f64, // strict (a `switch`)
    sync: bool,
    value: f64,
    sh_value: f64,
    sh_start: f64,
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
            sh_start: 0.0,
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

    #[inline]
    fn process(&mut self) -> f64 {
        let dt = self.rate / self.sr;
        self.prev_phase = self.phase;
        self.phase += dt;
        if self.phase >= 1.0 {
            self.phase -= 1.0;
        }

        self.elapsed += 1.0 / self.sr;
        if self.elapsed < self.delay {
            self.fade_level = 0.0;
        } else if self.fade_in > 0.001 {
            self.fade_level = js_min(1.0, (self.elapsed - self.delay) / self.fade_in);
        } else {
            self.fade_level = 1.0;
        }

        // `switch` with strict equality: any other waveform keeps the last value.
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
            // S&H
            if self.phase < self.prev_phase {
                self.sh_value = random() * 2.0 - 1.0;
            }
            self.value = self.sh_value;
        } else if w == 5.0 {
            // Smooth random: a raised-cosine glide to a new random target every
            // cycle (was a fixed 0.01/sample slew, i.e. S&H with rounded edges).
            if self.phase < self.prev_phase {
                self.sh_start = self.sh_value;
                self.sh_target = random() * 2.0 - 1.0;
            }
            self.sh_value =
                self.sh_start + (self.sh_target - self.sh_start) * (0.5 - 0.5 * (PI * self.phase).cos());
            self.value = self.sh_value;
        }
        self.value *= self.fade_level;
        self.value
    }
}

// ─── Wave Sequencer ─────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
struct Step {
    wave: f64,
    duration: f64,  // ms
    crossfade: f64, // 0-1
}

/// Sequence data as the processor keeps it: `steps || []`, `loopMode || 0`
/// (compared with `===` later), `speed || 1.0`.
#[derive(Clone)]
struct SeqData {
    steps: Vec<Step>,
    loop_mode: f64,
    speed: f64,
}

impl SeqData {
    fn empty() -> Self {
        SeqData { steps: Vec::new(), loop_mode: 0.0, speed: 1.0 }
    }
    fn from_value(v: &Value) -> Self {
        let steps = v
            .get("steps")
            .arr()
            .iter()
            .map(|s| Step {
                wave: field_num(s, "wave"),
                duration: field_num(s, "duration"),
                crossfade: field_num(s, "crossfade"),
            })
            .collect();
        let lm = v.get("loopMode");
        let sp = v.get("speed");
        SeqData {
            steps,
            loop_mode: if lm.truthy() { strict(lm) } else { 0.0 },
            speed: if sp.truthy() { sp.num() } else { 1.0 },
        }
    }
}

struct WaveSequencer {
    steps: Vec<Step>,
    loop_mode: f64, // 0=off, 1=forward, 2=pingpong (strict)
    speed: f64,
    position: f64, // ms elapsed in current playback
    direction: f64,
    active: bool,
    current_step: usize,
    total: f64,
    wave_a: f64,
    wave_b: f64,
    mix: f64,
}

impl WaveSequencer {
    fn new() -> Self {
        WaveSequencer {
            steps: Vec::new(),
            loop_mode: 0.0,
            speed: 1.0,
            position: 0.0,
            direction: 1.0,
            active: false,
            current_step: 0,
            total: 0.0,
            wave_a: 0.0,
            wave_b: 0.0,
            mix: 0.0,
        }
    }

    /// Runs from `message` (noteOn), not `process`: growing the Vec is fine.
    fn set_steps(&mut self, steps: &[Step]) {
        self.steps.clear();
        self.steps.extend_from_slice(steps);
        self.total = 0.0;
        for s in steps {
            self.total += js_max(0.0, s.duration);
        }
    }

    fn reset(&mut self) {
        self.position = 0.0;
        self.current_step = 0;
        self.direction = 1.0;
    }

    #[inline]
    fn locate(&self) -> (usize, f64) {
        let mut accum = 0.0;
        let n = self.steps.len();
        for i in 0..n {
            let dur = self.steps[i].duration;
            if self.position < accum + dur || i == n - 1 {
                return (i, self.position - accum);
            }
            accum += dur;
        }
        (0, 0.0)
    }

    /// Sets wave_a / wave_b / mix — two wave indices and crossfade amount.
    #[inline]
    #[allow(clippy::neg_cmp_op_on_partial_ord)] // `!(total > 0)`: NaN counts as empty
    fn tick(&mut self, sample_rate: f64) {
        let n = self.steps.len();
        if !self.active || n == 0 || !(self.total > 0.0) {
            let w = if n > 0 { self.steps[0].wave } else { 0.0 };
            self.wave_a = w;
            self.wave_b = w;
            self.mix = 0.0;
            return;
        }

        self.position += (1000.0 / sample_rate) * self.speed * self.direction;
        let total = self.total;
        let mut at_end = false;

        if self.position >= total || self.position < 0.0 {
            if self.loop_mode == 1.0 {
                // forward loop
                self.position %= total;
                if self.position < 0.0 {
                    self.position += total;
                }
            } else if self.loop_mode == 2.0 {
                // pingpong
                self.direction *= -1.0;
                self.position = js_max(0.0, js_min(total - 1.0, self.position));
            } else {
                self.position = total;
                at_end = true;
            }
        }

        let (mut step, mut pos_in_step) = self.locate();
        if at_end {
            step = n - 1;
            pos_in_step = self.steps[step].duration;
        }
        self.current_step = step;

        let cur = self.steps[step];
        let wave_a = cur.wave;
        // Only a forward loop wraps from the last step to the first. A one-shot
        // sequence holds its last wave, and a ping-pong turns around on it —
        // neither may fade into step 1.
        let next = if self.loop_mode == 1.0 { (step + 1) % n } else { (step + 1).min(n - 1) };
        let xfade = cur.crossfade;
        if next != step && xfade > 0.001 {
            let xfade_dur = cur.duration * xfade;
            let xfade_start = cur.duration - xfade_dur;
            if pos_in_step >= xfade_start {
                self.wave_a = wave_a;
                self.wave_b = self.steps[next].wave;
                self.mix = js_min(1.0, (pos_in_step - xfade_start) / xfade_dur);
                return;
            }
        }
        self.wave_a = wave_a;
        self.wave_b = wave_a;
        self.mix = 0.0;
    }
}

/// The wave pair an oscillator is actually playing in sequence mode; a hard
/// cut to a new pair waits for the oscillator's cycle boundary.
struct SeqPlay {
    a: f64,
    b: f64,
    mix: f64,
    fresh: bool,
    wrapped: bool,
}

impl SeqPlay {
    fn new() -> Self {
        SeqPlay { a: 0.0, b: 0.0, mix: 0.0, fresh: true, wrapped: false }
    }
}

// ─── Voice ──────────────────────────────────────────────────────────────────

struct Voice {
    /// Set by the first noteOn and never cleared, as in the JS: after a
    /// voice's first note, `currentPitch` is never snapped to a new note.
    active: bool,
    note: f64,
    velocity: f64,
    current_pitch: f64,
    target_note: f64,
    phase_a: f64,
    phase_b: f64,
    amp_env: Envelope,
    filter_env: Envelope,
    wave_env: Envelope,
    mod_env: Envelope,
    moog: MoogFilter,
    svf: TptSvf,
    lfo1: Lfo,
    lfo2: Lfo,
    seq_a: WaveSequencer,
    seq_b: WaveSequencer,
    play_a: SeqPlay,
    play_b: SeqPlay,
    // Retrigger declicker: the jump between the old and the new sound is
    // bled off over DECLICK_TAU instead of being played as a step.
    last_out: f64,
    prev_out: f64,
    declick: f64,
    declick_pending: bool,
    /// No random per-voice detune: a PPG-style machine's digital oscillators
    /// were dead in tune (kept so the pitch sum has the JS's terms).
    detune_offset: f64,
}

impl Voice {
    fn new(sr: f64) -> Self {
        Voice {
            active: false,
            note: 60.0,
            velocity: 0.0,
            current_pitch: 60.0,
            target_note: 60.0,
            phase_a: 0.0,
            phase_b: 0.0,
            amp_env: Envelope::new(sr),
            filter_env: Envelope::new(sr),
            wave_env: Envelope::new(sr),
            mod_env: Envelope::new(sr),
            moog: MoogFilter::new(),
            svf: TptSvf::new(),
            lfo1: Lfo::new(sr),
            lfo2: Lfo::new(sr),
            seq_a: WaveSequencer::new(),
            seq_b: WaveSequencer::new(),
            play_a: SeqPlay::new(),
            play_b: SeqPlay::new(),
            last_out: 0.0,
            prev_out: 0.0,
            declick: 0.0,
            declick_pending: false,
            detune_offset: 0.0,
        }
    }

    fn note_on(&mut self, note: f64, velocity: f64, legato: bool) {
        let was_active = self.active;
        let sounding = self.amp_env.is_active();
        self.active = true;
        self.note = note;
        self.target_note = note;
        self.velocity = velocity / 127.0;

        if legato && was_active {
            return;
        }

        if !was_active {
            self.current_pitch = note;
        }
        self.amp_env.gate(true);
        self.filter_env.gate(true);
        self.wave_env.gate(true);
        self.mod_env.gate(true);
        self.lfo1.reset();
        self.lfo2.reset();
        self.seq_a.reset();
        self.seq_b.reset();
        self.play_a.wrapped = false;
        self.play_b.wrapped = false;
        if sounding {
            // Stolen / retriggered while still audible: keep the filter state
            // (zeroing it mid-note was a click) and declick whatever else jumps.
            // The restarted wave sequence cuts over at the next cycle boundary.
            self.declick_pending = true;
        } else {
            self.play_a.fresh = true;
            self.play_b.fresh = true;
            self.moog.reset();
            self.svf.reset();
            self.declick = 0.0;
        }
    }

    fn note_off(&mut self) {
        self.amp_env.gate(false);
        self.filter_env.gate(false);
        self.wave_env.gate(false);
        self.mod_env.gate(false);
    }

    #[inline]
    fn is_active(&self) -> bool {
        self.amp_env.is_active()
    }
}

// ─── Parameters ─────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
struct Osc {
    wave: f64,
    mode: f64, // strict: 0 single, 1 scan, anything else sequence
    scan_pos: f64,
    level: f64,
}

impl Osc {
    fn set(&mut self, field: &str, v: &Value) {
        match field {
            "wave" => self.wave = v.num(),
            "mode" => self.mode = strict(v),
            "scanPos" => self.scan_pos = v.num(),
            "level" => self.level = v.num(),
            _ => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Src {
    Off,
    Lfo1,
    Lfo2,
    ModEnv,
    WaveEnv,
    Velocity,
    KeyFollow,
    /// Any other value (including `undefined`): not 'off', reads as 0.
    Other,
}

#[derive(Clone, Copy, PartialEq)]
enum Dst {
    Off,
    Pitch,
    Cutoff,
    Amp,
    Pan,
    Lfo1Rate,
    Lfo2Rate,
    WavePosA,
    WavePosB,
    Other,
}

fn parse_src(v: &Value) -> Src {
    match v.as_str() {
        Some("off") => Src::Off,
        Some("lfo1") => Src::Lfo1,
        Some("lfo2") => Src::Lfo2,
        Some("modEnv") => Src::ModEnv,
        Some("waveEnv") => Src::WaveEnv,
        Some("velocity") => Src::Velocity,
        Some("keyFollow") => Src::KeyFollow,
        _ => Src::Other,
    }
}

fn parse_dst(v: &Value) -> Dst {
    match v.as_str() {
        Some("off") => Dst::Off,
        Some("pitch") => Dst::Pitch,
        Some("cutoff") => Dst::Cutoff,
        Some("amp") => Dst::Amp,
        Some("pan") => Dst::Pan,
        Some("lfo1Rate") => Dst::Lfo1Rate,
        Some("lfo2Rate") => Dst::Lfo2Rate,
        Some("wavePosA") => Dst::WavePosA,
        Some("wavePosB") => Dst::WavePosB,
        _ => Dst::Other,
    }
}

#[derive(Clone, Copy)]
struct Slot {
    src: Src,
    dst: Dst,
    amount: f64,
    /// `slot.amount === 0`
    amount_zero: bool,
}

impl Slot {
    const OFF: Slot = Slot { src: Src::Off, dst: Dst::Off, amount: 0.0, amount_zero: true };
    fn set(&mut self, field: &str, v: &Value) {
        match field {
            "src" => self.src = parse_src(v),
            "dst" => self.dst = parse_dst(v),
            "amount" => {
                self.amount = v.num();
                self.amount_zero = strict(v) == 0.0;
            }
            _ => {}
        }
    }
    /// A slot object from a preset's `mod` array: absent fields are undefined.
    fn from_value(v: &Value) -> Self {
        Slot {
            src: parse_src(v.get("src")),
            dst: parse_dst(v.get("dst")),
            amount: field_num(v, "amount"),
            amount_zero: strict(v.get("amount")) == 0.0,
        }
    }
}

struct Params {
    osc_a: Osc,
    osc_b: Osc,
    osc_b_detune: f64,
    osc_b_octave: f64,
    ab_mix: f64,
    filter_type: f64, // strict
    filter_mode: f64, // strict
    filter_cutoff: f64,
    filter_resonance: f64,
    filter_env_amount: f64,
    filter_key_track: f64,
    amp: [f64; 4], // A D S R
    flt: [f64; 4],
    wave: [f64; 4],
    wave_env_amt: f64,
    modenv: [f64; 4],
    lfo1_rate: f64,
    lfo1_waveform: f64, // strict
    lfo1_sync: bool,
    lfo1_delay: f64,
    lfo1_fade_in: f64,
    lfo2_rate: f64,
    lfo2_waveform: f64,
    lfo2_sync: bool,
    lfo2_delay: f64,
    lfo2_fade_in: f64,
    mods: [Slot; 4],
    /// Length of `params.mod`: a preset may replace the array.
    mod_len: usize,
    pitch_bend: f64,
    pitch_bend_range: f64,
    portamento: bool,
    portamento_time: f64,
    master_volume: f64,
}

impl Params {
    fn new() -> Self {
        Params {
            osc_a: Osc { wave: 0.0, mode: 0.0, scan_pos: 0.0, level: 1.0 },
            osc_b: Osc { wave: 2.0, mode: 0.0, scan_pos: 0.0, level: 0.0 },
            osc_b_detune: 0.0,
            osc_b_octave: 0.0,
            ab_mix: 0.0,
            filter_type: 0.0,
            filter_mode: 0.0,
            filter_cutoff: 8000.0,
            filter_resonance: 0.0,
            filter_env_amount: 0.0,
            filter_key_track: 0.0,
            amp: [0.03045, 1.382, 0.7, 2.072],
            flt: [0.03045, 2.072, 0.3, 2.072],
            wave: [0.03045, 3.454, 0.0, 3.454],
            wave_env_amt: 0.0,
            modenv: [0.03045, 2.072, 0.0, 0.6908],
            lfo1_rate: 2.0,
            lfo1_waveform: 0.0,
            lfo1_sync: true,
            lfo1_delay: 0.0,
            lfo1_fade_in: 0.0,
            lfo2_rate: 0.5,
            lfo2_waveform: 0.0,
            lfo2_sync: true,
            lfo2_delay: 0.0,
            lfo2_fade_in: 0.0,
            mods: [Slot::OFF; 4],
            mod_len: 4,
            pitch_bend: 0.0,
            pitch_bend_range: 2.0,
            portamento: false,
            portamento_time: 0.1,
            master_volume: 0.7,
        }
    }

    /// `this.params[key] = v` for the scalar keys the processor reads.
    fn set(&mut self, key: &str, v: &Value) {
        let n = v.num();
        match key {
            "oscBDetune" => self.osc_b_detune = n,
            "oscBOctave" => self.osc_b_octave = n,
            "abMix" => self.ab_mix = n,
            "filterType" => self.filter_type = strict(v),
            "filterMode" => self.filter_mode = strict(v),
            "filterCutoff" => self.filter_cutoff = n,
            "filterResonance" => self.filter_resonance = n,
            "filterEnvAmount" => self.filter_env_amount = n,
            "filterKeyTrack" => self.filter_key_track = n,
            "ampA" => self.amp[0] = n,
            "ampD" => self.amp[1] = n,
            "ampS" => self.amp[2] = n,
            "ampR" => self.amp[3] = n,
            "fltA" => self.flt[0] = n,
            "fltD" => self.flt[1] = n,
            "fltS" => self.flt[2] = n,
            "fltR" => self.flt[3] = n,
            "waveA" => self.wave[0] = n,
            "waveD" => self.wave[1] = n,
            "waveS" => self.wave[2] = n,
            "waveR" => self.wave[3] = n,
            "waveEnvAmt" => self.wave_env_amt = n,
            "modA" => self.modenv[0] = n,
            "modD" => self.modenv[1] = n,
            "modS" => self.modenv[2] = n,
            "modR" => self.modenv[3] = n,
            "lfo1Rate" => self.lfo1_rate = n,
            "lfo1Waveform" => self.lfo1_waveform = strict(v),
            "lfo1Sync" => self.lfo1_sync = v.truthy(),
            "lfo1Delay" => self.lfo1_delay = n,
            "lfo1FadeIn" => self.lfo1_fade_in = n,
            "lfo2Rate" => self.lfo2_rate = n,
            "lfo2Waveform" => self.lfo2_waveform = strict(v),
            "lfo2Sync" => self.lfo2_sync = v.truthy(),
            "lfo2Delay" => self.lfo2_delay = n,
            "lfo2FadeIn" => self.lfo2_fade_in = n,
            "pitchBend" => self.pitch_bend = n,
            "pitchBendRange" => self.pitch_bend_range = n,
            "portamento" => self.portamento = v.truthy(),
            "portamentoTime" => self.portamento_time = n,
            "masterVolume" => self.master_volume = n,
            _ => {}
        }
    }

    /// `params.mod = arr` (Object.assign from a preset). Slots past a short
    /// array's end are `undefined` in the JS, which throws in process(); here
    /// they are off.
    fn set_mods(&mut self, v: &Value) {
        if !v.is_arr() {
            return;
        }
        let a = v.arr();
        self.mod_len = a.len();
        for m in 0..4 {
            self.mods[m] = a.get(m).map(Slot::from_value).unwrap_or(Slot::OFF);
        }
    }
}

/// `/^(amp|flt|wave|mod)[ADR]$/`
fn is_env_time_param(p: &str) -> bool {
    matches!(
        p,
        "ampA" | "ampD" | "ampR" | "fltA" | "fltD" | "fltR" | "waveA" | "waveD" | "waveR" | "modA" | "modD" | "modR"
    )
}

/// Per-sample modulation sources of one voice (read after its LFOs and
/// envelopes advanced; nothing changes them again until the next sample).
#[derive(Clone, Copy)]
struct ModVals {
    lfo1: f64,
    lfo2: f64,
    mod_env: f64,
    wave_env: f64,
    velocity: f64,
    note: f64,
}

#[inline(always)]
fn mod_value(src: Src, mv: &ModVals) -> f64 {
    match src {
        Src::Lfo1 => mv.lfo1,
        Src::Lfo2 => mv.lfo2,
        Src::ModEnv => mv.mod_env,
        Src::WaveEnv => mv.wave_env,
        Src::Velocity => mv.velocity,
        Src::KeyFollow => (mv.note - 60.0) / 60.0,
        Src::Off | Src::Other => 0.0,
    }
}

/// `this.bank[oscParams.wave | 0] || this.bank[0]`
#[inline(always)]
fn single_wave_index(wave: f64) -> usize {
    let i = to_int32(wave);
    if (0..NUM_WAVES as i32).contains(&i) {
        i as usize
    } else {
        0
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn osc_sample(
    bank: &[f32],
    p: &Params,
    mv: &ModVals,
    dst_key: Dst,
    osc: &Osc,
    seq: &mut WaveSequencer,
    play: &mut SeqPlay,
    phase: f64,
    oct: f64,
    scan_base: f64,
    sr: f64,
) -> f64 {
    let mode = osc.mode;
    if mode == 0.0 {
        // Single wave
        read_wave(bank, single_wave_index(osc.wave), phase, oct)
    } else if mode == 1.0 {
        // Scan mode — wave position from scanPos + waveEnv + mods
        let mut pos = scan_base;
        pos += p.wave_env_amt * mv.wave_env;
        for slot in p.mods.iter() {
            if slot.src == Src::Off || slot.amount_zero {
                continue;
            }
            if slot.dst == dst_key {
                pos += mod_value(slot.src, mv) * slot.amount;
            }
        }
        pos = js_max(0.0, js_min(1.0, pos));
        read_wave_scan(bank, pos, phase, oct)
    } else {
        // Sequence mode. With no sequence loaded (the Studio sends presets
        // without their seqA/seqB) play the oscillator's own wave rather
        // than falling back to wave 0, a sine.
        if !seq.active {
            return read_wave(bank, single_wave_index(osc.wave), phase, oct);
        }
        seq.tick(sr);
        let nw = NUM_WAVES as f64;
        let (a, b, mix) = (seq.wave_a % nw, seq.wave_b % nw, seq.mix);
        if play.fresh {
            play.a = a;
            play.b = b;
            play.mix = mix;
            play.fresh = false;
        } else if a != play.a || b != play.b {
            // A new wave pair. If it continues the old sound (a crossfade just
            // completed: old B at full = new A at zero) take it now; otherwise
            // it is a hard cut, which waits for the cycle boundary — PPG-style —
            // instead of cutting the waveform mid-cycle (a click every step).
            let seamless = play.wrapped
                || (play.b == a && play.mix > 0.98 && mix < 0.02) // forward
                || (play.a == b && play.mix < 0.02 && mix > 0.98); // ping-pong, backward
            if seamless {
                play.a = a;
                play.b = b;
                play.mix = mix;
            }
        } else {
            play.mix = mix;
        }
        play.wrapped = false;
        let s_a = read_wave(bank, seq_wave_index(play.a), phase, oct);
        if play.mix < 0.001 {
            return s_a;
        }
        let s_b = read_wave(bank, seq_wave_index(play.b), phase, oct);
        s_a + (s_b - s_a) * play.mix
    }
}

/// An oscillator whose level is (smoothed to) zero is not computed at all —
/// unless it is sequencing, whose clock must keep running.
// Written out (not `!(-1e-6..=1e-6).contains`) so NaN stays "zero", as in the JS.
#[allow(clippy::manual_range_contains)]
#[inline(always)]
fn lev_nz(x: f64) -> bool {
    x > 1e-6 || x < -1e-6
}

/// Master soft limiter: transparent below -1 dBFS, soft knee above. (Was
/// fastTanh on the whole mix: compression and odd harmonics at half scale.)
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

// ─── Main Processor ─────────────────────────────────────────────────────────

pub struct WsSynth {
    sr: f64,
    log2_440_over_base: f64,
    bank: Vec<f32>,
    voices: Vec<Voice>,
    params: Params,
    // Wave sequence data (shared across voices, copied in at note-on)
    seq_data_a: SeqData,
    seq_data_b: SeqData,
    fx: FxChain,
    smooth_coeff: f64,
    sm: Option<[f64; NUM_SMOOTH]>,
    /// The JS keeps these in `Float32Array(128)`s (a block over 128 frames
    /// would read `undefined` past the end; the worklet quantum never is).
    /// Sized for the shell's largest block instead.
    sm_buf: [Vec<f32>; NUM_SMOOTH],
}

impl WsSynth {
    fn apply_env_params(v: &mut Voice, p: &Params) {
        v.amp_env.set_params(p.amp[0], p.amp[1], p.amp[2], p.amp[3]);
        v.filter_env.set_params(p.flt[0], p.flt[1], p.flt[2], p.flt[3]);
        v.wave_env.set_params(p.wave[0], p.wave[1], p.wave[2], p.wave[3]);
        v.mod_env.set_params(p.modenv[0], p.modenv[1], p.modenv[2], p.modenv[3]);
    }

    /// Envelope TIMES reach notes already sounding; sustain stays latched.
    fn apply_env_times(v: &mut Voice, p: &Params) {
        fn set(env: &mut Envelope, t: &[f64; 4]) {
            env.attack = t[0];
            env.decay = t[1];
            env.release = t[3];
            env.recalc();
        }
        set(&mut v.amp_env, &p.amp);
        set(&mut v.filter_env, &p.flt);
        set(&mut v.wave_env, &p.wave);
        set(&mut v.mod_env, &p.modenv);
    }

    fn apply_seq_data(seq: &mut WaveSequencer, data: &SeqData) {
        seq.set_steps(&data.steps);
        seq.loop_mode = data.loop_mode;
        seq.speed = data.speed;
        seq.active = !data.steps.is_empty();
    }

    /// Per-sample de-zippered knob values for this block (shared by all voices).
    fn smooth_block(&mut self, n: usize) {
        let p = &self.params;
        let tgt = [
            js_max(1.0, p.filter_cutoff).log2(),
            p.osc_a.scan_pos,
            p.osc_b.scan_pos,
            p.osc_a.level * (1.0 - p.ab_mix),
            p.osc_b.level * p.ab_mix,
            p.master_volume,
        ];
        let sm = self.sm.get_or_insert(tgt);
        let c = self.smooth_coeff;
        for (k, out) in self.sm_buf.iter_mut().enumerate() {
            let t = tgt[k];
            let mut y = sm[k];
            if (t - y).abs() < 1e-6 {
                y = t;
                out[..n].fill(y as f32);
            } else {
                for o in out[..n].iter_mut() {
                    y += (t - y) * c;
                    *o = y as f32;
                }
            }
            sm[k] = y;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn process_voice(
        voice: &mut Voice,
        p: &Params,
        bank: &[f32],
        sm: &[Vec<f32>; NUM_SMOOTH],
        out_l: &mut [f32],
        out_r: &mut [f32],
        sr: f64,
        log2_440_over_base: f64,
    ) {
        if !voice.is_active() {
            return;
        }
        let block = out_l.len();
        let bend_semi = p.pitch_bend * p.pitch_bend_range;
        let osc_b_semi = p.osc_b_octave + p.osc_b_detune / 100.0;
        let porta_coeff = if p.portamento && p.portamento_time > 0.001 {
            1.0 - (-1.0 / (p.portamento_time * sr)).exp()
        } else {
            1.0
        };
        let declick_coeff = (-1.0 / (DECLICK_TAU * sr)).exp();
        let (log_cut, scan_a, scan_b) = (&sm[SM_LOGCUT], &sm[SM_SCAN_A], &sm[SM_SCAN_B]);
        let (lev_a, lev_b) = (&sm[SM_LEV_A], &sm[SM_LEV_B]);

        for s in 0..block {
            // Portamento
            if voice.current_pitch != voice.target_note {
                if porta_coeff >= 1.0 {
                    voice.current_pitch = voice.target_note;
                } else {
                    voice.current_pitch += (voice.target_note - voice.current_pitch) * porta_coeff;
                    if (voice.current_pitch - voice.target_note).abs() < 0.001 {
                        voice.current_pitch = voice.target_note;
                    }
                }
            }

            // LFOs
            voice.lfo1.process();
            voice.lfo2.process();

            // Envelopes
            let amp_level = voice.amp_env.process();
            let filter_level = voice.filter_env.process();
            voice.wave_env.process();
            voice.mod_env.process();

            let mv = ModVals {
                lfo1: voice.lfo1.value,
                lfo2: voice.lfo2.value,
                mod_env: voice.mod_env.level,
                wave_env: voice.wave_env.level,
                velocity: voice.velocity,
                note: voice.note,
            };

            // Mod matrix accumulation
            let (mut pitch_mod, mut cutoff_mod, mut amp_mod, mut pan_mod) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
            let (mut lfo1_rate_mod, mut lfo2_rate_mod) = (0.0f64, 0.0f64);
            for slot in p.mods.iter() {
                if slot.src == Src::Off || slot.dst == Dst::Off || slot.amount_zero {
                    continue;
                }
                let val = mod_value(slot.src, &mv) * slot.amount;
                match slot.dst {
                    Dst::Pitch => pitch_mod += val * 2.0,
                    Dst::Cutoff => cutoff_mod += val,
                    Dst::Amp => amp_mod += val,
                    Dst::Pan => pan_mod += val,
                    Dst::Lfo1Rate => lfo1_rate_mod += val,
                    Dst::Lfo2Rate => lfo2_rate_mod += val,
                    _ => {} // wavePosA/wavePosB handled in osc_sample
                }
            }
            // Rate follows the knob live, and drops back when a slot is cleared.
            voice.lfo1.rate = if truthy_num(lfo1_rate_mod) {
                p.lfo1_rate * 2f64.powf(lfo1_rate_mod * 2.0)
            } else {
                p.lfo1_rate
            };
            voice.lfo2.rate = if truthy_num(lfo2_rate_mod) {
                p.lfo2_rate * 2f64.powf(lfo2_rate_mod * 2.0)
            } else {
                p.lfo2_rate
            };

            // Pitch, in semitones from A4, then octaves above C0 for table choice.
            let semi_a = voice.current_pitch - 69.0 + voice.detune_offset / 100.0 + bend_semi + pitch_mod;
            let semi_b = semi_a + osc_b_semi;
            let f_a = 440.0 * 2f64.powf(semi_a / 12.0);
            let f_b = 440.0 * 2f64.powf(semi_b / 12.0);
            let oct_a = semi_a / 12.0 + log2_440_over_base;
            let oct_b = semi_b / 12.0 + log2_440_over_base;

            let (la, lb) = (lev_a[s] as f64, lev_b[s] as f64);

            // Oscillator A
            let osc_a = if p.osc_a.mode == 2.0 || lev_nz(la) {
                osc_sample(
                    bank,
                    p,
                    &mv,
                    Dst::WavePosA,
                    &p.osc_a,
                    &mut voice.seq_a,
                    &mut voice.play_a,
                    voice.phase_a,
                    oct_a,
                    scan_a[s] as f64,
                    sr,
                )
            } else {
                0.0
            };
            voice.phase_a += f_a / sr;
            if voice.phase_a >= 1.0 {
                voice.phase_a -= voice.phase_a.floor();
                voice.play_a.wrapped = true;
            }

            // Oscillator B
            let osc_b = if p.osc_b.mode == 2.0 || lev_nz(lb) {
                osc_sample(
                    bank,
                    p,
                    &mv,
                    Dst::WavePosB,
                    &p.osc_b,
                    &mut voice.seq_b,
                    &mut voice.play_b,
                    voice.phase_b,
                    oct_b,
                    scan_b[s] as f64,
                    sr,
                )
            } else {
                0.0
            };
            voice.phase_b += f_b / sr;
            if voice.phase_b >= 1.0 {
                voice.phase_b -= voice.phase_b.floor();
                voice.play_b.wrapped = true;
            }

            // Mix A/B
            let mut sample = osc_a * la + osc_b * lb;

            // Filter
            let key_track_mod = p.filter_key_track * (voice.current_pitch - 60.0) / 12.0;
            let env_mod = p.filter_env_amount * filter_level;
            let mut eff_cutoff = 2f64.powf(log_cut[s] as f64 + key_track_mod + env_mod * 4.0 + cutoff_mod * 4.0);
            eff_cutoff = js_max(20.0, js_min(sr * 0.45, eff_cutoff));

            if p.filter_type == 0.0 {
                voice.moog.set_params(eff_cutoff, p.filter_resonance, sr);
                sample = voice.moog.process(sample);
            } else {
                voice.svf.mode = p.filter_mode;
                voice.svf.set_params(eff_cutoff, p.filter_resonance, sr);
                sample = voice.svf.process(sample);
            }

            // Amplitude
            let amp = amp_level * voice.velocity * (1.0 + amp_mod);
            let mut out = sample * amp;
            if voice.declick_pending {
                // Jump = where the old sound was heading (linear extrapolation
                // of its last two samples) minus where the new one starts.
                voice.declick += (2.0 * voice.last_out - voice.prev_out) - out;
                voice.declick_pending = false;
            }
            if voice.declick != 0.0 {
                out += voice.declick;
                voice.declick *= declick_coeff;
                if voice.declick.abs() < 1e-7 {
                    voice.declick = 0.0;
                }
            }
            voice.prev_out = voice.last_out;
            voice.last_out = out;

            let pan = js_clamp1(pan_mod);
            let pan_l = ((pan + 1.0) * PI / 4.0).cos();
            let pan_r = ((pan + 1.0) * PI / 4.0).sin();

            // `outL[s] += …` on a Float32Array: rounded to f32 per voice.
            out_l[s] = (out_l[s] as f64 + out * pan_l) as f32;
            out_r[s] = (out_r[s] as f64 + out * pan_r) as f32;
        }
        if !voice.is_active() {
            voice.last_out = 0.0;
            voice.prev_out = 0.0;
            voice.declick = 0.0;
        }
    }
}

impl Engine for WsSynth {
    fn new(sr: f64) -> Self {
        WsSynth {
            sr,
            log2_440_over_base: (440.0 / BASE_FREQ).log2(),
            bank: generate_wave_bank(sr),
            voices: (0..NUM_VOICES).map(|_| Voice::new(sr)).collect(),
            params: Params::new(),
            seq_data_a: SeqData::empty(),
            seq_data_b: SeqData::empty(),
            fx: FxChain::new(sr),
            smooth_coeff: 1.0 - (-1.0 / (SMOOTH_TAU * sr)).exp(),
            sm: None,
            sm_buf: std::array::from_fn(|_| vec![0.0f32; host::MAX_FRAMES]),
        }
    }

    fn message(&mut self, msg: &Value, _out: &mut Outbox) {
        match msg.get("type").str_or("") {
            "noteOn" => {
                let Some(vi) = voice_index(msg.get("voice")) else { return };
                let legato = msg.get("legato").truthy();
                let p = &self.params;
                let v = &mut self.voices[vi];
                if !legato {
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
                v.note_on(field_num(msg, "note"), field_num(msg, "velocity"), legato);
                if !legato {
                    Self::apply_env_params(v, p);
                    // Apply sequence data to voice sequencers
                    Self::apply_seq_data(&mut v.seq_a, &self.seq_data_a);
                    Self::apply_seq_data(&mut v.seq_b, &self.seq_data_b);
                }
            }
            "noteOff" => {
                if let Some(vi) = voice_index(msg.get("voice")) {
                    self.voices[vi].note_off();
                }
            }
            "param" => {
                let param = msg.get("param").str_or("");
                let undefined = Value::Num(f64::NAN);
                let value = if msg.has("value") { msg.get("value") } else { &undefined };
                if param.starts_with("mod.") {
                    let mut parts = param.split('.').skip(1);
                    let idx = parts.next().and_then(parse_int);
                    let field = parts.next().unwrap_or("undefined");
                    if let Some(i) = idx {
                        if i >= 0 && (i as usize) < self.params.mod_len.min(4) {
                            self.params.mods[i as usize].set(field, value);
                        }
                    }
                } else if let Some(rest) = param.strip_prefix("oscA.") {
                    self.params.osc_a.set(rest.split('.').next().unwrap_or(""), value);
                } else if let Some(rest) = param.strip_prefix("oscB.") {
                    self.params.osc_b.set(rest.split('.').next().unwrap_or(""), value);
                } else if param.starts_with("fx.") {
                    self.fx.set_param(param, value);
                } else {
                    self.params.set(param, value);
                    // Envelope TIMES reach notes already sounding (they were only
                    // latched at note-on, so e.g. a longer release did nothing to
                    // a held chord). Sustain stays latched: dsp-lib's Envelope
                    // jumps straight to a new sustain level, which would zipper.
                    if is_env_time_param(param) {
                        for v in self.voices.iter_mut() {
                            Self::apply_env_times(v, &self.params);
                        }
                    }
                }
            }
            "waveSeqA" => self.seq_data_a = SeqData::from_value(msg),
            "waveSeqB" => self.seq_data_b = SeqData::from_value(msg),
            "preset" => {
                let params = msg.get("params");
                if params.truthy() {
                    // Object.assign(this.params, msg.params)
                    for (k, v) in params.fields() {
                        match k.as_str() {
                            "oscA" | "oscB" => {}
                            "mod" => self.params.set_mods(v),
                            _ => self.params.set(k, v),
                        }
                    }
                    // Merge, not replace: a preset that omits a field keeps the
                    // old value (replacing left e.g. level undefined -> NaN).
                    let oa = params.get("oscA");
                    if oa.truthy() {
                        for (k, v) in oa.fields() {
                            self.params.osc_a.set(k, v);
                        }
                    }
                    let ob = params.get("oscB");
                    if ob.truthy() {
                        for (k, v) in ob.fields() {
                            self.params.osc_b.set(k, v);
                        }
                    }
                }
                let fx = msg.get("fx");
                if fx.truthy() {
                    // Object.assign onto each unit: no reset to defaults here.
                    let (c, d, r) = (fx.get("chorus"), fx.get("delay"), fx.get("reverb"));
                    if c.truthy() {
                        self.fx.chorus.assign(c);
                    }
                    if d.truthy() {
                        self.fx.delay.assign(d);
                    }
                    if r.truthy() {
                        self.fx.reverb.assign(r);
                    }
                }
                let sa = msg.get("seqA");
                if sa.truthy() {
                    self.seq_data_a = SeqData::from_value(sa);
                }
                let sb = msg.get("seqB");
                if sb.truthy() {
                    self.seq_data_b = SeqData::from_value(sb);
                }
            }
            _ => {}
        }
    }

    fn process(&mut self, out_l: &mut [f32], out_r: &mut [f32], _ctx: &Ctx, _out: &mut Outbox) {
        let block = out_l.len().min(out_r.len()).min(host::MAX_FRAMES);
        let (out_l, out_r) = (&mut out_l[..block], &mut out_r[..block]);
        out_l.fill(0.0);
        out_r.fill(0.0);

        self.smooth_block(block);
        for v in self.voices.iter_mut() {
            Self::process_voice(v, &self.params, &self.bank, &self.sm_buf, out_l, out_r, self.sr, self.log2_440_over_base);
        }

        let vol = &self.sm_buf[SM_VOL];
        for s in 0..block {
            let l = out_l[s] as f64 * vol[s] as f64;
            let r = out_r[s] as f64 * vol[s] as f64;
            let (l, r) = self.fx.process(l, r);
            out_l[s] = soft_limit(l) as f32;
            out_r[s] = soft_limit(r) as f32;
        }
    }
}

export_engine!(WsSynth);
