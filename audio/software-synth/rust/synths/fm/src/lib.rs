//! FM Synth: port of `js/fm-processor.js` (DX7-style 6 operators, 8
//! algorithms, 2x oversampling through a Kaiser decimator). The JS is the
//! reference; `tests/parity.mjs` renders both and requires them to agree.

use dsp::{js_clamp1, Envelope, FxChain, ENV_OFF, PI, TWO_PI};
use host::{export_engine, random, Ctx, Engine, Outbox, Value};

const NUM_VOICES: usize = 8;
const NUM_OPS: usize = 6;
const OVERSAMPLE: usize = 2;

fn bessel_i0(x: f64) -> f64 {
    let (mut s, mut t) = (1.0f64, 1.0f64);
    for k in 1..50 {
        t *= (x / (2.0 * k as f64)).powi(2);
        s += t;
        if t < 1e-12 * s {
            break;
        }
    }
    s
}

fn design_decimator(os: usize) -> Vec<f64> {
    let trans = 0.18 / os as f64;
    let atten = 80.0;
    let beta = 0.1102 * (atten - 8.7);
    let n = (((atten - 8.0) / (2.285 * 2.0 * PI * trans)).ceil() as i64 | 1) as usize;
    let fc = 0.5 / os as f64;
    let mid = (n as f64 - 1.0) / 2.0;
    let i0b = bessel_i0(beta);
    let mut taps = vec![0.0f64; n];
    let mut sum = 0.0;
    for i in 0..n {
        let x = i as f64 - mid;
        let r = x / mid;
        let sinc = if x == 0.0 { 2.0 * fc } else { (2.0 * PI * fc * x).sin() / (PI * x) };
        taps[i] = sinc * bessel_i0(beta * (0.0f64).max(1.0 - r * r).sqrt()) / i0b;
        sum += taps[i];
    }
    for t in taps.iter_mut() {
        *t /= sum;
    }
    taps
}

