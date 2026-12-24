//! Port of `js/dsp-lib.js`: the envelope, filters and effects the melodic
//! synths share. Every block computes in f64 like the JavaScript it mirrors,
//! and the delay lines store f32 because the JS stores them in
//! `Float32Array`s: with both, a port renders the same samples as its
//! reference (the parity tests in `tests/` hold them to it).
//!
//! Field names follow the JS so that `param` messages (`fx.delay.timeL`)
//! land with [`Chorus::set`] & co. exactly as `this.delay[p] = value` did.

use host::Value;

pub const TWO_PI: f64 = 2.0 * std::f64::consts::PI;
pub const PI: f64 = std::f64::consts::PI;

pub const ENV_OFF: u8 = 0;
pub const ENV_ATTACK: u8 = 1;
pub const ENV_DECAY: u8 = 2;
pub const ENV_SUSTAIN: u8 = 3;
pub const ENV_RELEASE: u8 = 4;

/// Rational tanh, exact at ±3 and clamped beyond (the FM-1 engines' `kk_tanh`).
#[inline(always)]
pub fn fast_tanh(x: f64) -> f64 {
    if x < -3.0 {
        return -1.0;
    }
    if x > 3.0 {
        return 1.0;
    }
    let x2 = x * x;
    x * (27.0 + x2) / (27.0 + 9.0 * x2)
}

/// JS `Math.round`: half rounds toward +infinity.
#[inline]
pub fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

/// `((i % n) + n) % n` for a possibly negative index.
#[inline]
pub fn wrap_index(i: f64, n: usize) -> usize {
    let n = n as f64;
    (((i % n) + n) % n) as usize
}

/// Below this, feedback state snaps to zero. WASM has no flush-to-zero mode,
/// and a reverb or delay tail decays geometrically forever: after a minute
/// of silence it is still ~1e-15 and keeps falling into the subnormal range,
/// where x86 cores take a slow path on every operation. The FM-1 engines
/// never hit this (integer decays reach 0, and their release "snaps to 0
/// below a threshold so it never runs forever"); this is the float version.
/// 1e-30 is 600 dB under full scale, so the output cannot change audibly
/// (or by more than the parity tolerance).
pub const FLUSH: f64 = 1e-30;

#[inline(always)]
pub fn flush(x: f64) -> f64 {
    if x.abs() < FLUSH {
        0.0
    } else {
        x
    }
}

/// `Math.min(a, b)`: NaN in either argument gives NaN (Rust's `f64::min` drops it).
#[inline(always)]
pub fn js_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.min(b)
    }
}

/// `Math.max(a, b)`, NaN passing through.
#[inline(always)]
pub fn js_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.max(b)
    }
}

/// `Math.max(-1, Math.min(1, x))`, NaN passing through as in JS.
#[inline(always)]
pub fn js_clamp1(x: f64) -> f64 {
    if x.is_nan() {
        x
    } else {
        x.clamp(-1.0, 1.0)
    }
}

/// Store a JS number into a `Float32Array` slot.
#[inline(always)]
pub fn f32r(x: f64) -> f32 {
    x as f32
}

// ---------------------------------------------------------------------------
// Envelope
// ---------------------------------------------------------------------------

pub fn env_attack_tcs() -> f64 {
    21f64.ln()
}
pub fn env_fall_tcs() -> f64 {
    1000f64.ln()
}

#[derive(Clone, Debug)]
pub struct Envelope {
    pub sr: f64,
    pub stage: u8,
    pub level: f64,
    pub attack: f64,
    pub decay: f64,
    pub sustain: f64,
    pub release: f64,
    pub attack_coeff: f64,
    pub decay_coeff: f64,
    pub release_coeff: f64,
}

impl Envelope {
    pub fn new(sr: f64) -> Self {
        let mut e = Envelope {
            sr,
            stage: ENV_OFF,
            level: 0.0,
            attack: 0.03045,
            decay: 1.382,
            sustain: 0.7,
            release: 2.072,
            attack_coeff: 0.0,
            decay_coeff: 0.0,
            release_coeff: 0.0,
        };
        e.recalc();
        e
    }

