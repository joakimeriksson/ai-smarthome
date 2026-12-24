//! A small JSON reader for the worklet's control messages.
//!
//! Messages arrive from the main thread as `JSON.stringify(msg)`; they are
//! parsed here, outside `process()`, so allocating is fine. The accessors
//! follow JavaScript's coercions where the reference processors lean on them
//! (`true` used as 1, truthiness of numbers and strings), so a port can read a
//! field the way the JS did without re-deriving the rule each time.

use std::fmt;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Value>),
    Obj(Vec<(String, Value)>),
}

pub static NULL: Value = Value::Null;

impl Value {
    /// `obj[key]`, or `Null` when absent / not an object.
    pub fn get(&self, key: &str) -> &Value {
        if let Value::Obj(fields) = self {
            // Last write wins, as with a JS object literal.
            for (k, v) in fields.iter().rev() {
                if k == key {
                    return v;
                }
            }
        }
        &NULL
    }
    /// `arr[i]`, or `Null`.
    pub fn idx(&self, i: usize) -> &Value {
        match self {
            Value::Arr(a) => a.get(i).unwrap_or(&NULL),
            _ => &NULL,
        }
    }
    pub fn has(&self, key: &str) -> bool {
        matches!(self, Value::Obj(f) if f.iter().any(|(k, _)| k == key))
    }
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }
    /// A present, non-null value (`x !== undefined && x !== null`).
    pub fn is_some(&self) -> bool {
        !self.is_null()
    }
    /// JS `Number(x)`: numbers as-is, booleans 1/0, numeric strings parsed,
    /// anything else NaN.
    pub fn num(&self) -> f64 {
        match self {
            Value::Num(n) => *n,
            Value::Bool(b) => {
                if *b {
                    1.0
                } else {
                    0.0
                }
            }
            Value::Null => 0.0,
            Value::Str(s) => {
                let t = s.trim();
                if t.is_empty() {
                    0.0
                } else {
                    t.parse().unwrap_or(f64::NAN)
                }
            }
            _ => f64::NAN,
        }
    }
    /// The number if this is one, else `default` (for `x ?? d` on numeric fields).
    pub fn num_or(&self, default: f64) -> f64 {
        match self {
            Value::Num(n) => *n,
            Value::Bool(b) => {
                if *b {
                    1.0
                } else {
                    0.0
                }
            }
            _ => default,
        }
    }
    pub fn as_num(&self) -> Option<f64> {
        match self {
            Value::Num(n) => Some(*n),
            Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            _ => None,
        }
    }
    /// JS truthiness.
    pub fn truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Num(n) => *n != 0.0 && !n.is_nan(),
            Value::Str(s) => !s.is_empty(),
            _ => true,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn str_or<'a>(&'a self, d: &'a str) -> &'a str {
        self.as_str().unwrap_or(d)
    }
    pub fn arr(&self) -> &[Value] {
        match self {
            Value::Arr(a) => a,
            _ => &[],
        }
    }
    pub fn fields(&self) -> &[(String, Value)] {
        match self {
            Value::Obj(f) => f,
            _ => &[],
        }
    }
    pub fn is_obj(&self) -> bool {
        matches!(self, Value::Obj(_))
    }
    pub fn is_arr(&self) -> bool {
        matches!(self, Value::Arr(_))
    }
    pub fn is_str(&self) -> bool {
        matches!(self, Value::Str(_))
    }
    pub fn is_num(&self) -> bool {
        matches!(self, Value::Num(_))
    }
    pub fn is_bool(&self) -> bool {
        matches!(self, Value::Bool(_))
    }
}

#[derive(Debug)]
pub struct ParseError(pub usize);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JSON parse error at byte {}", self.0)
    }
}

/// Nesting deeper than this is refused rather than recursed into: the parser
/// recurses, and a wasm stack overflow is a trap that would restart the engine.
pub const MAX_DEPTH: usize = 64;

