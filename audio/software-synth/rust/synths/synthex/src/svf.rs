//! Port of `synthex/packages/engine/src/dsp/svf.ts` and `filter.ts`.
//!
//! Zero-Delay-Feedback State-Variable Filter (Vadim Zavalishin TPT topology).
//! Single instance gives LP/BP/HP simultaneously at 12 dB/oct.
//! Cascade two for 24 dB/oct LP. The Synthex's 6 dB BP is just the BP output
//! without resonance (or simply Q=0.5 with reduced gain).
//!
//! Multi-mode filter with Synthex's five tap configurations:
//!   lp24 — two cascaded SVFs, LP outputs (24 dB/oct)
//!   lp12 — single SVF, LP output
//!   bp12 — single SVF, BP output (with Q-normalized gain)
//!   bp6  — single SVF, BP output, gentle Q (6 dB/oct character)
//!   hp12 — single SVF, HP output
//!
//! Cutoff is supplied in Hz; resonance is mapped to Q on the call site.

use crate::js;
use crate::patch::FilterMode;
use std::f64::consts::PI;

#[derive(Clone, Copy, Debug)]
pub struct SvfCoeffs {
    pub g: f64,
    pub two_r_plus_g: f64,
    pub denom: f64,
}

pub fn svf_coeffs(cutoff_hz: f64, sample_rate: f64, q: f64) -> SvfCoeffs {
    let fc = js::min(js::max(cutoff_hz, 20.0), sample_rate * 0.45);
    let g = (PI * fc / sample_rate).tan();
    let r = 1.0 / (2.0 * q);
    SvfCoeffs { g, two_r_plus_g: 2.0 * r + g, denom: 1.0 + 2.0 * r * g + g * g }
}

#[derive(Default)]
pub struct ZdfSvf {
    ic1: f64,
    ic2: f64,
}

impl ZdfSvf {
    /// Returns (lp, bp, hp).
    #[inline]
    pub fn step(&mut self, input: f64, c: &SvfCoeffs) -> (f64, f64, f64) {
        let hp = (input - c.two_r_plus_g * self.ic1 - self.ic2) / c.denom;
        let bp = c.g * hp + self.ic1;
        let lp = c.g * bp + self.ic2;
        self.ic1 = c.g * hp + bp;
        self.ic2 = c.g * bp + lp;
        (lp, bp, hp)
    }
}

#[derive(Default)]
pub struct MultiModeFilter {
    a: ZdfSvf,
    b: ZdfSvf, // Used only for lp24 cascade.
}

impl MultiModeFilter {
    // c is precomputed once per block. mode picks the tap and (for lp24) the
    // second cascade stage.
    #[inline]
    pub fn step(&mut self, input: f64, mode: FilterMode, c: &SvfCoeffs) -> f64 {
        let (lp, bp, hp) = self.a.step(input, c);
        match mode {
            FilterMode::Lp24 => self.b.step(lp, c).0,
            FilterMode::Lp12 => lp,
            FilterMode::Hp12 => hp,
            FilterMode::Bp12 => bp * 2.0, // BP loses ~6 dB at peak; compensate
            FilterMode::Bp6 => bp,
            // The TS switch falls off its end: `undefined`, NaN downstream.
            FilterMode::Other => f64::NAN,
        }
    }
}