    pub fn recalc(&mut self) {
        let a = env_attack_tcs();
        let f = env_fall_tcs();
        self.attack_coeff = if self.attack < 0.001 { 1.0 } else { 1.0 - (-a / (self.attack * self.sr)).exp() };
        self.decay_coeff = if self.decay < 0.001 { 1.0 } else { 1.0 - (-f / (self.decay * self.sr)).exp() };
        self.release_coeff = if self.release < 0.001 { 1.0 } else { 1.0 - (-f / (self.release * self.sr)).exp() };
    }

    pub fn set_params(&mut self, a: f64, d: f64, s: f64, r: f64) {
        self.attack = a;
        self.decay = d;
        self.sustain = s;
        self.release = r;
        self.recalc();
    }

    pub fn gate(&mut self, on: bool) {
        if on {
            self.stage = ENV_ATTACK;
        } else if self.stage != ENV_OFF {
            self.stage = ENV_RELEASE;
        }
    }

    #[inline]
    pub fn process(&mut self) -> f64 {
        match self.stage {
            ENV_ATTACK => {
                self.level += (1.05 - self.level) * self.attack_coeff;
                if self.level >= 1.0 {
                    self.level = 1.0;
                    self.stage = ENV_DECAY;
                }
            }
            ENV_DECAY => {
                self.level += (self.sustain - self.level) * self.decay_coeff;
                if (self.level - self.sustain).abs() < 0.0001 {
                    self.level = self.sustain;
                    self.stage = ENV_SUSTAIN;
                }
            }
            ENV_SUSTAIN => self.level = self.sustain,
            ENV_RELEASE => {
                self.level += (0.0 - self.level) * self.release_coeff;
                if self.level < 0.0001 {
                    self.level = 0.0;
                    self.stage = ENV_OFF;
                }
            }
            _ => {}
        }
        self.level
    }

    #[inline]
    pub fn is_active(&self) -> bool {
        self.stage != ENV_OFF
    }
}

// ---------------------------------------------------------------------------
// Halfband 2x resampler and the filters built on it
// ---------------------------------------------------------------------------

pub const HB_N: usize = 47;

/// The halfband's nonzero taps: (index, normalised gain).
#[derive(Clone)]
pub struct HbTaps {
    pub idx: Vec<usize>,
    pub h: Vec<f64>,
}

fn i0_hb(x: f64) -> f64 {
    let (mut s, mut t) = (1.0f64, 1.0f64);
    for k in 1..30 {
        t *= (x / (2.0 * k as f64)).powi(2);
        s += t;
    }
    s
}

pub fn hb_taps() -> HbTaps {
    let n = HB_N;
    let c = (n as f64 - 1.0) / 2.0;
    let beta = 8.0;
    let mut taps: Vec<(usize, f64)> = Vec::new();
    for k in 0..n {
        let nn = k as f64 - c;
        let sinc = if nn == 0.0 { 0.5 } else { (PI * nn / 2.0).sin() / (PI * nn) };
        let w = i0_hb(beta * (1.0 - (nn / c).powi(2)).sqrt()) / i0_hb(beta);
        let h = sinc * w;
        if h.abs() > 1e-12 {
            taps.push((k, h));
        }
    }
    let mut sum = 0.0;
    for (_, h) in &taps {
        sum += h;
    }
    HbTaps { idx: taps.iter().map(|t| t.0).collect(), h: taps.iter().map(|t| t.1 / sum).collect() }
}

#[inline(always)]
fn hb_dot(taps: &HbTaps, buf: &[f64], pos: usize) -> f64 {
    let top = pos + HB_N;
    let mut acc = 0.0;
    for j in 0..taps.idx.len() {
        acc += taps.h[j] * buf[top - taps.idx[j]];
    }
    acc
}

pub struct Halfband2x {
    taps: HbTaps,
    up: Vec<f64>,
    dn: Vec<f64>,
    ui: usize,
    di: usize,
    pub out: [f64; 2],
}

