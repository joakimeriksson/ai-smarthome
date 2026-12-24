//! The worklet ↔ engine boundary shared by every synth.
//!
//! One WASM instance runs one AudioWorkletNode's engine. The JS shell
//! (`js/wasm/wasm-shell.js`) writes each port message as JSON into
//! [`sx_msg_buf`], calls [`sx_msg`], and once per render quantum calls
//! [`sx_process`] and copies the two output buffers out. Anything the engine
//! wants to tell the main thread goes through [`Outbox`] as JSON lines.
//!
//! Real-time rules (from the FM-1 firmware, `RULES.md` there): nothing in
//! `process` allocates, locks or waits; the outbox and output buffers are
//! preallocated and only cleared.

pub mod json;
pub use json::Value;

use std::cell::UnsafeCell;
use std::fmt::Write as _;

/// Largest block the shell may request (the AudioWorklet quantum is 128;
/// offline harnesses use bigger blocks).
pub const MAX_FRAMES: usize = 4096;

/// Per-instance global. Each WASM instance is single-threaded (one
/// AudioWorkletNode), so handing out `&mut` from a static is sound as long as
/// the exported functions do not re-enter each other, which the shell never does.
pub struct Global<T>(UnsafeCell<Option<T>>);
unsafe impl<T> Sync for Global<T> {}
impl<T> Global<T> {
    pub const fn new() -> Self {
        Global(UnsafeCell::new(None))
    }
    #[allow(clippy::mut_from_ref)]
    pub fn get(&self) -> &mut Option<T> {
        unsafe { &mut *self.0.get() }
    }
}

// ---------------------------------------------------------------------------
// Math.random(), made reproducible
// ---------------------------------------------------------------------------

/// SplitMix64. The parity harness replaces `Math.random` in the JS reference
/// with the same generator and seed, so a port that draws random numbers in the
/// same order as its reference renders bit-identical noise. In the browser the
/// shell seeds every instance from `Math.random()`, so voices still differ run
/// to run as they did.
pub struct Rng(u64);
impl Rng {
    pub const fn new(seed: u64) -> Self {
        Rng(seed)
    }
    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// Uniform in [0, 1), 53 bits: exactly what the JS stub returns.
    #[inline]
    pub fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / 9_007_199_254_740_992.0)
    }
}

static RNG: Global<Rng> = Global::new();

/// Drop-in for `Math.random()`.
#[inline]
pub fn random() -> f64 {
    let r = RNG.get();
    if r.is_none() {
        *r = Some(Rng::new(1));
    }
    r.as_mut().unwrap().next_f64()
}

pub fn seed_random(seed: u64) {
    *RNG.get() = Some(Rng::new(seed));
}

// ---------------------------------------------------------------------------
// Messages back to the main thread
// ---------------------------------------------------------------------------

/// Preallocated JSON-lines buffer. Writing within capacity never allocates,
/// so `process()` may post (the drum machine's step, Mini Pops' hits).
///
/// Bounded, like the FM-1 firmware's queues, and it says so: a message that
/// does not fit is dropped and counted, and the high-water mark is kept, so a
/// host can see an overflow instead of losing messages silently.
pub struct Outbox {
    buf: String,
    /// Messages dropped because the buffer was full, since the instance began.
    pub dropped: u32,
    /// Most bytes held between two drains.
    pub high_water: usize,
}

impl Outbox {
    pub fn new() -> Self {
        Outbox { buf: String::with_capacity(16 * 1024), dropped: 0, high_water: 0 }
    }
    pub fn clear(&mut self) {
        self.high_water = self.high_water.max(self.buf.len());
        self.buf.clear();
    }
    pub fn as_bytes(&self) -> &[u8] {
        self.buf.as_bytes()
    }
    /// Start a message: `{"type":"<ty>"`. Finish with [`Msg::end`].
    pub fn msg(&mut self, ty: &str) -> Msg<'_> {
        // Drop the message rather than grow inside the audio thread.
        let ok = self.buf.capacity() - self.buf.len() > 512;
        if !ok {
            self.dropped = self.dropped.wrapping_add(1);
        }
        let start = self.buf.len();
        if ok {
            self.buf.push_str("{\"type\":\"");
            self.buf.push_str(ty);
            self.buf.push('"');
        }
        Msg { out: self, ok, start }
    }
}

impl Default for Outbox {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Msg<'a> {
    out: &'a mut Outbox,
    ok: bool,
    start: usize,
}

