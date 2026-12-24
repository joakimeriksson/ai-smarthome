//! SID Synth: port of `js/sid-processor.js` — three reSID MOS 6581 chips (one
//! per voice; the chip's three oscillators are the note, a layer and the
//! sync/ring/osc2 helper), GoatTracker2-style wave/pulse/filter tables run on
//! 50 Hz frames, a frame-rate filter envelope, delayed vibrato, and the
//! output stage (droop shelf, DC blocker, tanh, warm-up mute). The JS is the
//! reference; `tests/parity.mjs` renders both and requires them to agree.
//!
//! The chip emulation is in [`resid`]; JS coercion rules in [`js`]. The
//! patch is kept as JS values ([`JsVal`]) because the processor reads it
//! with `x || 0`, `x | 0`, `x !== undefined` and truthiness, and a preset or
//! `param` message can store booleans, nulls or absent keys in any field.

pub mod js;
pub mod resid;

use host::{export_engine, Ctx, Engine, Outbox, Value};
use js::{index, js_max, js_min, js_round, to_i32, JsVal};
use resid::{Chip, F0Curves, MOS6581, MOS8580};

const NUM_VOICES: usize = 3;
const NUM_CHIPS: usize = 3;
/// A released chip keeps running this long after its envelopes reach zero,
/// so the filter and output stage settle before it is frozen.
const IDLE_SAMPLES: i32 = 4096;

// GT2 frequency tables (gplay.c): exact C64 SID frequencies for notes 0-95.
const FREQTBLLO: [i32; 96] = [
    0x17, 0x27, 0x39, 0x4b, 0x5f, 0x74, 0x8a, 0xa1, 0xba, 0xd4, 0xf0, 0x0e, 0x2d, 0x4e, 0x71, 0x96, 0xbe, 0xe8, 0x14, 0x43, 0x74, 0xa9, 0xe1, 0x1c,
    0x5a, 0x9c, 0xe2, 0x2d, 0x7c, 0xcf, 0x28, 0x85, 0xe8, 0x52, 0xc1, 0x37, 0xb4, 0x39, 0xc5, 0x5a, 0xf7, 0x9e, 0x4f, 0x0a, 0xd1, 0xa3, 0x82, 0x6e,
    0x68, 0x71, 0x8a, 0xb3, 0xee, 0x3c, 0x9e, 0x15, 0xa2, 0x46, 0x04, 0xdc, 0xd0, 0xe2, 0x14, 0x67, 0xdd, 0x79, 0x3c, 0x29, 0x44, 0x8d, 0x08, 0xb8,
    0xa1, 0xc5, 0x28, 0xcd, 0xba, 0xf1, 0x78, 0x53, 0x87, 0x1a, 0x10, 0x71, 0x42, 0x89, 0x4f, 0x9b, 0x74, 0xe2, 0xf0, 0xa6, 0x0e, 0x33, 0x20, 0xff,
];
const FREQTBLHI: [i32; 96] = [
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x02, 0x02, 0x02, 0x02, 0x02, 0x02, 0x02, 0x03, 0x03, 0x03, 0x03, 0x03, 0x04,
    0x04, 0x04, 0x04, 0x05, 0x05, 0x05, 0x06, 0x06, 0x06, 0x07, 0x07, 0x08, 0x08, 0x09, 0x09, 0x0a, 0x0a, 0x0b, 0x0c, 0x0d, 0x0d, 0x0e, 0x0f, 0x10,
    0x11, 0x12, 0x13, 0x14, 0x15, 0x17, 0x18, 0x1a, 0x1b, 0x1d, 0x1f, 0x20, 0x22, 0x24, 0x27, 0x29, 0x2b, 0x2e, 0x31, 0x34, 0x37, 0x3a, 0x3e, 0x41,
    0x45, 0x49, 0x4e, 0x52, 0x57, 0x5c, 0x62, 0x68, 0x6e, 0x75, 0x7c, 0x83, 0x8b, 0x93, 0x9c, 0xa5, 0xaf, 0xb9, 0xc4, 0xd0, 0xdd, 0xea, 0xf8, 0xff,
];

/// `freqtbllo[i] | (freqtblhi[i] << 8)`, where a non-integer/out-of-range
/// index reads `undefined` (→ 0 under `|`).
fn freq_entry(i: f64) -> f64 {
    match index(i, 96) {
        Some(k) => (FREQTBLLO[k] | (FREQTBLHI[k] << 8)) as f64,
        None => 0.0,
    }
}

/// MIDI note → SID frequency register (table index = note - 12, clamped to
/// C-0..B-7, interpolated between entries). NaN in, NaN out, as in the JS.
fn midi_to_sid_freq(note: f64) -> f64 {
    let sid_note = js_max(0.0, js_min(95.0, note - 12.0));
    let idx = js_min(94.0, sid_note.floor());
    let frac = sid_note - idx;
    let freq_a = freq_entry(idx);
    if frac < 0.001 {
        return freq_a;
    }
    let freq_b = freq_entry(idx + 1.0);
    js_round(freq_a + (freq_b - freq_a) * frac)
}

// MOS 6581 datasheet envelope times (ms), for the software filter envelope.
const SID_ATTACK_MS: [f64; 16] = [2.0, 8.0, 16.0, 24.0, 38.0, 56.0, 68.0, 80.0, 100.0, 250.0, 500.0, 800.0, 1000.0, 3000.0, 5000.0, 8000.0];
const SID_DECAY_MS: [f64; 16] = [6.0, 24.0, 48.0, 72.0, 114.0, 168.0, 204.0, 240.0, 300.0, 750.0, 1500.0, 2400.0, 3000.0, 9000.0, 15000.0, 24000.0];
const SWEEP_DECAY_RATES: [f64; 16] = [255.0, 128.0, 64.0, 48.0, 32.0, 24.0, 20.0, 16.0, 12.0, 6.0, 3.0, 2.0, 1.5, 0.5, 0.3, 0.17];