impl Halfband2x {
    pub fn new() -> Self {
        Halfband2x { taps: hb_taps(), up: vec![0.0; HB_N * 2], dn: vec![0.0; HB_N * 2], ui: 0, di: 0, out: [0.0; 2] }
    }
    pub fn reset(&mut self) {
        self.up.fill(0.0);
        self.dn.fill(0.0);
    }
    pub fn upsample(&mut self, x: f64) -> [f64; 2] {
        let n = HB_N;
        let mut i = if self.ui + 1 == n { 0 } else { self.ui + 1 };
        self.up[i] = x;
        self.up[i + n] = x;
        self.out[0] = 2.0 * hb_dot(&self.taps, &self.up, i);
        i = if i + 1 == n { 0 } else { i + 1 };
        self.up[i] = 0.0;
        self.up[i + n] = 0.0;
        self.out[1] = 2.0 * hb_dot(&self.taps, &self.up, i);
        self.ui = i;
        self.out
    }
    pub fn downsample(&mut self, a: f64, b: f64) -> f64 {
        let n = HB_N;
        let mut i = if self.di + 1 == n { 0 } else { self.di + 1 };
        self.dn[i] = a;
        self.dn[i + n] = a;
        i = if i + 1 == n { 0 } else { i + 1 };
        self.dn[i] = b;
        self.dn[i + n] = b;
        self.di = i;
        hb_dot(&self.taps, &self.dn, i)
    }
}

impl Default for Halfband2x {
    fn default() -> Self {
        Self::new()
    }
}

/// 2x-oversampled saturating ladder (see the JS for its history).
pub struct MoogFilter {
    pub s: [f64; 4],
    pub cutoff: f64,
    pub resonance: f64,
    g: f64,
    k: f64,
    taps: HbTaps,
    up: Vec<f64>,
    dn: Vec<f64>,
    ui: usize,
    di: usize,
}

impl MoogFilter {
    pub fn new() -> Self {
        MoogFilter {
            s: [0.0; 4],
            cutoff: 8000.0,
            resonance: 0.0,
            g: 0.0,
            k: 0.0,
            taps: hb_taps(),
            up: vec![0.0; HB_N * 2],
            dn: vec![0.0; HB_N * 2],
            ui: 0,
            di: 0,
        }
    }
    pub fn reset(&mut self) {
        self.s = [0.0; 4];
        self.up.fill(0.0);
        self.dn.fill(0.0);
    }
    pub fn set_params(&mut self, cutoff: f64, resonance: f64, sr: f64) {
        let fc = js_min(cutoff, sr * 0.45);
        self.g = 1.0 - (-TWO_PI * fc / (sr * 2.0)).exp();
        self.k = resonance * 4.0;
    }
    #[inline(always)]
    fn tick(&mut self, inp: f64) -> f64 {
        let g = self.g;
        let k = self.k;
        let s = &mut self.s;
        let fb = fast_tanh(s[3] * k);
        let x = inp - fb;
        s[0] += g * (fast_tanh(x) - fast_tanh(s[0]));
        s[1] += g * (fast_tanh(s[0]) - fast_tanh(s[1]));
        s[2] += g * (fast_tanh(s[1]) - fast_tanh(s[2]));
        s[3] += g * (fast_tanh(s[2]) - fast_tanh(s[3]));
        s[0] = flush(s[0]);
        s[1] = flush(s[1]);
        s[2] = flush(s[2]);
        s[3] = flush(s[3]);
        s[3]
    }
    #[inline]
    pub fn process(&mut self, input: f64) -> f64 {
        let n = HB_N;
        let mut out = 0.0;
        for os in 0..2 {
            self.ui = if self.ui + 1 == n { 0 } else { self.ui + 1 };
            let v = if os == 0 { input } else { 0.0 };
            self.up[self.ui] = v;
            self.up[self.ui + n] = v;
            let y = self.tick(2.0 * hb_dot(&self.taps, &self.up, self.ui));
            self.di = if self.di + 1 == n { 0 } else { self.di + 1 };
            self.dn[self.di] = y;
            self.dn[self.di + n] = y;
            if os == 1 {
                out = hb_dot(&self.taps, &self.dn, self.di);
            }
        }
        out
    }
}

impl Default for MoogFilter {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, Default)]
pub struct SVFilter {
    pub low: f64,
    pub band: f64,
    pub high: f64,
    pub notch: f64,
    pub cutoff: f64,
    pub resonance: f64,
    pub mode: i32,
    f: f64,
    q: f64,
}