impl<'a> Msg<'a> {
    /// Room for `n` more bytes plus the closing `}\n`, else the message is
    /// abandoned (truncated back to its start and counted), so a long field
    /// can never make the buffer grow inside `process()`.
    fn reserve(&mut self, n: usize) -> bool {
        if self.ok && self.out.buf.capacity() - self.out.buf.len() < n + 2 {
            self.out.buf.truncate(self.start);
            self.out.dropped = self.out.dropped.wrapping_add(1);
            self.ok = false;
        }
        self.ok
    }
    fn key(&mut self, key: &str) {
        let b = &mut self.out.buf;
        b.push_str(",\"");
        b.push_str(key);
        b.push_str("\":");
    }
    pub fn num(mut self, key: &str, v: f64) -> Self {
        // An f64's Display is at most ~330 characters (subnormals); a JS
        // number in JSON never needs more than 25, but reserve for the worst.
        if self.reserve(key.len() + 4 + 340) {
            self.key(key);
            let b = &mut self.out.buf;
            if v.is_finite() {
                if v == v.trunc() && v.abs() < 9e15 {
                    let _ = write!(b, "{}", v as i64);
                } else {
                    let _ = write!(b, "{}", v);
                }
            } else {
                b.push_str("null");
            }
        }
        self
    }
    pub fn str(mut self, key: &str, v: &str) -> Self {
        // Worst case every char escapes to \u00XX (6 bytes per byte).
        if self.reserve(key.len() + 6 + v.len() * 6) {
            self.key(key);
            let b = &mut self.out.buf;
            b.push('"');
            for c in v.chars() {
                match c {
                    '"' => b.push_str("\\\""),
                    '\\' => b.push_str("\\\\"),
                    c if (c as u32) < 0x20 => {
                        let _ = write!(b, "\\u{:04x}", c as u32);
                    }
                    c => b.push(c),
                }
            }
            b.push('"');
        }
        self
    }
    pub fn bool(mut self, key: &str, v: bool) -> Self {
        if self.reserve(key.len() + 9) {
            self.key(key);
            self.out.buf.push_str(if v { "true" } else { "false" });
        }
        self
    }
    pub fn end(self) {
        if self.ok {
            // reserve() always kept room for these two bytes.
            self.out.buf.push_str("}\n");
        }
    }
}

// ---------------------------------------------------------------------------
// Engine contract
// ---------------------------------------------------------------------------

/// What the shell knows about the current quantum.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ctx {
    /// `currentTime` in the AudioWorkletGlobalScope, at the block's first frame.
    pub current_time: f64,
}

pub trait Engine {
    fn new(sample_rate: f64) -> Self;
    /// One port message (already parsed). Runs outside `process`.
    fn message(&mut self, msg: &Value, out: &mut Outbox);
    /// Render `l.len()` frames. `l` and `r` still hold the previous block, so
    /// an engine must write every frame (mono engines may leave `r` alone).
    fn process(&mut self, l: &mut [f32], r: &mut [f32], ctx: &Ctx, out: &mut Outbox);
}

pub struct Instance<E> {
    pub engine: E,
    pub out_l: Vec<f32>,
    pub out_r: Vec<f32>,
    pub msg_in: Vec<u8>,
    pub outbox: Outbox,
}

impl<E: Engine> Instance<E> {
    pub fn new(sr: f64) -> Self {
        Instance {
            engine: E::new(sr),
            out_l: vec![0.0; MAX_FRAMES],
            out_r: vec![0.0; MAX_FRAMES],
            msg_in: Vec::with_capacity(64 * 1024),
            outbox: Outbox::new(),
        }
    }
}