/// mod[op] = operators modulating `op`; carriers = ops summed to the output.
struct Algo {
    modulators: [&'static [usize]; NUM_OPS],
    carriers: &'static [usize],
}

const ALGORITHMS: [Algo; 8] = [
    Algo { modulators: [&[1], &[2], &[3], &[4], &[5], &[]], carriers: &[0] },
    Algo { modulators: [&[1, 2], &[], &[3], &[4], &[5], &[]], carriers: &[0] },
    Algo { modulators: [&[1], &[2, 4], &[3], &[], &[5], &[]], carriers: &[0] },
    Algo { modulators: [&[], &[2], &[], &[4], &[5], &[]], carriers: &[0, 1, 3] },
    Algo { modulators: [&[], &[], &[3], &[], &[5], &[]], carriers: &[0, 1, 2, 4] },
    Algo { modulators: [&[], &[5], &[5], &[5], &[5], &[]], carriers: &[0, 1, 2, 3, 4] },
    Algo { modulators: [&[1], &[], &[3], &[], &[5], &[]], carriers: &[0, 2, 4] },
    Algo { modulators: [&[], &[], &[], &[], &[], &[]], carriers: &[0, 1, 2, 3, 4, 5] },
];

struct Lfo {
    sr: f64,
    phase: f64,
    rate: f64,
    waveform: f64,
    value: f64,
    sh: f64,
    prev: f64,
}

impl Lfo {
    fn new(sr: f64) -> Self {
        Lfo { sr, phase: 0.0, rate: 4.0, waveform: 0.0, value: 0.0, sh: 0.0, prev: 0.0 }
    }
    #[inline]
    fn process(&mut self) -> f64 {
        self.prev = self.phase;
        self.phase += self.rate / self.sr;
        if self.phase >= 1.0 {
            self.phase -= 1.0;
        }
        // `switch` with strict equality: a non-integer waveform keeps the last value.
        let w = self.waveform;
        if w == 0.0 {
            self.value = (TWO_PI * self.phase).sin();
        } else if w == 1.0 {
            self.value = if self.phase < 0.5 { 4.0 * self.phase - 1.0 } else { 3.0 - 4.0 * self.phase };
        } else if w == 2.0 {
            self.value = if self.phase < 0.5 { 1.0 } else { -1.0 };
        } else if w == 3.0 {
            if self.phase < self.prev {
                self.sh = random() * 2.0 - 1.0;
            }
            self.value = self.sh;
        }
        self.value
    }
}

/// One operator's patch fields. A field a preset's op object omits is
/// `undefined` in the JS, i.e. NaN in arithmetic; `on` uses truthiness.
#[derive(Clone, Copy)]
struct Op {
    on: bool,
    ratio: f64,
    fine: f64,
    level: f64,
    attack: f64,
    decay: f64,
    sustain: f64,
    release: f64,
    vel_sens: f64,
}

impl Op {
    fn default_op() -> Self {
        Op { on: true, ratio: 1.0, fine: 1.0, level: 0.9, attack: 0.03045, decay: 2.072, sustain: 0.7, release: 2.072, vel_sens: 0.7 }
    }
    fn from_value(v: &Value) -> Self {
        let n = |k: &str| {
            let f = v.get(k);
            if f.is_null() {
                f64::NAN
            } else {
                f.num()
            }
        };
        Op {
            on: v.get("on").truthy(),
            ratio: n("ratio"),
            fine: n("fine"),
            level: n("level"),
            attack: n("attack"),
            decay: n("decay"),
            sustain: n("sustain"),
            release: n("release"),
            vel_sens: n("velSens"),
        }
    }
    fn set(&mut self, field: &str, v: &Value) {
        match field {
            "on" => self.on = v.truthy(),
            "ratio" => self.ratio = v.num(),
            "fine" => self.fine = v.num(),
            "level" => self.level = v.num(),
            "attack" => self.attack = v.num(),
            "decay" => self.decay = v.num(),
            "sustain" => self.sustain = v.num(),
            "release" => self.release = v.num(),
            "velSens" => self.vel_sens = v.num(),
            _ => {}
        }
    }
}

struct Params {
    algorithm: f64,
    feedback: f64,
    ops: [Op; NUM_OPS],
    lfo_rate: f64,
    lfo_waveform: f64,
    lfo_pitch_depth: f64,
    lfo_amp_depth: f64,
    master_volume: f64,
    pitch_bend: f64,
    pitch_bend_range: f64,
}

impl Params {
    fn set(&mut self, key: &str, v: &Value) {
        match key {
            "algorithm" => self.algorithm = v.num(),
            "feedback" => self.feedback = v.num(),
            "lfoRate" => self.lfo_rate = v.num(),
            "lfoWaveform" => self.lfo_waveform = v.num(),
            "lfoPitchDepth" => self.lfo_pitch_depth = v.num(),
            "lfoAmpDepth" => self.lfo_amp_depth = v.num(),
            "masterVolume" => self.master_volume = v.num(),
            "pitchBend" => self.pitch_bend = v.num(),
            "pitchBendRange" => self.pitch_bend_range = v.num(),
            _ => {}
        }
    }
    fn algo(&self) -> &'static Algo {
        let a = self.algorithm;
        if a >= 0.0 && a < 8.0 && a == a.trunc() {
            &ALGORITHMS[a as usize]
        } else {
            &ALGORITHMS[0]
        }
    }
}

struct Voice {
    note: f64,
    velocity: f64,
    phases: [f64; NUM_OPS],
    outputs: [f64; NUM_OPS],
    prev_outputs: [f64; NUM_OPS],
    envs: Vec<Envelope>,
    lfo: Lfo,
    dt: [f64; NUM_OPS],
    amp: [f64; NUM_OPS],
    on: [bool; NUM_OPS],
}

impl Voice {
    fn new(sr: f64) -> Self {
        Voice {
            note: 0.0,
            velocity: 0.0,
            phases: [0.0; NUM_OPS],
            outputs: [0.0; NUM_OPS],
            prev_outputs: [0.0; NUM_OPS],
            envs: (0..NUM_OPS).map(|_| Envelope::new(sr)).collect(),
            lfo: Lfo::new(sr),
            dt: [0.0; NUM_OPS],
            amp: [0.0; NUM_OPS],
            on: [false; NUM_OPS],
        }
    }
    fn is_active(&self) -> bool {
        self.envs.iter().any(|e| e.is_active())
    }
    fn note_on(&mut self, note: f64, velocity: f64) {
        let sounding = self.is_active();
        self.note = note;
        self.velocity = velocity / 127.0;
        for i in 0..NUM_OPS {
            if !sounding {
                self.phases[i] = 0.0;
                self.outputs[i] = 0.0;
                self.prev_outputs[i] = 0.0;
            }
            self.envs[i].gate(true);
        }
        if !sounding {
            self.lfo.phase = 0.0;
        }
    }
    fn note_off(&mut self) {
        for e in self.envs.iter_mut() {
            e.gate(false);
        }
    }
}

