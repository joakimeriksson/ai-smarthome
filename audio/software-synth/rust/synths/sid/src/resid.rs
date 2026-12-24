//! Port of the jsSID reSID core bundled in `js/sid-processor.js` (MOS 6581 /
//! 8580: envelope generators, oscillators with sync and ring modulation, the
//! two-integrator filter, the C64 output stage) and of the bundle's own
//! `SAMPLE_AVERAGE` clocking, the only sampling method the worklet uses.
//!
//! Integer registers (accumulators, shift registers, envelope counters) are
//! `i32` with the JS masks. The filter and output-stage states stay `f64`
//! because the JS keeps them as doubles and multiplies them by double
//! coefficients before shifting: `w0 * Vhp >> 20` is ToInt32 of a double
//! product, which [`to_i32`] reproduces (including the wrap when a resonant
//! filter's state grows past 2^31 / w0).
//!
//! Left out because nothing in the worklet reaches them: the bus value
//! (register reads), `ext_in` (always 0), and the other sampling methods.

use crate::js::to_i32;

pub const MOS6581: i32 = 0;
pub const MOS8580: i32 = 1;
const PAL_CLOCK: f64 = 985_248.0;
const FIXP_SHIFT: i32 = 16;
const FIXP_MASK: i32 = 0xffff;

/// The bundle's combined-waveform tables (`__ST`, `P_T`, `PS_`, `PST`, both
/// models) are a gzip blob that its stub `JXG.decompress` (base64 + LZW, no
/// inflate) decodes into one character repeated: every entry of all eight
/// tables reads 8075. That is the reference's behaviour, so it is ours;
/// `tests/parity.mjs` will flag it if the JS decompressor is ever fixed.
const COMBO_ENTRY: i32 = 8075;

// ---------------------------------------------------------------------------
// Envelope generator
// ---------------------------------------------------------------------------

const RATE_COUNTER_PERIOD: [i32; 16] = [9, 32, 63, 95, 149, 220, 267, 313, 392, 977, 1954, 3126, 3907, 11720, 19532, 31251];
const SUSTAIN_LEVEL: [i32; 16] = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff];

#[derive(Clone, Copy, PartialEq, Eq)]
enum EnvState {
    Attack,
    DecaySustain,
    Release,
}

pub struct Envelope {
    pub envelope_counter: i32,
    attack: i32,
    decay: i32,
    sustain: i32,
    release: i32,
    gate: i32,
    pub rate_counter: i32,
    exponential_counter: i32,
    exponential_counter_period: i32,
    state: EnvState,
    rate_period: i32,
    hold_zero: bool,
}

impl Envelope {
    fn new() -> Self {
        Envelope {
            envelope_counter: 0,
            attack: 0,
            decay: 0,
            sustain: 0,
            release: 0,
            gate: 0,
            rate_counter: 0,
            exponential_counter: 0,
            exponential_counter_period: 1,
            state: EnvState::Release,
            rate_period: RATE_COUNTER_PERIOD[0],
            hold_zero: true,
        }
    }

    fn write_control_reg(&mut self, control: i32) {
        let gate_next = control & 0x01;
        if self.gate == 0 && gate_next != 0 {
            self.state = EnvState::Attack;
            self.rate_period = RATE_COUNTER_PERIOD[self.attack as usize];
            self.hold_zero = false;
        } else if self.gate != 0 && gate_next == 0 {
            self.state = EnvState::Release;
            self.rate_period = RATE_COUNTER_PERIOD[self.release as usize];
        }
        self.gate = gate_next;
    }

    fn write_attack_decay(&mut self, v: i32) {
        self.attack = (v >> 4) & 0x0f;
        self.decay = v & 0x0f;
        if self.state == EnvState::Attack {
            self.rate_period = RATE_COUNTER_PERIOD[self.attack as usize];
        } else if self.state == EnvState::DecaySustain {
            self.rate_period = RATE_COUNTER_PERIOD[self.decay as usize];
        }
    }

    fn write_sustain_release(&mut self, v: i32) {
        self.sustain = (v >> 4) & 0x0f;
        self.release = v & 0x0f;
        if self.state == EnvState::Release {
            self.rate_period = RATE_COUNTER_PERIOD[self.release as usize];
        }
    }

