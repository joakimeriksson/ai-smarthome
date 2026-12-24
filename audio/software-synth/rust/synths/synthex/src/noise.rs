//! Port of `synthex/packages/engine/src/dsp/noise.ts`.
//!
//! White noise. xorshift32 — fast, deterministic across worklet instances
//! when seeded distinctly per voice (avoids correlated noise across voices).
//! The generator is the TS's own, ported bit-exactly; only the default seed
//! comes from `Math.random()` (here [`host::random`]).

use crate::js;

pub struct WhiteNoise {
    state: i32,
}

impl WhiteNoise {
    /// `new WhiteNoise(seed)`: `seed === 0 ? 1 : seed | 0`.
    pub fn new(seed: i32) -> Self {
        WhiteNoise { state: if seed == 0 { 1 } else { seed } }
    }

    /// `new WhiteNoise()`: the default seed `(Math.random() * 0xffffffff) | 0 || 1`.
    pub fn new_random() -> Self {
        let s = js::to_int32(host::random() * 4_294_967_295.0);
        Self::new(if s == 0 { 1 } else { s })
    }

    #[inline]
    pub fn next(&mut self) -> f64 {
        js::xorshift32(&mut self.state)
    }
}

/// Pink noise via Voss-McCartney algorithm. Uses 16 octave-bands with the
/// lowest band updated every sample and progressively higher bands updated
/// less often. Output is divided by 16 to keep amplitude near unity.
/// (The bands are a Float32Array in the TS, so they are stored as f32.)
pub struct PinkNoise {
    white: WhiteNoise,
    bands: [f32; 16],
    counter: i32,
}

impl PinkNoise {
    pub fn new(seed: i32) -> Self {
        let mut white = WhiteNoise::new(seed);
        let mut bands = [0f32; 16];
        for b in bands.iter_mut() {
            *b = white.next() as f32;
        }
        PinkNoise { white, bands, counter: 1 }
    }

    #[inline]
    pub fn next(&mut self) -> f64 {
        // Pick which band to update this sample by counting trailing zeros
        // of the running counter (Voss-McCartney trick).
        let mut bit = 0usize;
        let mut c = self.counter as u32;
        while (c & 1) == 0 && bit < 15 {
            c >>= 1;
            bit += 1;
        }
        self.bands[bit & 15] = self.white.next() as f32; // bit <= 15: no bounds check
        self.counter = self.counter.wrapping_add(1);
        let mut sum = 0.0f64;
        for b in self.bands.iter() {
            sum += *b as f64;
        }
        sum * (1.0 / 8.0)
    }
}