pub struct FmSynth {
    sr: f64,
    voices: Vec<Voice>,
    params: Params,
    os_buf: Vec<f64>,
    dec_taps: Vec<f64>,
    dec_hist: Vec<f64>,
    dec_idx: usize,
    dc_r: f64,
    dc_x1: f64,
    dc_y1: f64,
    fx: FxChain,
}

impl FmSynth {
    fn process_voice(v: &mut Voice, p: &Params, os: &mut [f64], block: usize, sr: f64) {
        if !v.is_active() {
            return;
        }
        let algo = p.algo();
        let carriers = algo.carriers;
        let bend_mult = if p.pitch_bend != 0.0 { 2f64.powf(p.pitch_bend * p.pitch_bend_range / 12.0) } else { 1.0 };
        let base_freq = 440.0 * 2f64.powf((v.note - 69.0) / 12.0) * bend_mult;
        let output_scale = 0.2 / (PI * carriers.len() as f64);
        let internal_rate = sr * OVERSAMPLE as f64;
        let fb = p.feedback;
        for s in 0..block {
            v.lfo.rate = p.lfo_rate;
            v.lfo.waveform = p.lfo_waveform;
            let lfo_val = v.lfo.process();
            let pitch_mod = p.lfo_pitch_depth * lfo_val;
            let amp_mod = 1.0 + p.lfo_amp_depth * lfo_val;
            let freq_mult = if pitch_mod != 0.0 { 2f64.powf(pitch_mod / 12.0) } else { 1.0 };
            for i in 0..NUM_OPS {
                let op = &p.ops[i];
                v.on[i] = op.on;
                if !op.on {
                    continue;
                }
                v.dt[i] = base_freq * op.ratio * op.fine * freq_mult / internal_rate;
                let vel_scale = 1.0 - op.vel_sens * (1.0 - v.velocity);
                v.amp[i] = v.envs[i].process() * op.level * vel_scale * PI;
            }
            let gain = output_scale * amp_mod;
            let o = s * OVERSAMPLE;
            for k in 0..OVERSAMPLE {
                for i in (0..NUM_OPS).rev() {
                    if !v.on[i] {
                        v.outputs[i] = 0.0;
                        continue;
                    }
                    let mut mod_sum = 0.0;
                    for &m in algo.modulators[i] {
                        mod_sum += v.outputs[m];
                    }
                    if i == 5 && fb > 0.0 {
                        mod_sum += (v.outputs[5] + v.prev_outputs[5]) * 0.5 * fb;
                    }
                    let sample = (TWO_PI * v.phases[i] + mod_sum).sin();
                    v.prev_outputs[i] = v.outputs[i];
                    v.outputs[i] = sample * v.amp[i];
                    v.phases[i] += v.dt[i];
                    if v.phases[i] >= 1.0 {
                        v.phases[i] -= 1.0;
                    }
                }
                let mut mix = 0.0;
                for &c in carriers {
                    mix += v.outputs[c];
                }
                os[o + k] += mix * gain;
            }
        }
    }
}

impl Engine for FmSynth {
    fn new(sr: f64) -> Self {
        let dec_taps = design_decimator(OVERSAMPLE);
        let nt = dec_taps.len();
        FmSynth {
            sr,
            voices: (0..NUM_VOICES).map(|_| Voice::new(sr)).collect(),
            params: Params {
                algorithm: 0.0,
                feedback: 0.5,
                ops: [Op::default_op(); NUM_OPS],
                lfo_rate: 4.0,
                lfo_waveform: 0.0,
                lfo_pitch_depth: 0.0,
                lfo_amp_depth: 0.0,
                master_volume: 0.7,
                pitch_bend: 0.0,
                pitch_bend_range: 2.0,
            },
            os_buf: vec![0.0; host::MAX_FRAMES * OVERSAMPLE],
            dec_taps,
            dec_hist: vec![0.0; nt * 2],
            dec_idx: 0,
            dc_r: (-2.0 * PI * 5.0 / sr).exp(),
            dc_x1: 0.0,
            dc_y1: 0.0,
            fx: FxChain::new(sr),
        }
    }