// ---------------------------------------------------------------------------
// The patch object
// ---------------------------------------------------------------------------

/// Every key the processor reads. The first 24 are DEFAULT_PARAMS (a preset
/// replaces them), then the performance controls a preset keeps, then the
/// layer keys that only a preset or `param` message sets.
const PARAM_NAMES: [&str; 35] = [
    "waveform", "pulseWidth", "ad", "sr", "osc2On", "osc2Waveform", "osc2Detune", "osc2EnvAmt", "osc2SweepSpeed", "ringMod", "hardSync",
    "filterOn", "filterMode", "filterCutoff", "filterReso", "filterEnvAmt", "fltAd", "fltSr", "masterVolume", "layerOn", "vibDepth",
    "vibRate", "vibDelay", "filterVelAmt", // DEFAULT_PARAMS ends here
    "pitchBend", "pitchBendRange", "portamento", "portamentoTime", // PERFORMANCE_PARAMS
    "layerDetune", "layerFine", "layerPW", "layerAd", "layerSr", "layerWave", "layerDelay",
];
const PERF_START: usize = 24;
const PERF_END: usize = 28;

const WAVEFORM: usize = 0;
const PULSE_WIDTH: usize = 1;
const AD: usize = 2;
const SR: usize = 3;
const OSC2_ON: usize = 4;
const OSC2_WAVEFORM: usize = 5;
const OSC2_DETUNE: usize = 6;
const OSC2_ENV_AMT: usize = 7;
const OSC2_SWEEP_SPEED: usize = 8;
const RING_MOD: usize = 9;
const HARD_SYNC: usize = 10;
const FILTER_ON: usize = 11;
const FILTER_MODE: usize = 12;
const FILTER_CUTOFF: usize = 13;
const FILTER_RESO: usize = 14;
const FILTER_ENV_AMT: usize = 15;
const FLT_AD: usize = 16;
const FLT_SR: usize = 17;
const MASTER_VOLUME: usize = 18;
const LAYER_ON: usize = 19;
const VIB_DEPTH: usize = 20;
const VIB_RATE: usize = 21;
const VIB_DELAY: usize = 22;
const FILTER_VEL_AMT: usize = 23;
const PITCH_BEND: usize = 24;
const PITCH_BEND_RANGE: usize = 25;
const PORTAMENTO: usize = 26;
const PORTAMENTO_TIME: usize = 27;
const LAYER_DETUNE: usize = 28;
const LAYER_FINE: usize = 29;
const LAYER_PW: usize = 30;
const LAYER_AD: usize = 31;
const LAYER_SR: usize = 32;
const LAYER_WAVE: usize = 33;
const LAYER_DELAY: usize = 34;

/// DEFAULT_PARAMS plus the constructor's performance defaults.
fn default_params() -> [JsVal; 35] {
    use JsVal::{Bool, Num, Undef};
    [
        Num(0x41 as f64),  // waveform
        Num(0x800 as f64), // pulseWidth
        Num(0x0A as f64),  // ad
        Num(0xF8 as f64),  // sr
        Bool(false),       // osc2On
        Num(0x11 as f64),  // osc2Waveform
        Num(0.0),          // osc2Detune
        Num(0.0),          // osc2EnvAmt
        Num(8.0),          // osc2SweepSpeed
        Bool(false),       // ringMod
        Bool(false),       // hardSync
        Bool(false),       // filterOn
        Num(0x10 as f64),  // filterMode
        Num(0xFF as f64),  // filterCutoff
        Num(0.0),          // filterReso
        Num(0.0),          // filterEnvAmt
        Num(0x08 as f64),  // fltAd
        Num(0.0),          // fltSr
        Num(0x0F as f64),  // masterVolume
        Bool(false),       // layerOn
        Num(0.0),          // vibDepth
        Num(5.5),          // vibRate
        Num(0.24),         // vibDelay
        Num(0.0),          // filterVelAmt
        Num(0.0),          // pitchBend
        Num(2.0),          // pitchBendRange
        Bool(false),       // portamento
        Num(0.1),          // portamentoTime
        Undef,
        Undef,
        Undef,
        Undef,
        Undef,
        Undef,
        Undef,
    ]
}

struct Params([JsVal; 35]);

impl Params {
    #[inline(always)]
    fn g(&self, k: usize) -> JsVal {
        self.0[k]
    }
    /// `this.params[name] = value`. Keys the processor never reads are dropped.
    fn set(&mut self, name: &str, v: JsVal) {
        if let Some(k) = PARAM_NAMES.iter().position(|n| *n == name) {
            self.0[k] = v;
        }
    }
}

// ---------------------------------------------------------------------------
// GT2 tables
// ---------------------------------------------------------------------------

/// A `Uint8Array` of `len` bytes; only the first 255 can ever be indexed.
#[derive(Clone, Copy)]
struct Table {
    data: [u8; 256],
    len: usize,
}