impl SVFilter {
    pub fn new() -> Self {
        SVFilter { cutoff: 8000.0, ..Default::default() }
    }
    pub fn reset(&mut self) {
        self.low = 0.0;
        self.band = 0.0;
        self.high = 0.0;
        self.notch = 0.0;
    }
    pub fn set_params(&mut self, cutoff: f64, resonance: f64, sr: f64) {
        let fc = js_min(cutoff, sr * 0.45);
        self.f = 2.0 * (PI * fc / (sr * 2.0)).sin();
        self.q = 1.0 - resonance * 0.95;
    }
    #[inline]
    pub fn process(&mut self, input: f64) -> f64 {
        for _ in 0..2 {
            self.low += self.f * self.band;
            self.high = input - self.low - self.q * self.band;
            self.band += self.f * self.high;
            self.notch = self.high + self.low;
        }
        self.low = flush(self.low);
        self.band = flush(self.band);
        match self.mode {
            1 => self.high,
            2 => self.band,
            3 => self.notch,
            _ => self.low,
        }
    }
}

// ---------------------------------------------------------------------------
// Effects
// ---------------------------------------------------------------------------

pub struct Chorus {
    pub sr: f64,
    pub mix: f64,
    pub rate: f64,
    pub depth: f64,
    pub enabled: bool,
    buf_l: Vec<f32>,
    buf_r: Vec<f32>,
    buf_size: usize,
    write_idx: usize,
    phase: f64,
}

impl Chorus {
    pub fn new(sr: f64) -> Self {
        let max_delay = (sr * 0.03).ceil() as usize;
        Chorus {
            sr,
            mix: 0.3,
            rate: 0.5,
            depth: 0.005,
            enabled: false,
            buf_l: vec![0.0; max_delay],
            buf_r: vec![0.0; max_delay],
            buf_size: max_delay,
            write_idx: 0,
            phase: 0.0,
        }
    }
    /// `this.chorus[p] = value`
    pub fn set(&mut self, p: &str, v: &Value) {
        match p {
            "mix" => self.mix = v.num(),
            "rate" => self.rate = v.num(),
            "depth" => self.depth = v.num(),
            "enabled" => self.enabled = v.truthy(),
            _ => {}
        }
    }
    pub fn assign_defaults(&mut self) {
        self.enabled = false;
        self.mix = 0.3;
        self.rate = 0.5;
        self.depth = 0.005;
    }
    /// `Object.assign(this.chorus, obj)`
    pub fn assign(&mut self, obj: &Value) {
        for (k, v) in obj.fields() {
            self.set(k, v);
        }
    }
    #[inline]
    fn read_interp(buf: &[f32], size: usize, write_idx: usize, delay: f64) -> f64 {
        let pos = write_idx as f64 - delay;
        let idx = pos.floor();
        let frac = pos - idx;
        let i0 = wrap_index(idx, size);
        let i1 = wrap_index(idx + 1.0, size);
        let a = buf[i0] as f64;
        a + frac * (buf[i1] as f64 - a)
    }
    #[inline]
    pub fn process(&mut self, in_l: f64, in_r: f64) -> (f64, f64) {
        if !self.enabled {
            return (in_l, in_r);
        }
        self.buf_l[self.write_idx] = f32r(in_l);
        self.buf_r[self.write_idx] = f32r(in_r);
        let dt = self.rate / self.sr;
        self.phase += dt;
        if self.phase >= 1.0 {
            self.phase -= 1.0;
        }
        let mod1 = (TWO_PI * self.phase).sin() * self.depth * self.sr;
        let mod2 = (TWO_PI * self.phase + PI).sin() * self.depth * self.sr;
        let delay1 = 0.007 * self.sr + mod1;
        let delay2 = 0.007 * self.sr + mod2;
        let out_l = in_l + self.mix * Self::read_interp(&self.buf_l, self.buf_size, self.write_idx, delay1);
        let out_r = in_r + self.mix * Self::read_interp(&self.buf_r, self.buf_size, self.write_idx, delay2);
        self.write_idx = (self.write_idx + 1) % self.buf_size;
        (out_l, out_r)
    }
}

pub struct StereoDelay {
    pub sr: f64,
    pub mix: f64,
    pub feedback: f64,
    pub time_l: f64,
    pub time_r: f64,
    pub damping: f64,
    pub enabled: bool,
    buf_l: Vec<f32>,
    buf_r: Vec<f32>,
    buf_size: usize,
    write_idx: usize,
    lp_l: f64,
    lp_r: f64,
}