    fn message(&mut self, msg: &Value, _out: &mut Outbox) {
        match msg.get("type").str_or("") {
            "noteOn" => {
                let vi = msg.get("voice").num();
                if !(vi >= 0.0 && (vi as usize) < NUM_VOICES && vi == vi.trunc()) {
                    return;
                }
                let v = &mut self.voices[vi as usize];
                v.note_on(msg.get("note").num(), msg.get("velocity").num());
                for i in 0..NUM_OPS {
                    let op = self.params.ops[i];
                    v.envs[i].set_params(op.attack, op.decay, op.sustain, op.release);
                    if !op.on {
                        v.envs[i].stage = ENV_OFF;
                        v.envs[i].level = 0.0;
                    }
                }
            }
            "noteOff" => {
                let vi = msg.get("voice").num();
                if vi >= 0.0 && (vi as usize) < NUM_VOICES && vi == vi.trunc() {
                    self.voices[vi as usize].note_off();
                }
            }
            "param" => {
                let param = msg.get("param").str_or("");
                let value = msg.get("value");
                if let Some(rest) = param.strip_prefix("op.") {
                    let mut parts = rest.split('.');
                    let idx = parts.next().and_then(|s| s.parse::<usize>().ok());
                    let field = parts.next().unwrap_or("");
                    if let Some(i) = idx {
                        if i < NUM_OPS {
                            self.params.ops[i].set(field, value);
                        }
                    }
                } else if !self.fx.set_param(param, value) {
                    self.params.set(param, value);
                }
            }
            "preset" => {
                let params = msg.get("params");
                if params.is_obj() {
                    let ops = params.get("ops");
                    if ops.truthy() {
                        // ops.map(op => ({...op})); slots past the array's end
                        // were `undefined` in the JS and would throw, so a short
                        // array leaves them as they were.
                        for (i, o) in ops.arr().iter().take(NUM_OPS).enumerate() {
                            self.params.ops[i] = Op::from_value(o);
                        }
                    }
                    // Object.assign(this.params, PATCH_DEFAULTS, rest)
                    self.params.lfo_rate = 4.0;
                    self.params.lfo_waveform = 0.0;
                    self.params.lfo_pitch_depth = 0.0;
                    self.params.lfo_amp_depth = 0.0;
                    for (k, v) in params.fields() {
                        if k != "ops" {
                            self.params.set(k, v);
                        }
                    }
                }
                let fx = msg.get("fx");
                if fx.truthy() {
                    self.fx.assign_preset(fx);
                }
            }
            _ => {}
        }
    }

    fn process(&mut self, out_l: &mut [f32], out_r: &mut [f32], _ctx: &Ctx, _out: &mut Outbox) {
        let block = out_l.len();
        let os = &mut self.os_buf[..block * OVERSAMPLE];
        os.fill(0.0);
        for v in self.voices.iter_mut() {
            Self::process_voice(v, &self.params, os, block, self.sr);
        }
        let vol = self.params.master_volume;
        let nt = self.dec_taps.len();
        let dc_r = self.dc_r;
        for s in 0..block {
            for k in 0..OVERSAMPLE {
                let x = os[s * OVERSAMPLE + k];
                self.dec_idx = if self.dec_idx == 0 { nt - 1 } else { self.dec_idx - 1 };
                self.dec_hist[self.dec_idx] = x;
                self.dec_hist[self.dec_idx + nt] = x;
            }
            let h = &self.dec_hist[self.dec_idx..self.dec_idx + nt];
            let mut y = 0.0;
            for t in 0..nt {
                y += h[t] * self.dec_taps[t];
            }
            let dc = y - self.dc_x1 + dc_r * self.dc_y1;
            self.dc_x1 = y;
            self.dc_y1 = dc;
            let (l, r) = self.fx.process(dc * vol, dc * vol);
            out_l[s] = js_clamp1(l) as f32;
            out_r[s] = js_clamp1(r) as f32;
        }
    }
}

export_engine!(FmSynth);