impl Table {
    fn zeros(len: usize) -> Self {
        Table { data: [0; 256], len }
    }
    /// `table[pos]`, NaN standing for `undefined`.
    #[inline]
    fn at(&self, pos: f64) -> f64 {
        match index(pos, self.len) {
            Some(i) if i < 256 => self.data[i] as f64,
            Some(_) => 0.0, // past what we store: never indexed (pos <= 254)
            None => f64::NAN,
        }
    }
    /// `new Uint8Array(src)`; `None` where the JS constructor throws.
    fn from_value(src: &Value) -> Option<Table> {
        match src {
            Value::Arr(a) => {
                let mut t = Table::zeros(a.len());
                for (i, v) in a.iter().take(256).enumerate() {
                    t.data[i] = to_i32(JsVal::from_value(v).num()) as u8;
                }
                Some(t)
            }
            Value::Null | Value::Obj(_) => Some(Table::zeros(0)),
            // A primitive is a length (ToIndex): truncated, NaN → 0, negative throws.
            _ => {
                let n = JsVal::from_value(src).num();
                let n = if n.is_nan() { 0.0 } else { n.trunc() };
                if (0.0..=9_007_199_254_740_991.0).contains(&n) {
                    Some(Table::zeros(n as usize))
                } else {
                    None
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Voice state
// ---------------------------------------------------------------------------

/// `v.tbl`. Pointers and timers are doubles: a table byte read past an
/// array's end is `undefined`, carried here as NaN, and every comparison the
/// JS makes with it is false exactly as with NaN.
#[derive(Clone, Copy)]
struct TblState {
    wave_ptr: f64,
    wavetime: f64,
    wave_active: bool,
    table_note: f64,
    abs_note: f64,
    pulse_ptr: f64,
    pulse_active: bool,
    pulsetime: f64,
    table_pulse: f64,
}

#[derive(Clone, Copy)]
struct VoiceState {
    active: bool,
    played: bool,
    /// `msg.velocity || 0`, the only way the velocity is read.
    velocity: f64,
    base_note: f64,
    sweep: f64,
    glide: f64,
    glide_step: f64,
    tick: f64,
    age: f64,
    vib: f64,
    layer_pending: i32,
    layer_ctrl: i32,
    tbl: TblState,
}

impl VoiceState {
    fn new() -> Self {
        VoiceState {
            active: false,
            played: false,
            velocity: 0.0,
            base_note: 0.0,
            sweep: 0.0,
            glide: 0.0,
            glide_step: 0.0,
            tick: 0.0,
            age: 0.0,
            vib: 0.0,
            layer_pending: 0,
            layer_ctrl: 0,
            tbl: TblState {
                wave_ptr: 0.0,
                wavetime: 0.0,
                wave_active: false,
                table_note: 0.0,
                abs_note: -1.0,
                pulse_ptr: 0.0,
                pulse_active: false,
                pulsetime: 0.0,
                table_pulse: 0x800 as f64,
            },
        }
    }
}

#[derive(Clone, Copy)]
struct FltEnv {
    level: f64,
    stage: i32, // 0=off, 1=A, 2=D, 3=S, 4=R
}

struct GFilter {
    ptr: f64,
    mod_ticks: f64,
    mod_speed: f64,
    cutoff8: f64,
}

#[inline]
fn truthy_num(x: f64) -> bool {
    x != 0.0 && !x.is_nan()
}

// ---------------------------------------------------------------------------
// The processor
// ---------------------------------------------------------------------------

pub struct SidSynth {
    sr: f64,
    curves: F0Curves,
    sids: Vec<Chip>,
    /// Shadow registers (`Int16Array(32)` per chip).
    regs: [[i16; 32]; NUM_CHIPS],
    /// `_mixBuf` (a Float32Array) and `_chipBuf` (a plain Array: doubles).
    mix: Vec<f32>,
    chip_buf: Vec<f64>,
    idle: [i32; NUM_CHIPS],
    hold: [f32; NUM_CHIPS],
    voices: [VoiceState; NUM_VOICES],
    params: Params,
    last_note: JsVal,
    table_enabled: bool,
    ltable: [Table; 3],
    rtable: [Table; 3],
    start_wave: f64,
    start_pulse: f64,
    start_filter: f64,
    gflt: GFilter,
    flt_envs: [FltEnv; NUM_VOICES],
    tick_counter: f64,
    samples_per_tick: f64,
    dc_x: f64,
    dc_y: f64,
    dc_r: f64,
    dc_primed: bool,
    droop: [f64; 2],
    ramp_len: f64,
    warmup: f64,
}

impl SidSynth {
    /// Register write with change detection. Routing/mode/volume writes move
    /// the 6581's DC level, so they may start a settle mute.
    fn w(&mut self, chip: usize, addr: usize, value: i32) {
        let value = value & 0xFF;
        if self.regs[chip][addr] as i32 == value {
            return;
        }
        self.regs[chip][addr] = value as i16;
        self.idle[chip] = 0;
        self.sids[chip].poke(addr, value);
        if addr == 0x17 || addr == 0x18 {
            self.dc_step();
        }
    }

    #[inline]
    fn poke(&mut self, vi: usize, channel: usize, reg: usize, value: i32) {
        self.w(vi, channel * 7 + reg, value);
    }

    fn dc_step(&mut self) {
        for c in 0..NUM_CHIPS {
            if self.voices[c].active {
                return;
            }
            for k in 0..3 {
                if self.sids[c].voice[k].envelope.envelope_counter != 0 {
                    return;
                }
            }
        }
        self.warmup = js_max(self.warmup, js_round(self.sr * 0.12));
    }

    fn refresh_freqs(&mut self, vi: usize) {
        let v = self.voices[vi];
        if !v.played {
            return;
        }
        let p = &self.params;
        let t = v.tbl;
        let off = p.g(PITCH_BEND).or0() * p.g(PITCH_BEND_RANGE).or0() + v.glide + v.vib;
        let note0 = (if t.abs_note >= 0.0 { t.abs_note } else { v.base_note + t.table_note }) + off;
        let sweep_st = p.g(OSC2_ENV_AMT).or0() * (v.sweep / 255.0) * 48.0;
        let det = p.g(OSC2_DETUNE).or0();
        let (f0, f2);
        if p.g(HARD_SYNC).truthy() || p.g(RING_MOD).truthy() {
            f0 = midi_to_sid_freq(note0 + det + sweep_st);
            f2 = midi_to_sid_freq(v.base_note + off);
        } else {
            f0 = midi_to_sid_freq(note0);
            f2 = midi_to_sid_freq(v.base_note + off + det + sweep_st);
        }
        let layer = if p.g(LAYER_ON).truthy() {
            let f = midi_to_sid_freq(v.base_note + p.g(LAYER_DETUNE).i32() as f64 + off) + p.g(LAYER_FINE).i32() as f64;
            Some(js_max(0.0, js_min(0xFFFF as f64, f)))
        } else {
            None
        };
        let (f0, f2) = (to_i32(f0), to_i32(f2));
        self.poke(vi, 0, 0x00, f0 & 0xFF);
        self.poke(vi, 0, 0x01, (f0 >> 8) & 0xFF);
        self.poke(vi, 2, 0x00, f2 & 0xFF);
        self.poke(vi, 2, 0x01, (f2 >> 8) & 0xFF);
        if let Some(f1) = layer {
            let f1 = to_i32(f1);
            self.poke(vi, 1, 0x00, f1 & 0xFF);
            self.poke(vi, 1, 0x01, (f1 >> 8) & 0xFF);
        }
    }

    fn set_pulse(&mut self, vi: usize, channel: usize, pw12: f64) {
        let pw = to_i32(pw12);
        self.poke(vi, channel, 0x02, pw & 0xFF);
        self.poke(vi, channel, 0x03, (pw >> 8) & 0x0F);
    }

    /// Gate on with the envelope's rate counter cleared first — what a
    /// player's hard restart achieves; without it every note waited out the
    /// SID "ADSR bug" wrap (32-35 ms late).
    fn gate_on(&mut self, chip: usize, channel: usize, ctrl: i32) {
        let reg = channel * 7 + 0x04;
        let cur = self.regs[chip][reg] as i32;
        if cur & 0x01 != 0 {
            self.w(chip, reg, cur & 0xFE);
        }
        self.sids[chip].voice[channel].envelope.rate_counter = 0;
        self.w(chip, reg, ctrl | 0x01);
    }

    fn gate_off(&mut self, chip: usize, channel: usize) {
        let reg = channel * 7 + 0x04;
        let cur = self.regs[chip][reg] as i32;
        if cur > 0 {
            self.w(chip, reg, cur & 0xFE);
        }
    }

    fn note_on(&mut self, vi: usize, msg: &Value) {
        let note = JsVal::field(msg, "note");
        // Portamento: a frame-stepped slide from the last note played.
        let from = self.last_note;
        let glide = if self.params.g(PORTAMENTO).truthy() && !from.strict_eq(JsVal::Null) && !from.strict_eq(note) {
            from.num() - note.num()
        } else {
            0.0
        };
        let glide_step = if truthy_num(glide) { glide.abs() / js_max(1.0, self.params.g(PORTAMENTO_TIME).or0() * 50.0) } else { 0.0 };
        self.last_note = note;
        let pw = self.params.g(PULSE_WIDTH).num();
        {
            let v = &mut self.voices[vi];
            v.glide = glide;
            v.glide_step = glide_step;
            v.active = true;
            v.played = true;
            v.velocity = JsVal::field(msg, "velocity").or0();
            v.base_note = note.num();
            v.tick = 0.0;
            v.age = 0.0;
            v.vib = 0.0;
        }
        // A note never waits out more than the fade-in of a settle mute.
        self.warmup = js_min(self.warmup, self.ramp_len);

        // Osc2 sweep starts at max (strict `!== 0`: an absent amount still arms it).
        self.voices[vi].sweep = if !self.params.g(OSC2_ENV_AMT).strict_eq(JsVal::Num(0.0)) { 255.0 } else { 0.0 };
        {
            let t = &mut self.voices[vi].tbl;
            t.wave_ptr = 0.0;
            t.wavetime = 0.0;
            t.wave_active = false;
            t.pulse_ptr = 0.0;
            t.pulse_active = false;
            t.pulsetime = 0.0;
            t.table_note = 0.0;
            t.abs_note = -1.0;
            t.table_pulse = pw;
        }

        // Channel 0: the note (the slave oscillator under sync).
        let (ad, sr) = (self.params.g(AD).i32(), self.params.g(SR).i32());
        self.poke(vi, 0, 0x05, ad);
        self.poke(vi, 0, 0x06, sr);
        self.set_pulse(vi, 0, pw);

        // Channel 2: sync source / ring partner / audible osc2.
        let osc2_on = self.params.g(OSC2_ON).truthy();
        let hard_sync = self.params.g(HARD_SYNC).truthy();
        let ring_mod = self.params.g(RING_MOD).truthy();
        if osc2_on || hard_sync || ring_mod {
            self.set_pulse(vi, 2, pw);
            if osc2_on {
                self.poke(vi, 2, 0x05, ad);
                self.poke(vi, 2, 0x06, sr);
            } else {
                // Silent: no waveform bits, the oscillator still ticks for sync.
                self.w(vi, 0x12, 0x00);
            }
        } else {
            self.gate_off(vi, 2);
        }

        // Channel 1: the layer oscillator.
        self.voices[vi].layer_pending = 0;
        let layer_on = self.params.g(LAYER_ON).truthy();
        if layer_on {
            let p = &self.params;
            let lpw = if !p.g(LAYER_PW).is_undef() { p.g(LAYER_PW) } else { p.g(PULSE_WIDTH) };
            let lad = if !p.g(LAYER_AD).is_undef() { p.g(LAYER_AD) } else { p.g(AD) };
            let lsr = if !p.g(LAYER_SR).is_undef() { p.g(LAYER_SR) } else { p.g(SR) };
            self.set_pulse(vi, 1, lpw.num());
            self.poke(vi, 1, 0x05, lad.i32());
            self.poke(vi, 1, 0x06, lsr.i32());
        } else {
            self.gate_off(vi, 1);
        }

        self.refresh_freqs(vi);

        let mut ctrl = self.params.g(WAVEFORM).i32() & 0xF0;
        if hard_sync {
            ctrl |= 0x02;
        }
        if ring_mod {
            ctrl |= 0x04;
        }
        self.gate_on(vi, 0, ctrl);
        if osc2_on {
            let c2 = self.params.g(OSC2_WAVEFORM).i32() & 0xF0;
            self.gate_on(vi, 2, c2);
        }
        if layer_on {
            let p = &self.params;
            let lctrl = (if !p.g(LAYER_WAVE).is_undef() { p.g(LAYER_WAVE) } else { p.g(WAVEFORM) }).i32() & 0xF0;
            let delay = p.g(LAYER_DELAY).i32();
            if delay > 0 {
                self.voices[vi].layer_pending = delay;
                self.voices[vi].layer_ctrl = lctrl;
                self.gate_off(vi, 1);
            } else {
                self.gate_on(vi, 1, lctrl);
            }
        }

        // Filter envelope restarts; tables run their first frame now (as in GT2).
        self.flt_envs[vi] = FltEnv { level: 0.0, stage: 1 };
        if self.table_enabled {
            if self.start_wave > 0.0 {
                let t = &mut self.voices[vi].tbl;
                t.wave_ptr = self.start_wave;
                t.wave_active = true;
                t.wavetime = 0.0;
            }
            if self.start_pulse > 0.0 {
                let t = &mut self.voices[vi].tbl;
                t.pulse_ptr = self.start_pulse;
                t.pulse_active = true;
            }
            if self.start_filter > 0.0 {
                self.gflt.ptr = self.start_filter;
                self.gflt.mod_ticks = 0.0;
                self.execute_filter_table();
                for c in 0..NUM_CHIPS {
                    if c != vi {
                        self.update_filter(c);
                    }
                }
            }
            self.execute_wavetable(vi);
            self.execute_pulsetable(vi);
            self.refresh_freqs(vi);
        }
        self.update_filter(vi);
    }

    fn note_off(&mut self, vi: usize) {
        self.voices[vi].active = false;
        self.voices[vi].layer_pending = 0;
        // Gate off only: the SYNC/RING bits and a table-set waveform stay.
        self.gate_off(vi, 0);
        self.gate_off(vi, 1);
        self.gate_off(vi, 2);
        self.flt_envs[vi].stage = 4;
    }

    /// A new filter table starts from the patch's cutoff.
    fn reset_filter_table(&mut self) {
        self.gflt.ptr = 0.0;
        self.gflt.mod_ticks = 0.0;
        self.gflt.mod_speed = 0.0;
        self.gflt.cutoff8 = (self.params.g(FILTER_CUTOFF).i32() & 0xFF) as f64;
    }

    fn params_changed(&mut self) {
        for c in 0..NUM_CHIPS {
            self.update_filter(c);
            self.refresh_freqs(c);
        }
    }

    fn update_filter(&mut self, vi: usize) {
        let p = &self.params;
        if p.g(FILTER_ON).truthy() {
            // A preset with a filter table hands it the cutoff (GT2 semantics).
            let mut c8 = if self.table_enabled && self.start_filter > 0.0 { self.gflt.cutoff8 } else { p.g(FILTER_CUTOFF).num() };
            if p.g(FILTER_VEL_AMT).truthy() {
                c8 += p.g(FILTER_VEL_AMT).num() * 255.0 * self.voices[vi].velocity / 127.0;
            }
            if p.g(FILTER_ENV_AMT).truthy() {
                c8 += p.g(FILTER_ENV_AMT).num() * self.flt_envs[vi].level;
            }
            // 8-bit cutoff → 11-bit register.
            let cutoff = to_i32(js_round(js_max(0.0, js_min(255.0, c8)) * 0x7FF as f64 / 255.0));
            // _pokeFilter: route only the channels that sound (a silent one adds only DC).
            let route = 0x01 | (if p.g(LAYER_ON).truthy() { 0x02 } else { 0 }) | (if p.g(OSC2_ON).truthy() { 0x04 } else { 0 });
            let r17 = ((p.g(FILTER_RESO).i32() & 0x0F) << 4) | route;
            let r18 = (p.g(FILTER_MODE).i32() & 0x70) | (p.g(MASTER_VOLUME).i32() & 0x0F);
            self.w(vi, 0x15, cutoff & 0x07);
            self.w(vi, 0x16, (cutoff >> 3) & 0xFF);
            self.w(vi, 0x17, r17);
            self.w(vi, 0x18, r18);
        } else {
            let r18 = p.g(MASTER_VOLUME).i32() & 0x0F;
            self.w(vi, 0x17, 0x00);
            self.w(vi, 0x18, r18);
        }
    }

    // ─── GT2 table execution (50 Hz) ───────────────────────────────────────

    fn execute_wavetable(&mut self, vi: usize) {
        {
            let t = &self.voices[vi].tbl;
            if !t.wave_active || t.wave_ptr == 0.0 {
                return;
            }
        }
        for _ in 0..16 {
            let pos = self.voices[vi].tbl.wave_ptr - 1.0;
            if pos < 0.0 || pos >= 255.0 {
                self.voices[vi].tbl.wave_active = false;
                return;
            }
            let left = self.ltable[0].at(pos);
            let right = self.rtable[0].at(pos);
            if left <= 15.0 {
                // Delay
                let t = &mut self.voices[vi].tbl;
                if t.wavetime < left {
                    t.wavetime += 1.0;
                    return;
                }
                t.wavetime = 0.0;
                t.wave_ptr += 1.0;
                Self::table_note(t, right);
                self.handle_wave_jump(vi);
                return;
            } else if left < 224.0 {
                // Waveform (0x10-0xDF), written straight to the control register.
                self.poke(vi, 0, 0x04, to_i32(left));
                let t = &mut self.voices[vi].tbl;
                t.wavetime = 0.0;
                Self::table_note(t, right);
                t.wave_ptr += 1.0;
                self.handle_wave_jump(vi);
                return;
            } else if (224.0..=239.0).contains(&left) {
                // Gate-off waveform
                self.poke(vi, 0, 0x04, to_i32(left) & 0x0F);
                self.voices[vi].tbl.wave_ptr += 1.0;
                self.handle_wave_jump(vi);
                return;
            } else if left == 255.0 {
                let t = &mut self.voices[vi].tbl;
                if right == 0.0 {
                    t.wave_active = false;
                    return;
                }
                t.wave_ptr = right;
                t.wavetime = 0.0;
                continue;
            } else {
                self.voices[vi].tbl.wave_ptr += 1.0;
                self.handle_wave_jump(vi);
                return;
            }
        }
    }

    /// GT2 wavetable note column: 00-5F up, 60-7F down (-32..-1), 80 keep,
    /// 81-DF absolute.
    fn table_note(t: &mut TblState, right: f64) {
        if right == 128.0 {
            return;
        }
        if right < 128.0 {
            t.abs_note = -1.0;
            t.table_note = if right <= 95.0 { right } else { right - 128.0 };
        } else {
            t.abs_note = ((to_i32(right) & 0x7F) + 12) as f64;
            t.table_note = 0.0;
        }
    }

    fn handle_wave_jump(&mut self, vi: usize) {
        let t = &mut self.voices[vi].tbl;
        let pos = t.wave_ptr - 1.0;
        if pos < 0.0 || pos >= 255.0 {
            return;
        }
        if self.ltable[0].at(pos) == 255.0 {
            let target = self.rtable[0].at(pos);
            if target == 0.0 {
                t.wave_active = false;
            } else {
                t.wave_ptr = target;
                t.wavetime = 0.0;
            }
        }
    }

    /// GT2 gplay.c PULSEEXEC.
    fn execute_pulsetable(&mut self, vi: usize) {
        let at = |ptr: f64| if (1.0..=255.0).contains(&ptr) { ptr - 1.0 } else { -1.0 };
        let (l, r) = (&self.ltable[1], &self.rtable[1]);
        let t = &mut self.voices[vi].tbl;
        if !t.pulse_active || t.pulse_ptr == 0.0 {
            return;
        }
        let mut pos = at(t.pulse_ptr);
        if pos < 0.0 {
            t.pulse_active = false;
            return;
        }
        if l.at(pos) == 255.0 {
            t.pulse_ptr = r.at(pos);
            pos = at(t.pulse_ptr);
            if pos < 0.0 {
                t.pulse_active = false;
                return;
            }
        }
        if !truthy_num(t.pulsetime) {
            let left = l.at(pos);
            if left >= 128.0 {
                // Set pulse (no modulation this frame)
                t.table_pulse = (((to_i32(left) & 0x0F) << 8) | to_i32(r.at(pos))) as f64;
                t.pulse_ptr += 1.0;
            } else {
                t.pulsetime = left;
            }
        }
        if truthy_num(t.pulsetime) {
            let speed = r.at(pos);
            t.table_pulse = (to_i32(t.table_pulse + (if speed < 128.0 { speed } else { speed - 256.0 })) & 0xFFF) as f64;
            t.pulsetime -= 1.0;
            if t.pulsetime == 0.0 {
                t.pulse_ptr += 1.0;
            }
        }
        let tp = t.table_pulse;
        self.set_pulse(vi, 0, tp);
    }

    fn execute_filter_table(&mut self) {
        let g = &mut self.gflt;
        if g.ptr == 0.0 {
            return;
        }
        if g.mod_ticks > 0.0 {
            g.mod_ticks -= 1.0;
            g.cutoff8 = js_max(0.0, js_min(255.0, g.cutoff8 + g.mod_speed));
            return;
        }
        for _ in 0..10 {
            let pos = g.ptr - 1.0;
            if pos < 0.0 || pos >= 255.0 {
                g.ptr = 0.0;
                return;
            }
            let left = self.ltable[2].at(pos);
            let right = self.rtable[2].at(pos);
            if left == 0.0 {
                g.cutoff8 = right;
                g.ptr += 1.0;
                return;
            } else if (1.0..=127.0).contains(&left) {
                g.mod_ticks = left;
                g.mod_speed = if to_i32(right) & 0x80 != 0 { right - 256.0 } else { right };
                g.ptr += 1.0;
                return;
            } else if (128.0..=254.0).contains(&left) {
                // Filter type/resonance, for all chips.
                let ty = to_i32(left) & 0x70;
                let reso = (to_i32(right) >> 4) & 0x0F;
                self.params.0[FILTER_MODE] = JsVal::Num(ty as f64);
                self.params.0[FILTER_RESO] = JsVal::Num(reso as f64);
                self.params.0[FILTER_ON] = JsVal::Bool(true);
                g.ptr += 1.0;
                return;
            } else if left == 255.0 {
                if right == 0.0 {
                    g.ptr = 0.0;
                    return;
                }
                g.ptr = right;
                continue;
            } else {
                g.ptr += 1.0;
                return;
            }
        }
    }

    // ─── Per-voice 50 Hz frame ─────────────────────────────────────────────

    fn voice_tick(&mut self, i: usize) {
        // Delayed layer gate (flam / echo blip).
        if self.voices[i].active && self.voices[i].layer_pending > 0 {
            self.voices[i].layer_pending -= 1;
            if self.voices[i].layer_pending == 0 {
                let c = self.voices[i].layer_ctrl;
                self.gate_on(i, 1, c);
            }
        }
        if self.voices[i].active && self.table_enabled {
            self.execute_wavetable(i);
            self.execute_pulsetable(i);
        }

        let p = &self.params;
        let v = &mut self.voices[i];
        // Osc2 pitch sweep (simple decay). `decayRates[Math.min(15, speed)]`
        // is undefined (NaN) for a fractional or negative speed.
        if v.sweep > 0.0 && (p.g(OSC2_ON).truthy() || p.g(HARD_SYNC).truthy() || p.g(RING_MOD).truthy()) {
            let rate = match index(js_min(15.0, p.g(OSC2_SWEEP_SPEED).num()), 16) {
                Some(k) => SWEEP_DECAY_RATES[k],
                None => f64::NAN,
            };
            v.sweep = js_max(0.0, v.sweep - rate);
        }
        // Portamento.
        if truthy_num(v.glide) {
            v.glide = if v.glide > 0.0 { js_max(0.0, v.glide - v.glide_step) } else { js_min(0.0, v.glide + v.glide_step) };
        }

        // Filter envelope (frame-rate ADSR on the cutoff), in the SID's own times.
        let fe = &mut self.flt_envs[i];
        if fe.stage != 0 {
            let flt_ad = p.g(FLT_AD).i32();
            let flt_sr = p.g(FLT_SR).i32();
            let a_nib = ((flt_ad >> 4) & 0xF) as usize;
            let d_nib = (flt_ad & 0xF) as usize;
            let s_level = (((flt_sr >> 4) & 0xF) * 17) as f64;
            let r_nib = (flt_sr & 0xF) as usize;
            let step = |ms: f64| js_min(255.0, 255.0 * 20.0 / ms);
            match fe.stage {
                1 => {
                    fe.level += step(SID_ATTACK_MS[a_nib]);
                    if fe.level >= 255.0 {
                        fe.level = 255.0;
                        fe.stage = 2;
                    }
                }
                2 => {
                    fe.level -= step(SID_DECAY_MS[d_nib]);
                    if fe.level <= s_level {
                        fe.level = s_level;
                        fe.stage = 3;
                    }
                }
                3 => fe.level = s_level,
                4 => {
                    fe.level -= step(SID_DECAY_MS[r_nib]);
                    if fe.level <= 0.0 {
                        fe.level = 0.0;
                        fe.stage = 0;
                    }
                }
                _ => {}
            }
            fe.level = js_max(0.0, js_min(255.0, fe.level));
        }

        self.refresh_freqs(i);
        self.update_filter(i);
    }
}

/// `msg.voice` as an index into `this.voices` that passes `vi < NUM_CHIPS`.
/// (A numeric string would index the JS arrays too; the hosts never send one.)
fn voice_index(msg: &Value) -> Option<usize> {
    match msg.get("voice") {
        Value::Num(n) => index(*n, NUM_VOICES),
        _ => None,
    }
}

impl Engine for SidSynth {
    fn new(sr: f64) -> Self {
        let curves = F0Curves::new();
        let mut sids = Vec::with_capacity(NUM_CHIPS);
        for _ in 0..NUM_CHIPS {
            let mut sid = Chip::new(sr, &curves);
            // Max volume, no filter type, open cutoff.
            sid.poke(0x18, 0x0F);
            sid.poke(0x15, 0x00);
            sid.poke(0x16, 0xFF);
            sids.push(sid);
        }
        // reSID powers up with every register at 0.
        let mut r = [0i16; 32];
        r[0x18] = 0x0F;
        r[0x15] = 0x00;
        r[0x16] = 0xFF;
        SidSynth {
            sr,
            curves,
            sids,
            regs: [r; NUM_CHIPS],
            mix: vec![0.0; host::MAX_FRAMES],
            chip_buf: vec![0.0; host::MAX_FRAMES],
            idle: [0; NUM_CHIPS],
            hold: [0.0; NUM_CHIPS],
            voices: [VoiceState::new(); NUM_VOICES],
            params: Params(default_params()),
            last_note: JsVal::Null,
            table_enabled: false,
            ltable: [Table::zeros(255); 3],
            rtable: [Table::zeros(255); 3],
            start_wave: 0.0,
            start_pulse: 0.0,
            start_filter: 0.0,
            gflt: GFilter { ptr: 0.0, mod_ticks: 0.0, mod_speed: 0.0, cutoff8: 255.0 },
            flt_envs: [FltEnv { level: 0.0, stage: 0 }; NUM_VOICES],
            tick_counter: 0.0,
            samples_per_tick: sr / 50.0,
            dc_x: 0.0,
            dc_y: 0.0,
            dc_r: (-2.0 * std::f64::consts::PI * 15.0 / sr).exp(),
            dc_primed: false,
            droop: [0.0, 0.0],
            ramp_len: js_round(sr * 0.05),
            warmup: js_round(sr * 0.15),
        }
    }

    fn message(&mut self, msg: &Value, _out: &mut Outbox) {
        match msg.get("type").str_or("") {
            "noteOn" => {
                if let Some(vi) = voice_index(msg) {
                    self.note_on(vi, msg);
                }
            }
            "noteOff" => {
                if let Some(vi) = voice_index(msg) {
                    self.note_off(vi);
                }
            }
            "param" => {
                // `this.params[param] = value` (an absent `param` is the key "undefined").
                if let Some(name) = msg.get("param").as_str() {
                    self.params.set(name, JsVal::field(msg, "value"));
                }
                self.params_changed();
            }
            "preset" => {
                let params = msg.get("params");
                if params.truthy() {
                    // Object.assign({}, DEFAULT_PARAMS, msg.params, keep): a preset
                    // replaces the patch, so a previous preset's layer keys go.
                    let mut np = Params(default_params());
                    for (k, v) in params.fields() {
                        np.set(k, JsVal::from_value(v));
                    }
                    np.0[PERF_START..PERF_END].copy_from_slice(&self.params.0[PERF_START..PERF_END]);
                    self.params = np;
                    self.reset_filter_table();
                    self.params_changed();
                }
            }
            "tableData" => {
                if let Value::Num(t) = msg.get("tableType") {
                    if let Some(t) = index(*t, 3) {
                        // ltable is replaced before rtable's constructor can throw.
                        if let Some(l) = Table::from_value(msg.get("ltable")) {
                            self.ltable[t] = l;
                            if let Some(r) = Table::from_value(msg.get("rtable")) {
                                self.rtable[t] = r;
                            }
                        }
                    }
                }
            }
            "tableEnabled" => {
                self.table_enabled = msg.get("value").truthy();
                self.params_changed();
            }
            "tableStartPtrs" => {
                // Object.assign(this.tableStartPtrs, msg.ptrs). Each pointer is only
                // used after a `> 0` test, through arithmetic, so ToNumber is exact.
                let ptrs = msg.get("ptrs");
                if ptrs.is_obj() {
                    if ptrs.has("wave") {
                        self.start_wave = JsVal::from_value(ptrs.get("wave")).num();
                    }
                    if ptrs.has("pulse") {
                        self.start_pulse = JsVal::from_value(ptrs.get("pulse")).num();
                    }
                    if ptrs.has("filter") {
                        self.start_filter = JsVal::from_value(ptrs.get("filter")).num();
                    }
                }
                self.reset_filter_table();
                self.params_changed();
            }
            "chipModel" => {
                let model = if matches!(msg.get("value"), Value::Num(n) if *n == 8580.0) { MOS8580 } else { MOS6581 };
                for c in self.sids.iter_mut() {
                    c.set_chip_model(model, &self.curves);
                }
            }
            _ => {}
        }
    }

    fn process(&mut self, out_l: &mut [f32], out_r: &mut [f32], _ctx: &Ctx, _out: &mut Outbox) {
        let block = out_l.len();
        if block == 0 {
            return;
        }
        let bs = block as f64;

        // Global 50 Hz frame: the (shared) filter table.
        self.tick_counter += bs;
        while self.tick_counter >= self.samples_per_tick {
            self.tick_counter -= self.samples_per_tick;
            if self.table_enabled && self.gflt.ptr > 0.0 {
                self.execute_filter_table();
                for c in 0..NUM_CHIPS {
                    self.update_filter(c);
                }
            }
        }
        // Per-voice frames, phase-locked to each voice's note-on.
        for i in 0..NUM_VOICES {
            self.voices[i].tick += bs;
            while self.voices[i].tick >= self.samples_per_tick {
                self.voices[i].tick -= self.samples_per_tick;
                self.voice_tick(i);
            }
        }
        // Vibrato per block (~375 Hz): at 50 Hz a 5.7 Hz vibrato is a staircase.
        let vib_depth = self.params.g(VIB_DEPTH).num();
        if vib_depth > 0.0 {
            let w = 2.0 * std::f64::consts::PI * self.params.g(VIB_RATE).or0();
            let depth = vib_depth / 100.0;
            let delay = self.params.g(VIB_DELAY).or0();
            for i in 0..NUM_VOICES {
                if !self.voices[i].played {
                    continue;
                }
                self.voices[i].age += bs;
                let t = self.voices[i].age / self.sr - delay;
                let vib = if t > 0.0 { depth * (w * t).sin() } else { 0.0 };
                if vib != self.voices[i].vib {
                    self.voices[i].vib = vib;
                    self.refresh_freqs(i);
                }
            }
        } else {
            // Depth turned to 0 mid-note: drop the offset rather than freeze it.
            for i in 0..NUM_VOICES {
                if self.voices[i].vib != 0.0 {
                    self.voices[i].vib = 0.0;
                    self.refresh_freqs(i);
                }
            }
        }

        // The three chips at full gain, summed into a Float32Array. Idle chips
        // (envelopes at zero for IDLE_SAMPLES) hold their last sample.
        let mix = &mut self.mix[..block];
        let buf = &mut self.chip_buf[..block];
        mix.fill(0.0);
        for c in 0..NUM_CHIPS {
            if self.idle[c] >= IDLE_SAMPLES {
                let h = self.hold[c] as f64;
                for m in mix.iter_mut() {
                    *m = (*m as f64 + h) as f32;
                }
                continue;
            }
            self.sids[c].generate_into_buffer(buf);
            for s in 0..block {
                mix[s] = (mix[s] as f64 + buf[s]) as f32;
            }
            self.hold[c] = buf[block - 1] as f32;
            let vs = &self.sids[c].voice;
            let silent = !self.voices[c].active
                && vs[0].envelope.envelope_counter == 0
                && vs[1].envelope.envelope_counter == 0
                && vs[2].envelope.envelope_counter == 0;
            self.idle[c] = if silent { self.idle[c].wrapping_add(block as i32) } else { 0 };
        }

        // Droop shelf (gives back SAMPLE_AVERAGE's top-octave roll-off), DC
        // blocker (~15 Hz, the C64's coupling cap), tanh, warm-up mute.
        let a = 0.14;
        if !self.dc_primed {
            // The power-on DC level enters as "always was", not as a step.
            self.dc_x = mix[0] as f64;
            self.droop[0] = mix[0] as f64;
            self.droop[1] = mix[0] as f64;
            self.dc_primed = true;
        }
        let r = self.dc_r;
        let ramp = self.ramp_len;
        for s in 0..block {
            let xin = mix[s] as f64;
            let x = (1.0 + 2.0 * a) * self.droop[1] - a * (self.droop[0] + xin);
            self.droop[0] = self.droop[1];
            self.droop[1] = xin;
            let y = x - self.dc_x + r * self.dc_y;
            self.dc_x = x;
            self.dc_y = y;
            let mut v = (y * 1.4).tanh();
            if self.warmup > 0.0 {
                self.warmup -= 1.0;
                let wgt = if self.warmup > ramp { 0.0 } else { 1.0 - self.warmup / ramp };
                v *= wgt;
            }
            out_l[s] = v as f32;
            out_r[s] = v as f32;
        }
    }
}

export_engine!(SidSynth);
