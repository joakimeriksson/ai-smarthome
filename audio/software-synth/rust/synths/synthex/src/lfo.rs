//! Port of `synthex/packages/engine/src/dsp/lfo.ts`.
//!
//! Low-frequency oscillator. Shapes per PLAN.md §4 (LfoShape):
//!   tri — symmetric triangle in [-1, 1]
//!   square — bipolar square ±1
//!   sample-hold — random level, held for one period
//!   random — smoothed random walk (slewed S&H, less stepped than 'sample-hold')
//!   ramp / ramp-down — rising and falling sawtooth (Synthex LFO1 shapes 3 and 2)
//!
//! Optional `delay` ramps the output amplitude in over `delay` seconds after
//! the last trigger() or sync() — like the original's LFO delay knob.
//!
//! The Synthex has one LFO per layer (board 5850), not one per voice, and it
//! never stops: `advance` carries a silent voice's copy along, so that every
//! voice of a layer, stepped or advanced by the same number of samples, holds
//! the same phase. `sync` is that board's SYNC strobe (see VoiceCore::sync_lfo).
//!
//! The random levels come from the LFO's own xorshift32 (seed 0x9e3779b1),
//! not from Math.random, so it is ported bit-exactly.

use crate::js;
use crate::patch::LfoShape;

pub struct Lfo {
    sr: f64,
    phase: f64,
    sh_value: f64,
    next_sh_value: f64,
    smoothed: f64,
    elapsed: f64, // seconds since noteOn (used for delay ramp)
    rng: i32,
}

impl Lfo {
    pub fn new(sr: f64) -> Self {
        Lfo { sr, phase: 0.0, sh_value: 0.0, next_sh_value: 0.0, smoothed: 0.0, elapsed: 0.0, rng: 0x9e37_79b1u32 as i32 }
    }

    // Reset on noteOn when sync=true (key sync). Free-running otherwise.
    pub fn trigger(&mut self) {
        self.phase = 0.0;
        self.elapsed = 0.0;
        self.sh_value = self.next_rand();
        self.next_sh_value = self.next_rand();
    }

    /// The LFO board's SYNC strobe: the delay ramp starts again and the oscillator restarts. Its core is a
    /// falling ramp (a capacitor charged to +5 V and discharged by the rate's current), reset to the top; the
    /// triangle is that ramp folded at its middle, and for it the strobe instead sets the capacitor to a
    /// quarter of its swing (the 3.3K / 1K divider on 4066 2G), the triangle's own middle.
    pub fn sync(&mut self, shape: LfoShape) {
        self.phase = if shape == LfoShape::Tri { 0.75 } else { 0.0 };
        self.elapsed = 0.0;
        self.smoothed = Self::raw(shape, self.phase, self.sh_value, self.next_sh_value);
    }

    /// `n` samples pass without output (a silent voice): the same phase and delay ramp as `n` steps.
    pub fn advance(&mut self, rate_hz: f64, shape: LfoShape, delay_sec: f64, n: usize) {
        if n == 0 {
            return;
        }
        let dt = rate_hz / self.sr;
        let last = self.phase + (n as f64 - 1.0) * dt; // where the last of the n steps read the waveform
        let end = last + dt;
        let wraps = end.floor();
        let mut k = js::min(wraps, 2.0);
        while k > 0.0 {
            self.sh_value = self.next_sh_value;
            self.next_sh_value = self.next_rand();
            k -= 1.0;
        }
        self.smoothed = Self::raw(shape, last - last.floor(), self.sh_value, self.next_sh_value);
        self.phase = end - wraps;
        if delay_sec > 0.0 {
            self.elapsed += n as f64 / self.sr;
        }
    }

    #[inline]
    fn raw(shape: LfoShape, phase: f64, sh: f64, next_sh: f64) -> f64 {
        match shape {
            LfoShape::Tri => {
                if phase < 0.5 {
                    phase * 4.0 - 1.0
                } else {
                    3.0 - phase * 4.0
                }
            }
            LfoShape::Square => {
                if phase < 0.5 {
                    1.0
                } else {
                    -1.0
                }
            }
            LfoShape::SampleHold => sh,
            LfoShape::Random => sh + (next_sh - sh) * phase,
            // Saw rising over the period, mapped to [-1, +1]
            LfoShape::Ramp => phase * 2.0 - 1.0,
            // Falling ramp (the Synthex LFO's second shape): 1 → -1 over the period
            LfoShape::RampDown => 1.0 - phase * 2.0,
            // Unipolar square: 0 or 1, then mapped to [-1, +1]
            LfoShape::SquareUni => (if phase < 0.5 { 1.0 } else { 0.0 }) * 2.0 - 1.0,
            LfoShape::Other => 0.0,
        }
    }

    #[inline]
    fn next_rand(&mut self) -> f64 {
        js::xorshift32(&mut self.rng)
    }

    // Returns next sample in [-1, 1], scaled by the delay envelope.
    #[inline]
    pub fn step(&mut self, rate_hz: f64, shape: LfoShape, delay_sec: f64) -> f64 {
        let dt = rate_hz / self.sr;
        let raw = Self::raw(shape, self.phase, self.sh_value, self.next_sh_value);
        // Smooth a touch (one-pole, cheap) so square-wave LFO doesn't click hard
        // when routed to pitch / amp; preserves character at audio mod rates.
        self.smoothed += 0.5 * (raw - self.smoothed);

        self.phase += dt;
        if self.phase >= 1.0 {
            self.phase -= 1.0;
            self.sh_value = self.next_sh_value;
            self.next_sh_value = self.next_rand();
        }

        // Delay ramp
        let mut amp = 1.0;
        if delay_sec > 0.0 {
            self.elapsed += 1.0 / self.sr;
            if self.elapsed < delay_sec {
                amp = self.elapsed / delay_sec;
            }
        }
        self.smoothed * amp
    }
}
