//! The bits of JavaScript semantics the SID processor leans on.
//!
//! The reference mixes doubles and int32 freely: reSID's filters multiply a
//! double coefficient by a double state and shift the product (`w0 * Vhp >> 20`),
//! which in JS means ToInt32 — truncate, then wrap modulo 2^32. Its patch
//! object holds whatever the main thread sent (booleans, numbers, null) and is
//! read through `x || 0`, `x | 0`, `x !== undefined` and truthiness. These
//! helpers reproduce those rules so the port can read the JS line for line.

use host::Value;

/// JS ToInt32: NaN/Infinity → 0, otherwise truncate and wrap modulo 2^32.
#[inline(always)]
pub fn to_i32(x: f64) -> i32 {
    if x.abs() < 2_147_483_648.0 {
        x as i32
    } else {
        to_i32_wrap(x)
    }
}

#[cold]
fn to_i32_wrap(x: f64) -> i32 {
    if !x.is_finite() {
        return 0;
    }
    // fmod is exact, so this is the spec's modulo on the mathematical integer.
    x.trunc().rem_euclid(4_294_967_296.0) as u32 as i32
}

/// JS `Math.round` (V8: ceil, then step back when that overshot by more than ½).
#[inline]
pub fn js_round(x: f64) -> f64 {
    let r = x.ceil();
    if r - 0.5 > x {
        r - 1.0
    } else {
        r
    }
}

/// JS `Math.min(a, b)`: NaN wins, -0 is below +0.
#[inline]
pub fn js_min(a: f64, b: f64) -> f64 {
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

/// JS `Math.max(a, b)`: NaN wins, +0 is above -0.
#[inline]
pub fn js_max(a: f64, b: f64) -> f64 {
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

/// `arr[i]` for a JS array/typed array of length `len`: a non-integer or
/// out-of-range index reads `undefined`, which every use here turns into NaN.
#[inline]
pub fn index(i: f64, len: usize) -> Option<usize> {
    if i >= 0.0 && i < len as f64 && i == i.trunc() {
        Some(i as usize)
    } else {
        None
    }
}

/// A JS value as stored in the processor's `params` object. Strings keep only
/// what the arithmetic and truthiness see (their ToNumber and emptiness);
/// the main thread never sends strings, so `+` on one (concatenation in JS)
/// is not modelled.
#[derive(Clone, Copy, Debug)]
pub enum JsVal {
    Undef,
    Null,
    Bool(bool),
    Num(f64),
    Str(f64, bool),
    /// An object or array: truthy, ToNumber as given.
    Obj(f64),
}

impl JsVal {
    pub fn from_value(v: &Value) -> JsVal {
        match v {
            Value::Null => JsVal::Null,
            Value::Bool(b) => JsVal::Bool(*b),
            Value::Num(n) => JsVal::Num(*n),
            Value::Str(s) => JsVal::Str(v.num(), !s.is_empty()),
            // ToNumber([]) = 0, ToNumber([x]) = ToNumber(x), objects NaN.
            Value::Arr(a) => JsVal::Obj(match a.len() {
                0 => 0.0,
                1 => JsVal::from_value(&a[0]).num(),
                _ => f64::NAN,
            }),
            Value::Obj(_) => JsVal::Obj(f64::NAN),
        }
    }
    /// `obj[key]`, `undefined` when absent.
    pub fn field(obj: &Value, key: &str) -> JsVal {
        if obj.has(key) {
            JsVal::from_value(obj.get(key))
        } else {
            JsVal::Undef
        }
    }
    /// ToNumber.
    #[inline]
    pub fn num(self) -> f64 {
        match self {
            JsVal::Undef => f64::NAN,
            JsVal::Null => 0.0,
            JsVal::Bool(b) => {
                if b {
                    1.0
                } else {
                    0.0
                }
            }
            JsVal::Num(n) | JsVal::Str(n, _) | JsVal::Obj(n) => n,
        }
    }
    /// ToInt32 (any bitwise operator).
    #[inline]
    pub fn i32(self) -> i32 {
        to_i32(self.num())
    }
    #[inline]
    pub fn truthy(self) -> bool {
        match self {
            JsVal::Undef | JsVal::Null => false,
            JsVal::Bool(b) => b,
            JsVal::Num(n) => n != 0.0 && !n.is_nan(),
            JsVal::Str(_, nonempty) => nonempty,
            JsVal::Obj(_) => true,
        }
    }
    /// `x || 0` used as a number.
    #[inline]
    pub fn or0(self) -> f64 {
        if self.truthy() {
            self.num()
        } else {
            0.0
        }
    }
    #[inline]
    pub fn is_undef(self) -> bool {
        matches!(self, JsVal::Undef)
    }
    /// `===` (strings and objects never compare equal here; see the type doc).
    pub fn strict_eq(self, o: JsVal) -> bool {
        match (self, o) {
            (JsVal::Undef, JsVal::Undef) | (JsVal::Null, JsVal::Null) => true,
            (JsVal::Bool(a), JsVal::Bool(b)) => a == b,
            (JsVal::Num(a), JsVal::Num(b)) => a == b,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn int32_wraps_like_js() {
        assert_eq!(to_i32(3.9), 3);
        assert_eq!(to_i32(-3.9), -3);
        assert_eq!(to_i32(2_147_483_648.0), -2_147_483_648);
        assert_eq!(to_i32(4_294_967_297.5), 1);
        assert_eq!(to_i32(-2_147_483_649.0), 2_147_483_647);
        assert_eq!(to_i32(f64::NAN), 0);
        assert_eq!(to_i32(f64::INFINITY), 0);
    }
    #[test]
    fn round_matches_math_round() {
        assert_eq!(js_round(2.5), 3.0);
        assert_eq!(js_round(-2.5), -2.0);
        assert_eq!(js_round(0.49999999999999994), 0.0);
        assert!(js_round(f64::NAN).is_nan());
    }
    #[test]
    fn min_max_propagate_nan() {
        assert!(js_min(95.0, f64::NAN).is_nan());
        assert!(js_max(0.0, f64::NAN).is_nan());
        assert_eq!(js_max(0.0, -3.0), 0.0);
    }
}