    #[inline(always)]
    fn clock_one(&mut self) {
        self.rate_counter = self.rate_counter.wrapping_add(1);
        if self.rate_counter & 0x8000 != 0 {
            self.rate_counter = self.rate_counter.wrapping_add(1) & 0x7fff;
        }
        if self.rate_counter != self.rate_period {
            return;
        }
        self.clock_common();
    }

    #[inline]
    fn clock_common(&mut self) {
        self.rate_counter = 0;
        // `||` short-circuits: the exponential counter does not count during attack.
        if self.state == EnvState::Attack || {
            self.exponential_counter = self.exponential_counter.wrapping_add(1);
            self.exponential_counter == self.exponential_counter_period
        } {
            self.exponential_counter = 0;
            if self.hold_zero {
                return;
            }
            match self.state {
                EnvState::Attack => {
                    self.envelope_counter = self.envelope_counter.wrapping_add(1) & 0xff;
                    if self.envelope_counter == 0xff {
                        self.state = EnvState::DecaySustain;
                        self.rate_period = RATE_COUNTER_PERIOD[self.decay as usize];
                    }
                }
                EnvState::DecaySustain => {
                    if self.envelope_counter != SUSTAIN_LEVEL[self.sustain as usize] {
                        self.envelope_counter = self.envelope_counter.wrapping_sub(1) & 0xff;
                    }
                }
                EnvState::Release => {
                    self.envelope_counter = self.envelope_counter.wrapping_sub(1) & 0xff;
                }
            }
            self.set_exponential_counter();
        }
    }

