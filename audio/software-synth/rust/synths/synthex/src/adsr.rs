//! Port of `synthex/packages/engine/src/dsp/adsr.ts`.
//!
//! ADSR envelope. State machine driven, sample-accurate transitions.
//! Attack and decay are linear ramps (the Synthex's envelope CVs ramp
//! linearly: its filter sweeps fall linearly in note space). The release is
//! exponential, as the hardware's amplitude falls linearly in dB after
//! note-off: `r` is the time to fall 20 dB (a tenth of the level at note-off),
//! and the stage ends at -80 dB. Measured on Per Kristian's recording of the
//! 40 ROM presets; see tools/synthex-rom/README.md.

use crate::js;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stage {
    Idle,
    Attack,
    Decay,
    Sustain,
    Release,
}

/// `AdsrParams`: seconds, seconds, 0..1 sustain level, seconds.
#[derive(Clone, Copy, Debug)]
pub struct AdsrParams {
    pub a: f64,
    pub d: f64,
    pub s: f64,
    pub r: f64,
}

const LN10: f64 = std::f64::consts::LN_10; // Math.log(10)
const RELEASE_FLOOR: f64 = 1e-4; // -80 dB: the release stage ends here

pub struct Adsr {
    sr: f64,
    pub stage: Stage,
    pub level: f64,
    // Per-sample multiplier for the release, cached per `r` value.
    release_mul: f64,
    release_for: f64,
}

impl Adsr {
    pub fn new(sr: f64) -> Self {
        Adsr { sr, stage: Stage::Idle, level: 0.0, release_mul: 0.0, release_for: -1.0 }
    }

    pub fn note_on(&mut self) {
        self.stage = Stage::Attack;
    }

    pub fn note_off(&mut self) {
        if self.stage == Stage::Idle {
            return;
        }
        self.stage = Stage::Release;
    }

    #[inline]
    pub fn step(&mut self, p: &AdsrParams) -> f64 {
        match self.stage {
            Stage::Idle => 0.0,
            Stage::Attack => {
                let inc = 1.0 / (js::max(p.a, 1e-4) * self.sr);
                self.level += inc;
                if self.level >= 1.0 {
                    self.level = 1.0;
                    self.stage = Stage::Decay;
                }
                self.level
            }
            Stage::Decay => {
                let inc = (1.0 - p.s) / (js::max(p.d, 1e-4) * self.sr);
                self.level -= inc;
                if self.level <= p.s {
                    self.level = p.s;
                    self.stage = Stage::Sustain;
                }
                self.level
            }
            Stage::Sustain => p.s,
            Stage::Release => {
                // `!==`: a NaN r recomputes every sample, as in the TS.
                if p.r != self.release_for {
                    // 20 dB (a factor 10) per `r` seconds
                    self.release_for = p.r;
                    self.release_mul = (-LN10 / (js::max(p.r, 1e-4) * self.sr)).exp();
                }
                self.level *= self.release_mul;
                if self.level <= RELEASE_FLOOR {
                    self.level = 0.0;
                    self.stage = Stage::Idle;
                }
                self.level
            }
        }
    }
}