impl StereoDelay {
    pub fn new(sr: f64) -> Self {
        let max = (sr * 2.0).ceil() as usize;
        StereoDelay {
            sr,
            mix: 0.3,
            feedback: 0.4,
            time_l: 0.375,
            time_r: 0.5,
            damping: 0.3,
            enabled: false,
            buf_l: vec![0.0; max],
            buf_r: vec![0.0; max],
            buf_size: max,
            write_idx: 0,
            lp_l: 0.0,
            lp_r: 0.0,
        }
    }
    pub fn set(&mut self, p: &str, v: &Value) {
        match p {
            "mix" => self.mix = v.num(),
            "feedback" => self.feedback = v.num(),
            "timeL" => self.time_l = v.num(),
            "timeR" => self.time_r = v.num(),
            "damping" => self.damping = v.num(),
            "enabled" => self.enabled = v.truthy(),
            _ => {}
        }
    }
    pub fn assign_defaults(&mut self) {
        self.enabled = false;
        self.mix = 0.3;
        self.feedback = 0.4;
        self.time_l = 0.375;
        self.time_r = 0.5;
        self.damping = 0.3;
    }
    pub fn assign(&mut self, obj: &Value) {
        for (k, v) in obj.fields() {
            self.set(k, v);
        }
    }
    #[inline]
    pub fn process(&mut self, in_l: f64, in_r: f64) -> (f64, f64) {
        if !self.enabled {
            return (in_l, in_r);
        }
        let dl = (self.time_l * self.sr).floor();
        let dr = (self.time_r * self.sr).floor();
        let idx_l = wrap_index(self.write_idx as f64 - dl, self.buf_size);
        let idx_r = wrap_index(self.write_idx as f64 - dr, self.buf_size);
        let tap_l0 = self.buf_l[idx_l] as f64;
        let tap_r0 = self.buf_r[idx_r] as f64;
        self.lp_l = flush(self.lp_l + self.damping * (tap_l0 - self.lp_l));
        self.lp_r = flush(self.lp_r + self.damping * (tap_r0 - self.lp_r));
        let tap_l = self.lp_l;
        let tap_r = self.lp_r;
        self.buf_l[self.write_idx] = f32r(in_l + tap_r * self.feedback);
        self.buf_r[self.write_idx] = f32r(in_r + tap_l * self.feedback);
        self.write_idx = (self.write_idx + 1) % self.buf_size;
        (in_l + tap_l * self.mix, in_r + tap_r * self.mix)
    }
}

struct Comb {
    buf: Vec<f32>,
    idx: usize,
    filt: f64,
}
struct Allpass {
    buf: Vec<f32>,
    idx: usize,
}

const FREEVERB_FIXED_GAIN: f64 = 0.015;
const FREEVERB_SCALE_WET: f64 = 3.0;

pub struct Freeverb {
    pub sr: f64,
    pub mix: f64,
    pub room_size: f64,
    pub damping: f64,
    pub enabled: bool,
    combs_l: Vec<Comb>,
    combs_r: Vec<Comb>,
    aps_l: Vec<Allpass>,
    aps_r: Vec<Allpass>,
}