/// Standard JSON, plus the bare tokens `NaN`, `Infinity` and `-Infinity` that
/// the worklet shell writes for JavaScript numbers JSON cannot spell (so a
/// non-finite parameter arrives as itself, not as `null`).
pub fn parse(src: &[u8]) -> Result<Value, ParseError> {
    let mut p = Parser { s: src, i: 0, depth: 0 };
    p.ws();
    let v = p.value()?;
    p.ws();
    if p.i != p.s.len() {
        return Err(ParseError(p.i));
    }
    Ok(v)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }
    fn eat(&mut self, lit: &[u8]) -> Result<(), ParseError> {
        if self.s[self.i..].starts_with(lit) {
            self.i += lit.len();
            Ok(())
        } else {
            Err(ParseError(self.i))
        }
    }
    fn value(&mut self) -> Result<Value, ParseError> {
        match self.peek() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(Value::Str(self.string()?)),
            Some(b't') => self.eat(b"true").map(|_| Value::Bool(true)),
            Some(b'f') => self.eat(b"false").map(|_| Value::Bool(false)),
            Some(b'n') => self.eat(b"null").map(|_| Value::Null),
            Some(b'N') => self.eat(b"NaN").map(|_| Value::Num(f64::NAN)),
            Some(b'I') => self.eat(b"Infinity").map(|_| Value::Num(f64::INFINITY)),
            Some(b'-') if self.s[self.i..].starts_with(b"-Infinity") => {
                self.i += 9;
                Ok(Value::Num(f64::NEG_INFINITY))
            }
            Some(_) => self.number(),
            None => Err(ParseError(self.i)),
        }
    }
    fn enter(&mut self) -> Result<(), ParseError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            Err(ParseError(self.i))
        } else {
            Ok(())
        }
    }
    fn object(&mut self) -> Result<Value, ParseError> {
        self.enter()?;
        let v = self.object_body();
        self.depth -= 1;
        v
    }
    fn array(&mut self) -> Result<Value, ParseError> {
        self.enter()?;
        let v = self.array_body();
        self.depth -= 1;
        v
    }
    fn object_body(&mut self) -> Result<Value, ParseError> {
        self.i += 1;
        let mut fields = Vec::new();
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(Value::Obj(fields));
        }
        loop {
            self.ws();
            if self.peek() != Some(b'"') {
                return Err(ParseError(self.i));
            }
            let k = self.string()?;
            self.ws();
            self.eat(b":")?;
            self.ws();
            let v = self.value()?;
            fields.push((k, v));
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Value::Obj(fields));
                }
                _ => return Err(ParseError(self.i)),
            }
        }
    }
    fn array_body(&mut self) -> Result<Value, ParseError> {
        self.i += 1;
        let mut items = Vec::new();
        self.ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(Value::Arr(items));
        }
        loop {
            self.ws();
            items.push(self.value()?);
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(Value::Arr(items));
                }
                _ => return Err(ParseError(self.i)),
            }
        }
    }
    fn hex4(&mut self) -> Result<u32, ParseError> {
        if self.i + 4 > self.s.len() {
            return Err(ParseError(self.i));
        }
        let h = std::str::from_utf8(&self.s[self.i..self.i + 4]).map_err(|_| ParseError(self.i))?;
        let v = u32::from_str_radix(h, 16).map_err(|_| ParseError(self.i))?;
        self.i += 4;
        Ok(v)
    }
    fn string(&mut self) -> Result<String, ParseError> {
        self.i += 1;
        let mut out = Vec::new();
        loop {
            let c = *self.s.get(self.i).ok_or(ParseError(self.i))?;
            self.i += 1;
            match c {
                b'"' => break,
                b'\\' => {
                    let e = *self.s.get(self.i).ok_or(ParseError(self.i))?;
                    self.i += 1;
                    match e {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let mut cp = self.hex4()?;
                            if (0xD800..0xDC00).contains(&cp) && self.s[self.i..].starts_with(b"\\u") {
                                self.i += 2;
                                let lo = self.hex4()?;
                                cp = 0x10000 + ((cp - 0xD800) << 10) + (lo.wrapping_sub(0xDC00) & 0x3FF);
                            }
                            let ch = char::from_u32(cp).unwrap_or('\u{FFFD}');
                            let mut b = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut b).as_bytes());
                        }
                        _ => return Err(ParseError(self.i)),
                    }
                }
                _ => out.push(c),
            }
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }
    fn number(&mut self) -> Result<Value, ParseError> {
        let start = self.i;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.' | b'e' | b'E') {
                self.i += 1;
            } else {
                break;
            }
        }
        let t = std::str::from_utf8(&self.s[start..self.i]).map_err(|_| ParseError(start))?;
        t.parse::<f64>().map(Value::Num).map_err(|_| ParseError(start))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_messages() {
        let v = parse(br#"{"type":"param","param":"op.3.ratio","value":1.5e0,"on":true,"a":[1,-2,{"x":null}],"s":"\u00e9\n"}"#).unwrap();
        assert_eq!(v.get("type").as_str(), Some("param"));
        assert_eq!(v.get("value").num(), 1.5);
        assert!(v.get("on").truthy());
        assert_eq!(v.get("a").idx(1).num(), -2.0);
        assert!(v.get("a").idx(2).get("x").is_null());
        assert_eq!(v.get("s").as_str(), Some("é\n"));
        assert!(v.get("missing").is_null());
    }
    #[test]
    fn non_finite_tokens() {
        let v = parse(br#"{"a":NaN,"b":Infinity,"c":-Infinity,"d":-1.5}"#).unwrap();
        assert!(v.get("a").num().is_nan());
        assert_eq!(v.get("b").num(), f64::INFINITY);
        assert_eq!(v.get("c").num(), f64::NEG_INFINITY);
        assert_eq!(v.get("d").num(), -1.5);
    }
    #[test]
    fn refuses_deep_nesting_instead_of_overflowing() {
        let deep = "[".repeat(10_000) + &"]".repeat(10_000);
        assert!(parse(deep.as_bytes()).is_err());
        let ok = "[".repeat(MAX_DEPTH) + &"]".repeat(MAX_DEPTH);
        assert!(parse(ok.as_bytes()).is_ok());
    }
    #[test]
    fn numbers_round_trip_exactly() {
        for x in [0.1, 1.0 / 3.0, 1e-300, 123456789.123456789, -0.0005] {
            let s = format!("{}", x);
            assert_eq!(parse(s.as_bytes()).unwrap().num(), x);
        }
    }
}