    #[inline]
    fn set_exponential_counter(&mut self) {
        match self.envelope_counter {
            0xff => self.exponential_counter_period = 1,
            0x5d => self.exponential_counter_period = 2,
            0x36 => self.exponential_counter_period = 4,
            0x1a => self.exponential_counter_period = 8,
            0x0e => self.exponential_counter_period = 16,
            0x06 => self.exponential_counter_period = 30,
            0x00 => {
                self.exponential_counter_period = 1;
                self.hold_zero = true;
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Waveform generator
// ---------------------------------------------------------------------------

/// One oscillator. Sync/ring partners are fixed by the chip: oscillator `i`
/// is synced by `(i + 2) % 3` and syncs `(i + 1) % 3`, so [`Chip`] wires
/// them by index instead of by reference.
struct Wave {
    accumulator: i32,
    shift_register: i32,
    freq: i32,
    waveform: i32,
    pw: i32,
    test: i32,
    ring_mod: i32,
    sync: i32,
    msb_rising: bool,
}

impl Wave {
    fn new() -> Self {
        Wave { accumulator: 0, shift_register: 0x7ffff8, freq: 0, waveform: 0, pw: 0, test: 0, ring_mod: 0, sync: 0, msb_rising: false }
    }
    fn write_freq_lo(&mut self, v: i32) {
        self.freq = (self.freq & 0xff00) | (v & 0x00ff);
    }
    fn write_freq_hi(&mut self, v: i32) {
        self.freq = ((v << 8) & 0xff00) | (self.freq & 0x00ff);
    }
    fn write_pw_lo(&mut self, v: i32) {
        self.pw = (self.pw & 0xf00) | (v & 0x0ff);
    }
    fn write_pw_hi(&mut self, v: i32) {
        self.pw = ((v << 8) & 0xf00) | (self.pw & 0x0ff);
    }
    fn write_control_reg(&mut self, control: i32) {
        self.waveform = (control >> 4) & 0x0f;
        self.ring_mod = control & 0x04;
        self.sync = control & 0x02;
        let test_next = control & 0x08;
        if test_next != 0 {
            self.accumulator = 0;
            self.shift_register = 0;
        } else if self.test != 0 {
            self.shift_register = 0x7ffff8;
        }
        self.test = test_next;
    }

    #[inline(always)]
    fn clock_one(&mut self) {
        if self.test != 0 {
            return;
        }
        let prev = self.accumulator;
        self.accumulator = self.accumulator.wrapping_add(self.freq) & 0xffffff;
        self.msb_rising = (prev & 0x800000) == 0 && (self.accumulator & 0x800000) != 0;
        if (prev & 0x080000) == 0 && (self.accumulator & 0x080000) != 0 {
            let bit0 = ((self.shift_register >> 22) ^ (self.shift_register >> 17)) & 0x1;
            self.shift_register = (self.shift_register << 1) & 0x7fffff;
            self.shift_register |= bit0;
        }
    }

    #[inline(always)]
    fn out_t(&self, src_acc: i32) -> i32 {
        let msb = (if self.ring_mod != 0 { self.accumulator ^ src_acc } else { self.accumulator }) & 0x800000;
        ((if msb != 0 { !self.accumulator } else { self.accumulator }) >> 11) & 0xfff
    }
    #[inline(always)]
    fn out_p(&self) -> i32 {
        if self.test != 0 || (self.accumulator >> 12) >= self.pw {
            0xfff
        } else {
            0x000
        }
    }
    #[inline(always)]
    fn out_n(&self) -> i32 {
        let s = self.shift_register;
        ((s & 0x400000) >> 11)
            | ((s & 0x100000) >> 10)
            | ((s & 0x010000) >> 7)
            | ((s & 0x002000) >> 5)
            | ((s & 0x000800) >> 4)
            | ((s & 0x000080) >> 1)
            | ((s & 0x000010) << 1)
            | ((s & 0x000004) << 2)
    }

    /// `output()`; `src_acc` is the sync source's accumulator (ring mod).
    #[inline(always)]
    fn output(&self, src_acc: i32) -> i32 {
        match self.waveform {
            0x1 => self.out_t(src_acc),
            0x2 => self.accumulator >> 12,
            // Combined waveforms: see COMBO_ENTRY.
            0x3 => COMBO_ENTRY << 4,
            0x4 => self.out_p(),
            0x5 | 0x6 | 0x7 => (COMBO_ENTRY << 4) & self.out_p(),
            0x8 => self.out_n(),
            _ => 0,
        }
    }
}

// ---------------------------------------------------------------------------
// Voice
// ---------------------------------------------------------------------------

pub struct Voice {
    pub envelope: Envelope,
    wave: Wave,
    wave_zero: i32,
    voice_dc: i32,
}

impl Voice {
    fn new() -> Self {
        let mut v = Voice { envelope: Envelope::new(), wave: Wave::new(), wave_zero: 0, voice_dc: 0 };
        v.set_chip_model(MOS6581);
        v
    }
    fn set_chip_model(&mut self, model: i32) {
        if model == MOS6581 {
            self.wave_zero = 0x380;
            self.voice_dc = 0x800 * 0xff;
        } else {
            self.wave_zero = 0x800;
            self.voice_dc = 0;
        }
    }
    fn write_control_reg(&mut self, control: i32) {
        self.wave.write_control_reg(control);
        self.envelope.write_control_reg(control);
    }
}

// ---------------------------------------------------------------------------
// Filter
// ---------------------------------------------------------------------------

const F0_POINTS_6581: [[f64; 2]; 31] = [
    [0.0, 220.0], [0.0, 220.0], [128.0, 230.0], [256.0, 250.0],
    [384.0, 300.0], [512.0, 420.0], [640.0, 780.0], [768.0, 1600.0],
    [832.0, 2300.0], [896.0, 3200.0], [960.0, 4300.0], [992.0, 5000.0],
    [1008.0, 5400.0], [1016.0, 5700.0], [1023.0, 6000.0], [1023.0, 6000.0],
    [1024.0, 4600.0], [1024.0, 4600.0], [1032.0, 4800.0], [1056.0, 5300.0],
    [1088.0, 6000.0], [1120.0, 6600.0], [1152.0, 7200.0], [1280.0, 9500.0],
    [1408.0, 12000.0], [1536.0, 14500.0], [1664.0, 16000.0], [1792.0, 17100.0],
    [1920.0, 17700.0], [2047.0, 18000.0], [2047.0, 18000.0],
];

const F0_POINTS_8580: [[f64; 2]; 19] = [
    [0.0, 0.0], [0.0, 0.0], [128.0, 800.0], [256.0, 1600.0],
    [384.0, 2500.0], [512.0, 3300.0], [640.0, 4100.0], [768.0, 4800.0],
    [896.0, 5600.0], [1024.0, 6500.0], [1152.0, 7500.0], [1280.0, 8400.0],
    [1408.0, 9200.0], [1536.0, 9800.0], [1664.0, 10500.0], [1792.0, 11000.0],
    [1920.0, 11700.0], [2047.0, 12500.0], [2047.0, 12500.0],
];

/// `PointPlotter.interpolate` with the forward-difference segment plotter
/// (`spline_brute_force = false`). Entries are stored unrounded, `y + 0.5`,
/// exactly as the JS does — the cutoff curve is fractional.
fn interpolate(pts: &[[f64; 2]], plot: &mut [f64], res: f64) {
    let pn = pts.len() - 1;
    let (mut p0, mut p1, mut p2, mut p3) = (0usize, 1usize, 2usize, 3usize);
    while p2 != pn {
        if pts[p1][0] != pts[p2][0] {
            let (k1, k2);
            if pts[p0][0] == pts[p1][0] && pts[p2][0] == pts[p3][0] {
                k1 = (pts[p2][1] - pts[p1][1]) / (pts[p2][0] - pts[p1][0]);
                k2 = k1;
            } else if pts[p0][0] == pts[p1][0] {
                k2 = (pts[p3][1] - pts[p1][1]) / (pts[p3][0] - pts[p1][0]);
                k1 = (3.0 * (pts[p2][1] - pts[p1][1]) / (pts[p2][0] - pts[p1][0]) - k2) / 2.0;
            } else if pts[p2][0] == pts[p3][0] {
                k1 = (pts[p2][1] - pts[p0][1]) / (pts[p2][0] - pts[p0][0]);
                k2 = (3.0 * (pts[p2][1] - pts[p1][1]) / (pts[p2][0] - pts[p1][0]) - k1) / 2.0;
            } else {
                k1 = (pts[p2][1] - pts[p0][1]) / (pts[p2][0] - pts[p0][0]);
                k2 = (pts[p3][1] - pts[p1][1]) / (pts[p3][0] - pts[p1][0]);
            }
            interpolate_forward_difference(pts[p1][0], pts[p1][1], pts[p2][0], pts[p2][1], k1, k2, plot, res);
        }
        p0 += 1;
        p1 += 1;
        p2 += 1;
        p3 += 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn interpolate_forward_difference(x1: f64, y1: f64, x2: f64, y2: f64, k1: f64, k2: f64, plot: &mut [f64], res: f64) {
    let dx = x2 - x1;
    let dyy = y2 - y1;
    let a = ((k1 + k2) - 2.0 * dyy / dx) / (dx * dx);
    let b = ((k2 - k1) / dx - 3.0 * (x1 + x2) * a) / 2.0;
    let c = k1 - (3.0 * x1 * a + 2.0 * b) * x1;
    let d = y1 - ((x1 * a + b) * x1 + c) * x1;
    let mut y = ((a * x1 + b) * x1 + c) * x1 + d;
    let mut dy = (3.0 * a * (x1 + res) + 2.0 * b) * x1 * res + ((a * res + b) * res + c) * res;
    let mut d2y = (6.0 * a * (x1 + res) + 2.0 * b) * res * res;
    let d3y = 6.0 * a * res * res * res;
    let mut x = x1;
    while x <= x2 {
        plot[x.floor() as usize] = (if y < 0.0 { 0.0 } else { y }) + 0.5;
        y += dy;
        dy += d2y;
        d2y += d3y;
        x += res;
    }
}

/// The two FC → cutoff curves, built once and shared by every chip (the JS
/// builds identical copies per filter).
pub struct F0Curves {
    c6581: Vec<f64>,
    c8580: Vec<f64>,
}

impl F0Curves {
    pub fn new() -> Self {
        let mut c6581 = vec![f64::NAN; 2048];
        let mut c8580 = vec![f64::NAN; 2048];
        interpolate(&F0_POINTS_6581, &mut c6581, 1.0);
        interpolate(&F0_POINTS_8580, &mut c8580, 1.0);
        F0Curves { c6581, c8580 }
    }
}

impl Default for F0Curves {
    fn default() -> Self {
        Self::new()
    }
}

struct Filter {
    fc: i32,
    res: i32,
    filt: i32,
    voice3off: i32,
    hp_bp_lp: i32,
    vol: i32,
    vhp: f64,
    vbp: f64,
    vlp: f64,
    vnf: f64,
    enabled: bool,
    w0_ceil_1: f64,
    q_1024: f64,
    mixer_dc: f64,
    f0: Vec<f64>,
}

impl Filter {
    fn new(curves: &F0Curves) -> Self {
        let mut f = Filter {
            fc: 0,
            res: 0,
            filt: 0,
            voice3off: 0,
            hp_bp_lp: 0,
            vol: 0,
            vhp: 0.0,
            vbp: 0.0,
            vlp: 0.0,
            vnf: 0.0,
            enabled: true,
            w0_ceil_1: 0.0,
            q_1024: 0.0,
            mixer_dc: 0.0,
            f0: curves.c6581.clone(),
        };
        f.set_chip_model(MOS6581, curves);
        f
    }

    fn set_chip_model(&mut self, model: i32, curves: &F0Curves) {
        if model == MOS6581 {
            self.mixer_dc = (to_i32(-(0xfff as f64) * 0xff as f64 / 18.0) >> 7) as f64;
            self.f0.copy_from_slice(&curves.c6581);
        } else {
            self.mixer_dc = 0.0;
            self.f0.copy_from_slice(&curves.c8580);
        }
        self.set_w0();
        self.set_q();
    }

    fn write_fc_lo(&mut self, v: i32) {
        self.fc = (self.fc & 0x7f8) | (v & 0x007);
        self.set_w0();
    }
    fn write_fc_hi(&mut self, v: i32) {
        self.fc = ((v << 3) & 0x7f8) | (self.fc & 0x007);
        self.set_w0();
    }
    fn write_res_filt(&mut self, v: i32) {
        self.res = (v >> 4) & 0x0f;
        self.set_q();
        self.filt = v & 0x0f;
    }
    fn write_mode_vol(&mut self, v: i32) {
        self.voice3off = v & 0x80;
        self.hp_bp_lp = (v >> 4) & 0x07;
        self.vol = v & 0x0f;
    }

    fn set_w0(&mut self) {
        let w0 = 2.0 * std::f64::consts::PI * self.f0[self.fc as usize] * 1.048576;
        let w0_max_1 = 2.0 * std::f64::consts::PI * 16000.0 * 1.048576;
        // (The JS also derives w0_ceil_dt, used only by clock_delta.)
        self.w0_ceil_1 = if w0 <= w0_max_1 { w0 } else { w0_max_1 };
    }

    fn set_q(&mut self) {
        self.q_1024 = 1024.0 / (0.707 + 1.0 * self.res as f64 / 0x0f as f64);
    }

    #[inline(always)]
    fn clock_one(&mut self, voice1: i32, voice2: i32, voice3: i32) {
        let v1 = voice1 >> 7;
        let v2 = voice2 >> 7;
        let v3 = if self.voice3off != 0 && (self.filt & 0x04) == 0 { 0 } else { voice3 >> 7 };
        let ext = 0i32; // ext_in >> 7; the worklet never feeds the input
        if !self.enabled {
            self.vnf = (v1 + v2 + v3 + ext) as f64;
            self.vhp = 0.0;
            self.vbp = 0.0;
            self.vlp = 0.0;
            return;
        }
        let (vi, vnf) = match self.filt {
            0x1 => (v1, v2 + v3 + ext),
            0x2 => (v2, v1 + v3 + ext),
            0x3 => (v1 + v2, v3 + ext),
            0x4 => (v3, v1 + v2 + ext),
            0x5 => (v1 + v3, v2 + ext),
            0x6 => (v2 + v3, v1 + ext),
            0x7 => (v1 + v2 + v3, ext),
            0x8 => (ext, v1 + v2 + v3),
            0x9 => (v1 + ext, v2 + v3),
            0xa => (v2 + ext, v1 + v3),
            0xb => (v1 + v2 + ext, v3),
            0xc => (v3 + ext, v1 + v2),
            0xd => (v1 + v3 + ext, v2),
            0xe => (v2 + v3 + ext, v1),
            0xf => (v1 + v2 + v3 + ext, 0),
            _ => (0, v1 + v2 + v3 + ext),
        };
        self.vnf = vnf as f64;
        let dvbp = (to_i32(self.w0_ceil_1 * self.vhp) >> 20) as f64;
        let dvlp = (to_i32(self.w0_ceil_1 * self.vbp) >> 20) as f64;
        self.vbp -= dvbp;
        self.vlp -= dvlp;
        self.vhp = (to_i32(self.vbp * self.q_1024) >> 10) as f64 - self.vlp - vi as f64;
    }

    #[inline(always)]
    fn output(&self) -> f64 {
        if !self.enabled {
            return (self.vnf + self.mixer_dc) * self.vol as f64;
        }
        let vf = match self.hp_bp_lp {
            0x1 => self.vlp,
            0x2 => self.vbp,
            0x3 => self.vlp + self.vbp,
            0x4 => self.vhp,
            0x5 => self.vlp + self.vhp,
            0x6 => self.vbp + self.vhp,
            0x7 => self.vlp + self.vbp + self.vhp,
            _ => 0.0,
        };
        (self.vnf + vf + self.mixer_dc) * self.vol as f64
    }
}

// ---------------------------------------------------------------------------
// External (C64 output stage) filter
// ---------------------------------------------------------------------------

struct ExternalFilter {
    enabled: bool,
    w0hp: f64,
    w0lp: f64,
    vlp: f64,
    vhp: f64,
    vo: f64,
}

impl ExternalFilter {
    fn new() -> Self {
        let mut e = ExternalFilter { enabled: true, w0hp: 0.0, w0lp: 0.0, vlp: 0.0, vhp: 0.0, vo: 0.0 };
        e.set_sampling_parameter(15915.6);
        e
    }
    fn set_sampling_parameter(&mut self, pass_freq: f64) {
        self.w0hp = 105.0;
        self.w0lp = pass_freq * (2.0 * std::f64::consts::PI * 1.048576);
        if self.w0lp > 104858.0 {
            self.w0lp = 104858.0;
        }
    }
    #[inline(always)]
    fn clock_one(&mut self, vi: f64) {
        if !self.enabled {
            // (The JS subtracts its mixer_DC here; never reached.)
            self.vlp = 0.0;
            self.vhp = 0.0;
            self.vo = vi;
            return;
        }
        let dvlp = (to_i32((to_i32(self.w0lp) >> 8) as f64 * (vi - self.vlp)) >> 12) as f64;
        let dvhp = (to_i32(self.w0hp * (self.vlp - self.vhp)) >> 20) as f64;
        self.vo = self.vlp - self.vhp;
        self.vlp += dvlp;
        self.vhp += dvhp;
    }
}

// ---------------------------------------------------------------------------
// The chip
// ---------------------------------------------------------------------------

pub struct Chip {
    pub voice: [Voice; 3],
    filter: Filter,
    extfilt: ExternalFilter,
    cycles_per_sample: i32,
    sample_offset: i32,
    cycle_remainder: i32,
    // SAMPLE_AVERAGE state
    avg_tail: f64,
    avg_tail_w: f64,
    avg_pa: f64,
    avg_pb: f64,
    avg_pn: i32,
}

impl Chip {
    pub fn new(sample_rate: f64, curves: &F0Curves) -> Self {
        let mut c = Chip {
            voice: [Voice::new(), Voice::new(), Voice::new()],
            filter: Filter::new(curves),
            extfilt: ExternalFilter::new(),
            cycles_per_sample: 0,
            sample_offset: 0,
            cycle_remainder: 0,
            avg_tail: 0.0,
            avg_tail_w: 0.0,
            avg_pa: 0.0,
            avg_pb: 0.0,
            avg_pn: 0,
        };
        c.set_sampling_parameters(PAL_CLOCK, sample_rate);
        c.set_chip_model(MOS6581, curves);
        c
    }

    /// `set_sampling_parameters(clock, SAMPLE_AVERAGE, sr)` with the default
    /// pass frequency; the FIR set-up is for the resampling methods only.
    fn set_sampling_parameters(&mut self, clock_freq: f64, sample_freq: f64) {
        let mut pass_freq = 20000.0;
        if 2.0 * pass_freq / sample_freq >= 0.9 {
            pass_freq = 0.9 * sample_freq / 2.0;
        }
        self.extfilt.set_sampling_parameter(pass_freq);
        self.cycles_per_sample = to_i32((clock_freq / sample_freq * (1 << FIXP_SHIFT) as f64 + 0.5).floor());
        self.sample_offset = 0;
    }

    pub fn set_chip_model(&mut self, model: i32, curves: &F0Curves) {
        for v in self.voice.iter_mut() {
            v.set_chip_model(model);
        }
        self.filter.set_chip_model(model, curves);
        // (ExternalFilter's mixer_DC only matters when it is disabled.)
    }

    pub fn poke(&mut self, offset: usize, value: i32) {
        match offset {
            0x00 => self.voice[0].wave.write_freq_lo(value),
            0x01 => self.voice[0].wave.write_freq_hi(value),
            0x02 => self.voice[0].wave.write_pw_lo(value),
            0x03 => self.voice[0].wave.write_pw_hi(value),
            0x04 => self.voice[0].write_control_reg(value),
            0x05 => self.voice[0].envelope.write_attack_decay(value),
            0x06 => self.voice[0].envelope.write_sustain_release(value),
            0x07 => self.voice[1].wave.write_freq_lo(value),
            0x08 => self.voice[1].wave.write_freq_hi(value),
            0x09 => self.voice[1].wave.write_pw_lo(value),
            0x0a => self.voice[1].wave.write_pw_hi(value),
            0x0b => self.voice[1].write_control_reg(value),
            0x0c => self.voice[1].envelope.write_attack_decay(value),
            0x0d => self.voice[1].envelope.write_sustain_release(value),
            0x0e => self.voice[2].wave.write_freq_lo(value),
            0x0f => self.voice[2].wave.write_freq_hi(value),
            0x10 => self.voice[2].wave.write_pw_lo(value),
            0x11 => self.voice[2].wave.write_pw_hi(value),
            0x12 => self.voice[2].write_control_reg(value),
            0x13 => self.voice[2].envelope.write_attack_decay(value),
            0x14 => self.voice[2].envelope.write_sustain_release(value),
            0x15 => self.filter.write_fc_lo(value),
            0x16 => self.filter.write_fc_hi(value),
            0x17 => self.filter.write_res_filt(value),
            0x18 => self.filter.write_mode_vol(value),
            _ => {}
        }
    }

    #[inline(always)]
    fn voice_output(&self, i: usize) -> i32 {
        let v = &self.voice[i];
        let src_acc = self.voice[(i + 2) % 3].wave.accumulator;
        (v.wave.output(src_acc) - v.wave_zero) * v.envelope.envelope_counter + v.voice_dc
    }

    /// One chip cycle.
    #[inline(always)]
    fn clock_one(&mut self) {
        for v in self.voice.iter_mut() {
            v.envelope.clock_one();
        }
        for v in self.voice.iter_mut() {
            v.wave.clock_one();
        }
        // synchronize(): oscillator i resets its sync destination (i+1)%3,
        // unless i is itself being synced by (i+2)%3 on this cycle.
        for i in 0..3 {
            let dest = (i + 1) % 3;
            let src = (i + 2) % 3;
            let w = &self.voice[i].wave;
            if w.msb_rising && self.voice[dest].wave.sync != 0 && !(w.sync != 0 && self.voice[src].wave.msb_rising) {
                self.voice[dest].wave.accumulator = 0;
            }
        }
        let (o0, o1, o2) = (self.voice_output(0), self.voice_output(1), self.voice_output(2));
        self.filter.clock_one(o0, o1, o2);
        let f = self.filter.output();
        self.extfilt.clock_one(f);
    }

    /// The bundle's SAMPLE_AVERAGE (a CIC-2 decimator over every cycle).
    fn clock_average(&mut self, mut delta_t: i32, buf: &mut [f64], n: usize) -> usize {
        let scale = 1.0 / (((4095 * 255) >> 7) as f64 * 3.0 * 15.0 * 2.0 / 65536.0);
        let mut s = 0usize;
        loop {
            let next_sample_offset = self.sample_offset.wrapping_add(self.cycles_per_sample);
            let delta_t_sample = next_sample_offset >> FIXP_SHIFT;
            if delta_t_sample > delta_t {
                break;
            }
            if s >= n {
                return s;
            }
            let len = self.avg_pn.wrapping_add(delta_t_sample);
            let inv = 1.0 / len as f64;
            let mut a = self.avg_pa;
            let mut b = self.avg_pb;
            let mut i = self.avg_pn;
            while i < len {
                self.clock_one();
                let x = self.extfilt.vo;
                let u = (i as f64 + 0.5) * inv;
                b += x * u;
                a += x - x * u;
                i += 1;
            }
            self.avg_pa = 0.0;
            self.avg_pb = 0.0;
            self.avg_pn = 0;
            delta_t = delta_t.wrapping_sub(delta_t_sample);
            self.sample_offset = next_sample_offset & FIXP_MASK;

            let mut v = (self.avg_tail + a) / ((self.avg_tail_w + len as f64) * 0.5) * scale;
            self.avg_tail = b;
            self.avg_tail_w = len as f64;
            if v >= 32767.0 {
                v = 32767.0;
            } else if v < -32768.0 {
                v = -32768.0;
            }
            buf[s] = v / 32768.0;
            s += 1;
        }
        if delta_t > 0 {
            let nominal = ((self.cycles_per_sample >> FIXP_SHIFT) + 1) as f64;
            for _ in 0..delta_t {
                self.clock_one();
                let xx = self.extfilt.vo;
                let uu = (self.avg_pn as f64 + 0.5) / nominal;
                self.avg_pb += xx * uu;
                self.avg_pa += xx - xx * uu;
                self.avg_pn += 1;
            }
        }
        self.sample_offset = self.sample_offset.wrapping_sub(delta_t.wrapping_shl(FIXP_SHIFT as u32));
        s
    }

    /// `generateIntoBuffer(count, buf, 0)`; `buf` stands for the plain JS
    /// Array the worklet passes, so it holds doubles.
    pub fn generate_into_buffer(&mut self, buf: &mut [f64]) -> usize {
        let count = buf.len();
        buf.fill(0.0);
        let budget = to_i32(self.cycles_per_sample as f64 * count as f64 + self.cycle_remainder as f64);
        let delta = budget >> FIXP_SHIFT;
        self.cycle_remainder = budget & ((1 << FIXP_SHIFT) - 1);
        let s = self.clock_average(delta, buf, count);
        for fill in s..count {
            buf[fill] = if fill > 0 { buf[fill - 1] } else { 0.0 };
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cutoff_curves_match_the_js() {
        // Values printed by the JS reference's PointPlotter.
        let c = F0Curves::new();
        assert_eq!(c.c6581[0], 220.5);
        assert_eq!(c.c6581[1], 220.5585949420929);
        assert_eq!(c.c6581[1023], 6000.5);
        assert_eq!(c.c6581[1024], 4600.5);
        assert_eq!(c.c6581[2047], 18000.499999999985);
        assert_eq!(c.c8580[0], 0.5);
        assert_eq!(c.c8580[1], 6.75);
        assert_eq!(c.c8580[2047], 12500.499999999996);
        assert!(c.c6581.iter().chain(c.c8580.iter()).all(|v| !v.is_nan()));
    }
    #[test]
    fn mixer_dc_is_the_js_shift() {
        // -0xfff*0xff/18 >> 7 in JS
        assert_eq!(to_i32(-(0xfff as f64) * 0xff as f64 / 18.0) >> 7, -454);
    }
}