/// Exports the C ABI the shell calls, for engine type `$E`:
///
/// | export | |
/// |---|---|
/// | `sx_init(sample_rate: f64, seed_lo: u32, seed_hi: u32)` | create the engine |
/// | `sx_msg_buf(len) -> *mut u8` | room for one JSON message |
/// | `sx_msg(len) -> i32` | parse and deliver it (0 ok, -1 bad JSON) |
/// | `sx_process(frames, current_time)` | render one block |
/// | `sx_out_l() / sx_out_r() -> *const f32` | the block |
/// | `sx_outbox() -> *const u8`, `sx_outbox_len() -> usize`, `sx_outbox_clear()` | replies |
/// | `sx_outbox_dropped() -> u32`, `sx_outbox_high_water() -> usize` | overflow counters |
#[macro_export]
macro_rules! export_engine {
    ($E:ty) => {
        static INSTANCE: $crate::Global<$crate::Instance<$E>> = $crate::Global::new();

        fn __inst() -> &'static mut $crate::Instance<$E> {
            INSTANCE.get().as_mut().expect("sx_init not called")
        }

        #[no_mangle]
        pub extern "C" fn sx_init(sample_rate: f64, seed_lo: u32, seed_hi: u32) {
            $crate::seed_random(((seed_hi as u64) << 32) | seed_lo as u64);
            *INSTANCE.get() = Some($crate::Instance::<$E>::new(sample_rate));
        }

        #[no_mangle]
        pub extern "C" fn sx_msg_buf(len: usize) -> *mut u8 {
            let i = __inst();
            i.msg_in.clear();
            i.msg_in.resize(len, 0);
            i.msg_in.as_mut_ptr()
        }

        #[no_mangle]
        pub extern "C" fn sx_msg(len: usize) -> i32 {
            let i = __inst();
            let n = len.min(i.msg_in.len());
            match $crate::json::parse(&i.msg_in[..n]) {
                Ok(v) => {
                    <$E as $crate::Engine>::message(&mut i.engine, &v, &mut i.outbox);
                    0
                }
                Err(_) => -1,
            }
        }

        #[no_mangle]
        pub extern "C" fn sx_process(frames: usize, current_time: f64) {
            let i = __inst();
            let n = frames.min($crate::MAX_FRAMES);
            let ctx = $crate::Ctx { current_time };
            let (l, r) = (&mut i.out_l[..n], &mut i.out_r[..n]);
            <$E as $crate::Engine>::process(&mut i.engine, l, r, &ctx, &mut i.outbox);
        }

        #[no_mangle]
        pub extern "C" fn sx_out_l() -> *const f32 {
            __inst().out_l.as_ptr()
        }
        #[no_mangle]
        pub extern "C" fn sx_out_r() -> *const f32 {
            __inst().out_r.as_ptr()
        }
        #[no_mangle]
        pub extern "C" fn sx_outbox() -> *const u8 {
            __inst().outbox.as_bytes().as_ptr()
        }
        #[no_mangle]
        pub extern "C" fn sx_outbox_len() -> usize {
            __inst().outbox.as_bytes().len()
        }
        #[no_mangle]
        pub extern "C" fn sx_outbox_clear() {
            __inst().outbox.clear()
        }
        /// Messages the outbox had to drop (a bounded queue reports its overflow).
        #[no_mangle]
        pub extern "C" fn sx_outbox_dropped() -> u32 {
            __inst().outbox.dropped
        }
        #[no_mangle]
        pub extern "C" fn sx_outbox_high_water() -> usize {
            __inst().outbox.high_water
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn splitmix_known_value() {
        // Reference: splitmix64 with seed 0 → first output 0xE220A8397B1DCDAF.
        let mut r = Rng::new(0);
        assert_eq!(r.next_u64(), 0xE220_A839_7B1D_CDAF);
    }
    #[test]
    fn outbox_never_grows() {
        let mut o = Outbox::new();
        let cap = o.buf.capacity();
        let long = "x".repeat(20_000);
        for i in 0..100 {
            o.msg("big").str("s", &long[..(i * 300) % 20_000]).num("tiny", 5e-324).end();
        }
        assert_eq!(o.buf.capacity(), cap, "the outbox reallocated");
        assert!(o.dropped > 0);
        for line in std::str::from_utf8(o.as_bytes()).unwrap().lines() {
            assert!(line.starts_with('{') && line.ends_with('}'), "a truncated message leaked: {}", &line[..line.len().min(40)]);
        }
    }
    #[test]
    fn outbox_counts_what_it_drops() {
        let mut o = Outbox::new();
        for i in 0..2000 {
            o.msg("step").num("step", i as f64).end();
        }
        assert!(o.dropped > 0, "a full outbox must count its drops");
        let kept = std::str::from_utf8(o.as_bytes()).unwrap().lines().count() as u32;
        assert_eq!(kept + o.dropped, 2000);
        o.clear();
        assert!(o.high_water > 15_000);
    }
    #[test]
    fn outbox_writes_json_lines() {
        let mut o = Outbox::new();
        o.msg("step").num("step", 3.0).num("x", 0.5).str("s", "a\"b").end();
        assert_eq!(std::str::from_utf8(o.as_bytes()).unwrap(), "{\"type\":\"step\",\"step\":3,\"x\":0.5,\"s\":\"a\\\"b\"}\n");
    }
}
