//! The few JavaScript `Math` semantics the TypeScript engine leans on that
//! Rust's float methods do not share: `Math.max` / `Math.min` propagate NaN
//! (Rust's `f64::max` returns the other operand) and order +0 above -0, and
//! `Math.round` rounds halves toward +infinity.

/// `Math.max(a, b)`.
#[inline]
pub fn max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a > b {
        a
    } else if b > a || (a == 0.0 && a.is_sign_negative()) {
        b // (equal: +0 wins over -0)
    } else {
        a
    }
}

/// `Math.min(a, b)`.
#[inline]
pub fn min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a < b {
        a
    } else if b < a || (a == 0.0 && a.is_sign_positive()) {
        b // (equal: -0 wins over +0)
    } else {
        a
    }
}

/// `Math.round(x)`: the nearest integer, halves toward +infinity.
#[inline]
pub fn round(x: f64) -> f64 {
    let f = x.floor();
    if x - f >= 0.5 {
        f + 1.0
    } else {
        f
    }
}

/// voice-core.ts `clamp`: `v < lo ? lo : v > hi ? hi : v` (NaN passes through).
#[inline]
pub fn clamp(v: f64, lo: f64, hi: f64) -> f64 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

/// xorshift32 as the TypeScript writes it on int32s: `x ^= x << 13; x ^= x >>> 17;
/// x ^= x << 5`, returned as `(x | 0) / 0x80000000`. Used by noise.ts and lfo.ts.
#[inline]
pub fn xorshift32(state: &mut i32) -> f64 {
    let mut x = *state as u32;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *state = x as i32;
    (x as i32) as f64 / 2_147_483_648.0
}

/// ECMAScript ToInt32 (`x | 0`).
#[inline]
pub fn to_int32(x: f64) -> i32 {
    if !x.is_finite() {
        return 0;
    }
    let t = x.trunc();
    let m = t.rem_euclid(4_294_967_296.0);
    (m as u64 as u32) as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn js_math() {
        assert!(max(f64::NAN, 1.0).is_nan());
        assert!(min(2.0, f64::NAN).is_nan());
        assert!(max(-0.0, 0.0).is_sign_positive());
        assert!(min(0.0, -0.0).is_sign_negative());
        assert_eq!(round(2.5), 3.0);
        assert_eq!(round(-2.5), -2.0);
        assert_eq!(round(72.00000000000001), 72.0);
        assert_eq!(to_int32(0xdeadbeefu32 as f64), 0xdeadbeefu32 as i32);
        assert_eq!(to_int32(4294967295.0 * 0.75), (4294967295.0f64 * 0.75) as u32 as i32);
    }
}