impl Freeverb {
    pub fn new(sr: f64) -> Self {
        let scale = sr / 44100.0;
        let combs = [1116.0, 1188.0, 1277.0, 1356.0, 1422.0, 1491.0, 1557.0, 1617.0];
        let aps = [556.0, 441.0, 341.0, 225.0];
        let off = js_round(23.0 * scale) as usize;
        let len = |n: &f64| js_round(n * scale) as usize;
        Freeverb {
            sr,
            mix: 0.2,
            room_size: 0.8,
            damping: 0.5,
            enabled: false,
            combs_l: combs.iter().map(|n| Comb { buf: vec![0.0; len(n)], idx: 0, filt: 0.0 }).collect(),
            combs_r: combs.iter().map(|n| Comb { buf: vec![0.0; len(n) + off], idx: 0, filt: 0.0 }).collect(),
            aps_l: aps.iter().map(|n| Allpass { buf: vec![0.0; len(n)], idx: 0 }).collect(),
            aps_r: aps.iter().map(|n| Allpass { buf: vec![0.0; len(n) + off], idx: 0 }).collect(),
        }
    }
    pub fn set(&mut self, p: &str, v: &Value) {
        match p {
            "mix" => self.mix = v.num(),
            "roomSize" => self.room_size = v.num(),
            "damping" => self.damping = v.num(),
            "enabled" => self.enabled = v.truthy(),
            _ => {}
        }
    }
    pub fn assign_defaults(&mut self) {
        self.enabled = false;
        self.mix = 0.2;
        self.room_size = 0.8;
        self.damping = 0.5;
    }
    pub fn assign(&mut self, obj: &Value) {
        for (k, v) in obj.fields() {
            self.set(k, v);
        }
    }
    #[inline]
    pub fn process(&mut self, in_l: f64, in_r: f64) -> (f64, f64) {
        if !self.enabled {
            return (in_l, in_r);
        }
        let input = (in_l + in_r) * 0.5 * FREEVERB_FIXED_GAIN;
        let feedback = self.room_size * 0.28 + 0.7;
        let damp1 = self.damping * 0.4;
        let damp2 = 1.0 - damp1;
        let (mut out_l, mut out_r) = (0.0f64, 0.0f64);
        for i in 0..8 {
            let c = &mut self.combs_l[i];
            let s = c.buf[c.idx] as f64;
            c.filt = flush(s * damp2 + c.filt * damp1);
            c.buf[c.idx] = f32r(input + c.filt * feedback);
            c.idx = (c.idx + 1) % c.buf.len();
            out_l += s;
            let c = &mut self.combs_r[i];
            let s = c.buf[c.idx] as f64;
            c.filt = flush(s * damp2 + c.filt * damp1);
            c.buf[c.idx] = f32r(input + c.filt * feedback);
            c.idx = (c.idx + 1) % c.buf.len();
            out_r += s;
        }
        for i in 0..4 {
            let a = &mut self.aps_l[i];
            let b = a.buf[a.idx] as f64;
            a.buf[a.idx] = f32r(flush(out_l + b * 0.5));
            out_l = b - out_l;
            a.idx = (a.idx + 1) % a.buf.len();
            let a = &mut self.aps_r[i];
            let b = a.buf[a.idx] as f64;
            a.buf[a.idx] = f32r(flush(out_r + b * 0.5));
            out_r = b - out_r;
            a.idx = (a.idx + 1) % a.buf.len();
        }
        let wet = self.mix * FREEVERB_SCALE_WET;
        let dry = 1.0 - self.mix;
        (in_l * dry + out_l * wet, in_r * dry + out_r * wet)
    }
}

/// The FX chain the melodic synths run after their voices: chorus → delay →
/// reverb, addressed by `fx.<unit>.<field>` params.
pub struct FxChain {
    pub chorus: Chorus,
    pub delay: StereoDelay,
    pub reverb: Freeverb,
}

impl FxChain {
    pub fn new(sr: f64) -> Self {
        FxChain { chorus: Chorus::new(sr), delay: StereoDelay::new(sr), reverb: Freeverb::new(sr) }
    }
    /// `fx.<unit>.<field>` → that unit. False if `param` is not an fx path.
    pub fn set_param(&mut self, param: &str, v: &Value) -> bool {
        let mut it = param.split('.');
        if it.next() != Some("fx") {
            return false;
        }
        let unit = it.next().unwrap_or("");
        let field = it.next().unwrap_or("");
        match unit {
            "chorus" => self.chorus.set(field, v),
            "delay" => self.delay.set(field, v),
            "reverb" => self.reverb.set(field, v),
            _ => {}
        }
        true
    }
    /// A preset's `fx`: every unit back to its defaults, then the preset's fields.
    pub fn assign_preset(&mut self, fx: &Value) {
        self.chorus.assign_defaults();
        self.chorus.assign(fx.get("chorus"));
        self.delay.assign_defaults();
        self.delay.assign(fx.get("delay"));
        self.reverb.assign_defaults();
        self.reverb.assign(fx.get("reverb"));
    }
    #[inline]
    pub fn process(&mut self, l: f64, r: f64) -> (f64, f64) {
        let (l, r) = self.chorus.process(l, r);
        let (l, r) = self.delay.process(l, r);
        self.reverb.process(l, r)
    }
}
