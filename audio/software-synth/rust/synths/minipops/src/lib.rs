//! Korg Mini Pops 7 rhythm box: port of `js/minipops-processor.js`. The JS
//! is the reference; `tests/parity.mjs` renders both and requires them to
//! agree sample for sample, posted `step` / `hits` messages included.
//!
//! Keio/Korg, 1973; sold in the US as the Univox SR-95. A preset rhythm box:
//! ten keys, each carrying two rhythms selected by an A/B lever, and the
//! keys can be pressed together to combine rhythms. There is no step grid on
//! the machine — the patterns are diode matrices — so this engine is a
//! rhythm box too: it runs its own clock and plays whatever keys are down.
//!
//! Everything here is taken from the SR-95 service manual (Unicord, 1973),
//! which documents the Mini Pops 7 circuit under the Univox name:
//!
//!   - pp. 6-7, "Pulse generator rhythm pattern": the 30 pulse outputs on a
//!     16-column grid. The grid is TWO BARS OF EIGHTH NOTES (Rock 1's snare
//!     falls on columns 3, 7, 11, 15 — beats 2 and 4 of each bar), which is
//!     how every grid agrees with the notation on p. 3. Swing's ride hits sit
//!     between columns, a third of a step late; the rumba hi-hat has one
//!     sixteenth. The 12-step rhythms (the waltzes in 3/4, slow rock and
//!     march 6/8 in 12/8) are transcribed from the notation.
//!   - p. 8, "Output level": for every sound its resonance frequency, its
//!     output voltage and the time for the envelope to fall to a tenth
//!     (-20 dB). The voices below are those numbers made audible: a drum is
//!     a resonator struck once, a snare or cymbal is white noise through a
//!     resonance with that decay, the guiro a 65 Hz pulse train gated into a
//!     4.1 kHz resonance, the quijada a 25 Hz rattle into 2.7 kHz.
//!
//! Protocol (as the JS):
//!   `{ type: 'param', param, value }`   key.0..9 (bool), section (0 = A, 1 = B),
//!                                       tempo (bpm), volume, balance,
//!                                       quijada / guiro / tambourine (0..1),
//!                                       trim.<voice>, quijadaPitch, guiroPitch
//!   `{ type: 'preset', params }`        a rhythm selection + slider positions
//!   `{ type: 'play', bpm?, startTime? }` start the clock (at an AudioContext time)
//!   `{ type: 'stop' }`
//!   `{ type: 'trigger', voice, velocity }`   audition one sound
//!   `{ type: 'noteOn', note, velocity }`     keyboard play: notes map onto voices
//! It posts `{ type: 'step', step, len, div }` at every step and
//! `{ type: 'hits', mask }` for the voices struck in a block.
//!
//! One deliberate difference in plumbing, not in sound: the JS reads the
//! worklet's `currentTime` inside its `play` handler, but `Engine::message`
//! has no clock, so a `play` with a `startTime` is held and its start delay
//! worked out at the top of the next `process()` from `ctx.current_time`.
//! Nothing between the message and that block reads the delay, and the
//! harness's `currentTime` is the same at both points, so the renders agree.

use dsp::{fast_tanh, js_round, TWO_PI};
use host::{export_engine, Ctx, Engine, Outbox, Value};

const LN10: f64 = std::f64::consts::LN_10; // === Math.log(10)

// ─── JS numeric helpers ─────────────────────────────────────────────────────

/// `Math.max(a, b)`: NaN wins.
#[inline(always)]
fn jmax(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a > b {
        a
    } else {
        b
    }
}
/// `Math.min(a, b)`: NaN wins.
#[inline(always)]
fn jmin(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a < b {
        a
    } else {
        b
    }
}
/// A JS number stored into an `Int32Array` slot (ToInt32).
fn to_int32(x: f64) -> i32 {
    if !x.is_finite() {
        return 0;
    }
    (x.trunc().rem_euclid(4_294_967_296.0) as u64 as u32) as i32
}
/// `x || d` on a spec field (absent fields are 0 here, `undefined` there).
#[inline(always)]
fn or(x: f64, d: f64) -> f64 {
    if x != 0.0 && !x.is_nan() {
        x
    } else {
        d
    }
}
/// `x ?? d` on a message field, then used as a number.
fn num_nullish(v: &Value, d: f64) -> f64 {
    if v.is_null() {
        d
    } else {
        v.num()
    }
}
/// `parseInt(s, 10)`
fn parse_int(s: &str) -> f64 {
    let t = s.trim_start();
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let mut v = 0.0f64;
    let mut any = false;
    for b in digits.bytes() {
        if !b.is_ascii_digit() {
            break;
        }
        v = v * 10.0 + (b - b'0') as f64;
        any = true;
    }
    if !any {
        f64::NAN
    } else if neg {
        -v
    } else {
        v
    }
}

// ─── Voices ─────────────────────────────────────────────────────────────────

const VOICE_NAMES: [&str; 14] = ["BD", "SD1", "SD2", "HH", "CY1", "CY2", "CB", "CO", "LB", "SB", "CL", "QU", "GU", "TA"];
const NUM_VOICES: usize = VOICE_NAMES.len();
const BD: usize = 0;
const SD1: usize = 1;
const SD2: usize = 2;
const HH: usize = 3;
const CY1: usize = 4;
const CY2: usize = 5;
const CB: usize = 6;
const CO: usize = 7;
const LB: usize = 8;
const SB: usize = 9;
const CL: usize = 10;
const QU: usize = 11;
const GU: usize = 12;
const TA: usize = 13;

fn voice_by_name(name: &str) -> Option<usize> {
    VOICE_NAMES.iter().position(|n| *n == name)
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Drum,
    Bell,
    Noise,
    Ratchet,
}

/// One row of `SPEC`. A field the JS row does not have is `undefined` there
/// and 0 here; every place the JS reads one goes through `||` or a truthiness
/// test, for which the two agree.
#[derive(Clone, Copy)]
struct Spec {
    kind: Kind,
    f: f64,
    f2: f64,
    t20: f64,
    out: f64,
    drive: f64,
    click: f64,
    body: f64,
    body_mix: f64,
    body_t20: f64,
    mix2: f64,
    t2: f64,
    q: f64,
    q2: f64,
    rate: f64,
    jitter: f64,
    tick_lp: f64,
}

const Z: Spec = Spec {
    kind: Kind::Drum,
    f: 0.0,
    f2: 0.0,
    t20: 0.0,
    out: 0.0,
    drive: 0.0,
    click: 0.0,
    body: 0.0,
    body_mix: 0.0,
    body_t20: 0.0,
    mix2: 0.0,
    t2: 0.0,
    q: 0.0,
    q2: 0.0,
    rate: 0.0,
    jitter: 0.0,
    tick_lp: 0.0,
};

/// The tone generator, as the service manual's output-level table gives it.
/// `f` is the frequency or resonance in Hz, `t20` the seconds to fall 20 dB,
/// `out` the output in volts (the loudest, the claves, is the reference).
///
///   drum    — a struck resonator (the bridged-T networks of the drums)
///   bell    — the cow bell: an 860 Hz fundamental plus its 4.6 kHz tone
///   noise   — white noise through a resonance, with the decay on the noise
///   ratchet — a pulse train into a resonance: the guiro while its gate is
///             open, the quijada for a 300 ms rattle
///
/// What the table does not give (the width of each noise resonance, the
/// cow bell's tone mix, the claves' 400 Hz body, the real decay of the bongo)
/// was fitted against recordings of the machine: the eight voices the O2
/// Minipops clone carries as 8-bit, 20 kHz samples (bass drum, large bongo,
/// claves, cow bell, cymbal 1, hi-hat, guiro, quijada). After the fit those
/// eight sit within 0.1-3 dB per third-octave band of the recordings; the
/// snares, conga, small bongo, cymbal 2 and tambourine have no recording
/// and follow the table alone.
///
/// In `VOICE_NAMES` order.
const SPEC: [Spec; NUM_VOICES] = [
    // BD
    Spec { kind: Kind::Drum, f: 65.0, t20: 0.065, out: 1.6, drive: 0.8, click: 0.12, ..Z },
    // SD1
    Spec { kind: Kind::Noise, f: 5500.0, t20: 0.170, out: 2.5, q: 5.0, body: 190.0, ..Z },
    // SD2
    Spec { kind: Kind::Noise, f: 5000.0, t20: 0.140, out: 2.0, q: 5.0, body: 230.0, ..Z },
    // HH
    Spec { kind: Kind::Noise, f: 8150.0, t20: 0.030, out: 1.2, q: 0.8, ..Z },
    // CY1
    Spec { kind: Kind::Noise, f: 5600.0, t20: 0.400, out: 2.0, q: 2.5, ..Z },
    // CY2
    Spec { kind: Kind::Noise, f: 5600.0, t20: 0.160, out: 1.2, q: 2.5, ..Z },
    // CB
    Spec { kind: Kind::Bell, f: 860.0, f2: 4600.0, t20: 0.055, out: 3.35, mix2: 0.15, drive: 0.8, ..Z },
    // CO
    Spec { kind: Kind::Drum, f: 194.0, t20: 0.270, out: 1.6, drive: 1.1, click: 0.05, ..Z },
    // LB
    Spec { kind: Kind::Drum, f: 400.0, t20: 0.030, out: 1.26, drive: 1.0, click: 0.05, ..Z },
    // SB
    Spec { kind: Kind::Drum, f: 600.0, t20: 0.040, out: 1.5, drive: 1.1, click: 0.05, ..Z },
    // CL
    Spec { kind: Kind::Drum, f: 2200.0, t20: 0.020, out: 5.3, drive: 1.0, click: 0.0, body: 400.0, body_mix: 1.8, ..Z },
    // QU
    Spec { kind: Kind::Ratchet, f: 2600.0, rate: 22.5, t20: 0.300, out: 5.0, q: 9.0, jitter: 0.25, tick_lp: 3200.0, ..Z },
    // GU
    Spec { kind: Kind::Ratchet, f: 4100.0, rate: 65.0, t20: 0.0, out: 4.0, q: 4.0, ..Z },
    // TA
    Spec { kind: Kind::Noise, f: 4600.0, t20: 0.090, out: 3.0, q: 4.0, ..Z },
];

/// Peak of each voice at unit level, measured by rendering one hit in Node
/// (the harness in synthex/packages/studio/tests/minipops-sound.test.ts checks
/// them). Dividing by it makes `out` the actual peak ratio between the voices,
/// as on the machine. In `VOICE_NAMES` order.
const CAL: [f64; NUM_VOICES] = [0.570, 2.422, 2.385, 0.582, 1.551, 1.503, 0.617, 0.846, 0.742, 0.800, 2.361, 0.217, 0.388, 1.704];
const OUT_REF: f64 = 5.3;

// ─── Rhythms ────────────────────────────────────────────────────────────────

/// A rhythm: hit positions in steps per voice, in the JS object's key order
/// (which is the order `for…in` walks them, and so the order hits fire).
/// A step is an eighth note; `len` 16 is two bars of 4/4, `len` 12 with
/// `div` 2 is two bars of 3/4 and with `div` 3 one bar of 12/8 (`div` =
/// steps per beat). A fractional position is a hit between steps: .33 is the
/// late triplet eighth of swing, .5 a sixteenth.
struct Rhythm {
    #[allow(dead_code)]
    name: &'static str,
    len: f64,
    div: f64,
    parts: &'static [(usize, &'static [f64])],
}

const ALL16: &[f64] = &[0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0, 13.0, 14.0, 15.0];
const ALL12: &[f64] = &[0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0];
/// The swing ride.
const RIDE: &[f64] = &[0.0, 2.0, 3.33, 4.0, 6.0, 7.33, 8.0, 10.0, 11.33, 12.0, 14.0, 15.33];
const HH16TH: &[f64] = &[0.0, 1.0, 1.5, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 9.5, 10.0, 11.0, 12.0, 13.0, 14.0, 15.0];

/// The twenty rhythms, by key (0-9), section A (upper).
const RHYTHMS_A: [Rhythm; 10] = [
    Rhythm { name: "Waltz", len: 12.0, div: 2.0, parts: &[(CY1, &[0.0, 6.0]), (SD1, &[2.0, 4.0, 8.0, 10.0]), (BD, &[0.0, 6.0])] },
    Rhythm {
        name: "Samba",
        len: 16.0,
        div: 2.0,
        parts: &[(HH, ALL16), (CB, &[0.0, 2.0, 4.0, 5.0, 7.0, 9.0, 11.0, 13.0, 14.0]), (CO, &[6.0, 14.0]), (BD, &[0.0, 4.0, 8.0, 12.0])],
    },
    Rhythm {
        name: "Mambo",
        len: 16.0,
        div: 2.0,
        parts: &[
            (HH, ALL16),
            (CB, &[0.0, 2.0, 4.0, 6.0, 8.0, 10.0, 12.0, 14.0]),
            (CO, &[6.0, 7.0, 14.0, 15.0]),
            (BD, &[0.0, 3.0, 4.0, 6.0, 8.0, 11.0, 12.0, 14.0]),
        ],
    },
    Rhythm {
        name: "Rumba",
        len: 16.0,
        div: 2.0,
        parts: &[
            (HH, HH16TH),
            (CL, &[0.0, 3.0, 6.0, 10.0, 12.0]),
            (SB, &[2.0, 5.0, 10.0, 13.0]),
            (LB, &[0.0, 3.0, 4.0, 8.0, 11.0, 12.0]),
            (CO, &[6.0, 7.0, 14.0, 15.0]),
            (BD, &[0.0, 4.0, 6.0, 8.0, 12.0, 14.0]),
        ],
    },
    Rhythm {
        name: "Tango",
        len: 16.0,
        div: 2.0,
        parts: &[
            (CY1, &[7.0, 15.0]),
            (SD2, &[7.0, 15.0]),
            (HH, &[0.0, 2.0, 4.0, 6.0, 8.0, 10.0, 12.0, 14.0]),
            (BD, &[0.0, 2.0, 4.0, 6.0, 8.0, 10.0, 12.0, 14.0]),
        ],
    },
    Rhythm {
        name: "Bossanova",
        len: 16.0,
        div: 2.0,
        parts: &[(HH, ALL16), (CB, &[0.0, 3.0, 6.0, 10.0, 13.0]), (BD, &[0.0, 3.0, 4.0, 7.0, 8.0, 11.0, 12.0, 15.0])],
    },
    Rhythm {
        name: "Rock 1",
        len: 16.0,
        div: 2.0,
        parts: &[(HH, ALL16), (SD1, &[2.0, 6.0, 10.0, 14.0]), (BD, &[0.0, 3.0, 4.0, 7.0, 8.0, 11.0, 12.0, 15.0])],
    },
    Rhythm {
        name: "Rock 3",
        len: 16.0,
        div: 2.0,
        parts: &[
            (HH, ALL16),
            (SD1, &[2.0, 6.0, 10.0, 14.0]),
            (SD2, &[3.0, 4.0, 11.0, 12.0]),
            (BD, &[0.0, 3.0, 4.0, 5.0, 7.0, 8.0, 11.0, 12.0, 13.0, 15.0]),
        ],
    },
    Rhythm { name: "March 2/4", len: 16.0, div: 2.0, parts: &[(SD2, &[2.0, 6.0, 10.0, 14.0]), (BD, &[0.0, 4.0, 8.0, 12.0])] },
    Rhythm {
        name: "Swing",
        len: 16.0,
        div: 2.0,
        parts: &[(CY2, RIDE), (SD2, &[2.0, 6.0, 10.0, 14.0]), (BD, &[0.0, 2.0, 4.0, 6.0, 8.0, 10.0, 12.0, 14.0])],
    },
];

/// Section B (lower).
const RHYTHMS_B: [Rhythm; 10] = [
    Rhythm {
        name: "Jazz Waltz",
        len: 12.0,
        div: 2.0,
        parts: &[(CY1, &[0.0, 6.0]), (SD1, &[1.0, 2.0, 4.0, 7.0, 8.0, 10.0]), (BD, &[0.0, 6.0])],
    },
    Rhythm {
        name: "Meringue",
        len: 16.0,
        div: 2.0,
        parts: &[
            (HH, ALL16),
            (CB, &[0.0, 3.0, 4.0, 8.0, 9.0, 11.0, 12.0]),
            (CO, &[6.0, 14.0]),
            (BD, &[0.0, 3.0, 4.0, 8.0, 11.0, 12.0]),
        ],
    },
    Rhythm {
        name: "Cha-cha",
        len: 16.0,
        div: 2.0,
        parts: &[
            (HH, ALL16),
            (CB, &[0.0, 2.0, 4.0, 5.0, 6.0, 8.0, 9.0, 10.0, 12.0, 13.0, 14.0]),
            (CO, &[6.0, 7.0, 14.0, 15.0]),
            (BD, &[0.0, 3.0, 4.0, 6.0, 8.0, 11.0, 12.0, 14.0]),
        ],
    },
    Rhythm {
        name: "Beguine",
        len: 16.0,
        div: 2.0,
        parts: &[
            (HH, HH16TH),
            (CL, &[0.0, 3.0, 6.0, 10.0, 12.0]),
            (SB, &[1.0, 3.0, 5.0, 7.0, 9.0, 11.0, 13.0, 15.0]),
            (LB, &[0.0, 4.0, 6.0, 8.0, 12.0, 14.0]),
            (CO, &[6.0, 7.0, 14.0, 15.0]),
            (BD, &[0.0, 4.0, 6.0, 8.0, 12.0, 14.0]),
        ],
    },
    Rhythm {
        name: "Habanera",
        len: 16.0,
        div: 2.0,
        parts: &[
            (CY1, &[0.0, 8.0]),
            (HH, &[0.0, 3.0, 4.0, 6.0, 8.0, 11.0, 12.0, 14.0]),
            (BD, &[0.0, 3.0, 4.0, 6.0, 8.0, 11.0, 12.0, 14.0]),
        ],
    },
    Rhythm { name: "Slow Rock", len: 12.0, div: 3.0, parts: &[(HH, ALL12), (CB, &[3.0, 9.0]), (BD, &[0.0, 5.0, 6.0, 11.0])] },
    Rhythm {
        name: "Rock 2",
        len: 16.0,
        div: 2.0,
        parts: &[(HH, ALL16), (SD1, &[2.0, 5.0, 10.0, 13.0]), (BD, &[0.0, 3.0, 4.0, 7.0, 8.0, 11.0, 12.0, 15.0])],
    },
    Rhythm {
        name: "Rock 4",
        len: 16.0,
        div: 2.0,
        parts: &[
            (HH, ALL16),
            (SD1, &[2.0, 5.0, 10.0, 13.0]),
            (SD2, &[3.0, 7.0, 11.0, 15.0]),
            (BD, &[0.0, 4.0, 6.0, 7.0, 8.0, 12.0, 14.0, 15.0]),
        ],
    },
    Rhythm {
        name: "March 6/8",
        len: 12.0,
        div: 3.0,
        parts: &[(CY2, &[0.0, 2.0, 3.0, 5.0, 6.0, 8.0, 9.0, 11.0]), (BD, &[0.0, 3.0, 6.0, 9.0])],
    },
    Rhythm {
        name: "Latin Swing",
        len: 16.0,
        div: 2.0,
        parts: &[(CY2, RIDE), (SB, &[2.0, 10.0]), (CO, &[6.0, 7.33, 14.0, 15.33]), (BD, &[0.0, 4.0, 6.0, 8.0, 12.0, 14.0])],
    },
];

/// The three "additional rhythms" the front-panel sliders blend in, on top
/// of whatever is playing (p. 3: tambourine on every eighth, guiro a long
/// scrape on the beat and two short ones after, quijada on the backbeat).
/// Keyed by the running pattern's length and division; the guiro carries a
/// gate length in steps.
struct Extra {
    ta: &'static [f64],
    qu: &'static [f64],
    gu: &'static [(f64, f64)],
}

const EXTRA_16_2: Extra = Extra {
    ta: ALL16,
    qu: &[2.0, 6.0, 10.0, 14.0],
    gu: &[
        (0.0, 1.5),
        (2.0, 0.6),
        (3.0, 0.6),
        (4.0, 1.5),
        (6.0, 0.6),
        (7.0, 0.6),
        (8.0, 1.5),
        (10.0, 0.6),
        (11.0, 0.6),
        (12.0, 1.5),
        (14.0, 0.6),
        (15.0, 0.6),
    ],
};
const EXTRA_12_2: Extra = Extra {
    ta: ALL12,
    qu: &[2.0, 8.0],
    gu: &[(0.0, 1.5), (2.0, 0.6), (3.0, 0.6), (4.0, 0.6), (5.0, 0.6), (6.0, 1.5), (8.0, 0.6), (9.0, 0.6), (10.0, 0.6), (11.0, 0.6)],
};
const EXTRA_12_3: Extra = Extra {
    ta: ALL12,
    qu: &[3.0, 9.0],
    gu: &[(0.0, 2.0), (3.0, 0.6), (4.0, 0.6), (5.0, 0.6), (6.0, 2.0), (9.0, 0.6), (10.0, 0.6), (11.0, 0.6)],
};

// ─── DSP building blocks ────────────────────────────────────────────────────

/// Two-pole resonator: an impulse rings at `freq`, falling to 1/e in `tau` s.
#[derive(Clone, Copy)]
struct Resonator {
    sr: f64,
    y1: f64,
    y2: f64,
    a1: f64,
    a2: f64,
    gain: f64,
}

impl Resonator {
    fn new(sr: f64) -> Self {
        Resonator { sr, y1: 0.0, y2: 0.0, a1: 0.0, a2: 0.0, gain: 1.0 }
    }
    fn set(&mut self, freq: f64, tau: f64) {
        let w = TWO_PI * jmin(freq, self.sr * 0.45) / self.sr;
        let r = (-1.0 / (jmax(0.0005, tau) * self.sr)).exp();
        self.a1 = 2.0 * r * w.cos();
        self.a2 = -r * r;
        self.gain = w.sin(); // unit-ish peak whatever the frequency
    }
    #[inline(always)]
    fn process(&mut self, x: f64) -> f64 {
        let y = x * self.gain + self.a1 * self.y1 + self.a2 * self.y2;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// Topology-preserving SVF, bandpass output; stable up to the hi-hat's 8 kHz.
#[derive(Clone, Copy)]
struct BandPass {
    ic1: f64,
    ic2: f64,
    a1: f64,
    a2: f64,
    a3: f64,
    k: f64,
}

impl BandPass {
    fn new() -> Self {
        BandPass { ic1: 0.0, ic2: 0.0, a1: 0.0, a2: 0.0, a3: 0.0, k: 1.0 }
    }
    fn set(&mut self, sr: f64, freq: f64, q: f64) {
        let g = (std::f64::consts::PI * jmin(jmax(freq, 10.0), sr * 0.45) / sr).tan();
        self.k = 1.0 / jmax(0.5, q);
        self.a1 = 1.0 / (1.0 + g * (g + self.k));
        self.a2 = g * self.a1;
        self.a3 = g * self.a2;
    }
    #[inline(always)]
    fn process(&mut self, x: f64) -> f64 {
        let v3 = x - self.ic2;
        let v1 = self.a1 * self.ic1 + self.a2 * v3;
        let v2 = self.ic2 + self.a2 * self.ic1 + self.a3 * v3;
        self.ic1 = 2.0 * v1 - self.ic1;
        self.ic2 = 2.0 * v2 - self.ic2;
        v1
    }
}

// ─── A voice ────────────────────────────────────────────────────────────────

struct Voice {
    sr: f64,
    id: usize,
    spec: Spec,
    res: Resonator,
    res2: Resonator,
    bp: BandPass,
    bp2: BandPass,
    active: bool,
    n: f64,
    life: f64, // samples until the voice is retired
    env: f64,
    env_mul: f64,
    vel: f64,
    gate: f64,  // guiro: samples the scrape still lasts
    pulse: f64, // ratchets: samples until the next tick
    period: f64,
    seed: u32,
    lp: f64, // click low-pass
    dc_x: f64,
    dc_y: f64,
    trim: f64,
    pitch: f64,
    tick_k: f64, // service trim: quijada / guiro resonance
}

impl Voice {
    fn new(sr: f64, id: usize) -> Self {
        let mut v = Voice {
            sr,
            id,
            spec: SPEC[id],
            res: Resonator::new(sr),
            res2: Resonator::new(sr),
            bp: BandPass::new(),
            bp2: BandPass::new(),
            active: false,
            n: 0.0,
            life: 0.0,
            env: 0.0,
            env_mul: 1.0,
            vel: 0.0,
            gate: 0.0,
            pulse: 0.0,
            period: 1.0,
            // 0x2545F491 ^ (name.length * 7919): positive, so the int32 is the u32.
            seed: 0x2545_F491 ^ (VOICE_NAMES[id].len() as u32 * 7919),
            lp: 0.0,
            dc_x: 0.0,
            dc_y: 0.0,
            trim: 1.0,
            pitch: 1.0,
            tick_k: 1.0,
        };
        v.retune();
        v
    }

    fn retune(&mut self) {
        let s = self.spec;
        let tau = s.t20 / LN10;
        let sr = self.sr;
        match s.kind {
            Kind::Drum => {
                self.res.set(s.f, tau);
                if s.body != 0.0 {
                    self.res2.set(s.body, or(s.body_t20, s.t20) / LN10);
                }
                self.life = js_round((tau * 7.0 + 0.01) * sr);
            }
            Kind::Bell => {
                self.res.set(s.f, tau);
                self.res2.set(s.f2, tau * or(s.t2, 0.4));
                self.life = js_round((tau * 7.0 + 0.01) * sr);
            }
            Kind::Noise => {
                self.bp.set(sr, s.f, s.q);
                if s.f2 != 0.0 {
                    self.bp2.set(sr, s.f2, or(s.q2, s.q));
                }
                if s.body != 0.0 {
                    self.res.set(s.body, if s.body_t20 != 0.0 { s.body_t20 / LN10 } else { 0.012 });
                }
                self.env_mul = (-1.0 / (tau * sr)).exp();
                self.life = js_round(tau * 7.0 * sr);
            }
            Kind::Ratchet => {
                // A bandpass rather than a struck resonator: the recordings have no
                // low end under the ticks, and a two-pole lets the pulse train's own
                // 65 Hz harmonics through at -22 dB.
                self.bp.set(sr, s.f * self.pitch, or(s.q, 4.0));
                self.tick_k = if s.tick_lp != 0.0 { 1.0 - (-TWO_PI * s.tick_lp / sr).exp() } else { 1.0 };
                self.period = jmax(1.0, js_round(sr / s.rate));
                self.env_mul = if tau > 0.0 { (-1.0 / (tau * sr)).exp() } else { 1.0 };
                self.life = if tau > 0.0 { js_round(tau * 7.0 * sr) } else { 0.0 };
            }
        }
    }

    /// Strike. `gate_samples` is the guiro's scrape length.
    fn trigger(&mut self, vel: f64, gate_samples: f64) {
        self.active = true;
        self.n = 0.0;
        self.vel = vel;
        self.env = 1.0;
        self.gate = gate_samples;
        self.pulse = 0.0;
        self.lp = 0.0;
        // The resonators are NOT reset: a drum struck while still ringing adds
        // the new hit to the old one, as a circuit would.
    }

    #[inline(always)]
    fn noise(&mut self) -> f64 {
        self.seed = self.seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        self.seed as f64 / 2147483648.0 - 1.0
    }

    #[inline(always)]
    fn process(&mut self) -> f64 {
        if !self.active {
            return 0.0;
        }
        let s = self.spec;
        let imp = if self.n == 0.0 { 1.0 } else { 0.0 };
        let mut out;
        match s.kind {
            Kind::Drum => {
                let y = self.res.process(imp);
                // The transistor stage after the network clips one half harder: a
                // little second harmonic, and a DC term the blocker removes.
                let mut sat = fast_tanh(y * s.drive + y * y * 0.3 * (s.drive - 1.0));
                if s.body != 0.0 {
                    sat += self.res2.process(imp) * or(s.body_mix, 0.5);
                }
                let blocked = sat - self.dc_x + 0.998 * self.dc_y;
                self.dc_x = sat;
                self.dc_y = blocked;
                // The trigger pulse itself leaks through as a short tick.
                self.lp += (imp - self.lp) * 0.25;
                out = blocked + self.lp * s.click;
            }
            Kind::Bell => {
                let y = self.res.process(imp) * 0.75 + self.res2.process(imp) * or(s.mix2, 0.45);
                out = fast_tanh(y * or(s.drive, 1.6));
            }
            Kind::Noise => {
                let x = self.noise() * self.env;
                out = self.bp.process(x);
                if s.f2 != 0.0 {
                    // `s.mix2` read bare in the JS: no noise row has f2.
                    out += self.bp2.process(x) * s.mix2;
                }
                if s.body != 0.0 {
                    out += self.res.process(imp) * or(s.body_mix, 0.28);
                }
                self.env *= self.env_mul;
            }
            Kind::Ratchet => {
                let mut tick = 0.0;
                let running = if s.t20 > 0.0 { true } else { self.gate > 0.0 };
                if running && self.pulse <= 0.0 {
                    tick = self.env;
                    // A jawbone's rattle is not a metronome: the recording's ticks
                    // wander by a third of their spacing. Deterministic per voice.
                    self.pulse = if s.jitter != 0.0 {
                        js_round(self.period * (1.0 + s.jitter * self.noise()))
                    } else {
                        self.period
                    };
                }
                self.pulse -= 1.0;
                if self.gate > 0.0 {
                    self.gate -= 1.0;
                }
                // The tick itself is softer than a one-sample impulse: round it off.
                self.lp += (tick - self.lp) * self.tick_k;
                out = self.bp.process(if s.tick_lp != 0.0 { self.lp } else { tick });
                self.env *= self.env_mul;
            }
        }
        self.n += 1.0;
        let end = if s.kind == Kind::Ratchet && s.t20 == 0.0 {
            self.gate <= 0.0 && self.n > self.period * 2.0 && self.pulse < -self.sr * 0.02
        } else {
            self.n > self.life
        };
        if end {
            self.active = false;
        }
        out * self.vel * self.trim * (s.out / OUT_REF) / CAL[self.id]
    }
}

// ─── The rhythm box ─────────────────────────────────────────────────────────

const NUM_KEYS: usize = 10;
const MAX_PENDING: usize = 64;

/// One voice's merged hit list: `{ voice, pos: number[], gate: number[] | null }`.
struct Part {
    voice: usize,
    gated: bool,
    pos: Vec<f64>,
    gate: Vec<f64>,
}

pub struct MiniPops {
    sr: f64,
    voices: Vec<Voice>,

    keys: [u8; NUM_KEYS],
    section: u8,
    tempo: f64,
    volume: f64,
    balance: f64,
    extra_qu: f64,
    extra_gu: f64,
    extra_ta: f64,

    // The merged pattern of the keys that are down.
    len: f64,
    div: f64,
    parts: Vec<Part>,
    samples_per_step: f64,

    playing: bool,
    step: f64,
    counter: f64,     // samples until the next step
    start_delay: f64, // samples until the clock may start
    /// A `play` message's `startTime`, waiting for the next block's clock.
    start_at: Option<f64>,
    pend_voice: [u8; MAX_PENDING],
    pend_at: [i32; MAX_PENDING],
    pend_gate: [i32; MAX_PENDING],
    pend_count: usize,
    hit_mask: i32,

    bal_lp: f64,
}

impl MiniPops {
    fn timing(&mut self) {
        self.samples_per_step = self.sr * 60.0 / (self.tempo * self.div);
    }

    fn add(parts: &mut Vec<Part>, len: f64, voice: usize, pos: &[f64], gate: Option<&[f64]>) {
        let gated = gate.is_some();
        let pi = match parts.iter().position(|x| x.voice == voice && x.gated == gated) {
            Some(i) => i,
            None => {
                parts.push(Part { voice, gated, pos: Vec::new(), gate: Vec::new() });
                parts.len() - 1
            }
        };
        let p = &mut parts[pi];
        for (i, &x) in pos.iter().enumerate() {
            if x >= len || p.pos.contains(&x) {
                continue;
            }
            p.pos.push(x);
            if let Some(g) = gate {
                p.gate.push(g[i]);
            }
        }
    }

    /// Merge the rhythms of every key that is down into one part list. Keys
    /// pressed together OR their pulses, as the diode matrix does; a 12-step
    /// key puts the counter in 12-step mode for all of them.
    fn rebuild(&mut self) {
        let row = if self.section == 1 { &RHYTHMS_B } else { &RHYTHMS_A };
        let (mut len, mut div) = (16.0, 2.0);
        for k in 0..NUM_KEYS {
            if self.keys[k] != 0 {
                if row[k].len == 12.0 {
                    len = 12.0;
                }
                if row[k].div == 3.0 {
                    div = 3.0;
                }
            }
        }
        let mut parts = Vec::new();
        for k in 0..NUM_KEYS {
            if self.keys[k] != 0 {
                for &(voice, pos) in row[k].parts {
                    Self::add(&mut parts, len, voice, pos, None);
                }
            }
        }
        // EXTRA[`${len}/${div}`]: a 3-per-beat rhythm is always a 12-step one.
        let ex = if len == 16.0 {
            &EXTRA_16_2
        } else if div == 3.0 {
            &EXTRA_12_3
        } else {
            &EXTRA_12_2
        };
        Self::add(&mut parts, len, TA, ex.ta, None);
        Self::add(&mut parts, len, QU, ex.qu, None);
        let mut gp = [0.0f64; 16];
        let mut gl = [0.0f64; 16];
        for (i, g) in ex.gu.iter().enumerate() {
            gp[i] = g.0;
            gl[i] = g.1;
        }
        let n = ex.gu.len();
        Self::add(&mut parts, len, GU, &gp[..n], Some(&gl[..n]));
        self.parts = parts;
        self.len = len;
        self.div = div;
        self.timing();
        if self.step >= len {
            self.step = 0.0;
        }
    }

    fn hit(&mut self, voice: usize, gate_samples: f64) {
        // The additional rhythms play at their slider's level; at zero they are off.
        let mut vel = 1.0;
        let extra = match voice {
            QU => Some(self.extra_qu),
            GU => Some(self.extra_gu),
            TA => Some(self.extra_ta),
            _ => None,
        };
        if let Some(e) = extra {
            vel = e;
            if vel <= 0.001 {
                return;
            }
        }
        self.voices[voice].trigger(vel, gate_samples);
        self.hit_mask |= 1 << voice;
    }

    /// Fire this step's hits; hits between steps go into the pending list.
    fn step_hits(&mut self) {
        let sps = self.samples_per_step;
        for i in 0..self.parts.len() {
            for j in 0..self.parts[i].pos.len() {
                let p = &self.parts[i];
                let pos = p.pos[j];
                let whole = pos.floor();
                if whole != self.step {
                    continue;
                }
                let voice = p.voice;
                let gate = if p.gated { js_round(p.gate[j] * sps) } else { 0.0 };
                let frac = pos - whole;
                if frac == 0.0 {
                    self.hit(voice, gate);
                } else if self.pend_count < MAX_PENDING {
                    let k = self.pend_count;
                    self.pend_count += 1;
                    self.pend_voice[k] = voice as u8;
                    self.pend_at[k] = to_int32(js_round(frac * sps));
                    self.pend_gate[k] = to_int32(gate);
                }
            }
        }
    }

    fn param(&mut self, name: &str, value: &Value) {
        if let Some(rest) = name.strip_prefix("key.") {
            let k = parse_int(rest);
            if k >= 0.0 && k < NUM_KEYS as f64 {
                self.keys[k as usize] = if value.truthy() { 1 } else { 0 };
                self.rebuild();
            }
        } else if name == "section" {
            let b = match value {
                Value::Num(n) => *n == 1.0,
                Value::Str(s) => s == "1" || s == "b",
                Value::Bool(b) => *b,
                _ => false,
            };
            self.section = if b { 1 } else { 0 };
            self.rebuild();
        } else if name == "tempo" {
            self.tempo = jmax(20.0, jmin(300.0, value.num()));
            self.timing();
        } else if name == "volume" {
            self.volume = value.num();
        } else if name == "balance" {
            self.balance = value.num();
        } else if name == "quijada" {
            self.extra_qu = value.num();
        } else if name == "guiro" {
            self.extra_gu = value.num();
        } else if name == "tambourine" {
            self.extra_ta = value.num();
        } else if let Some(v) = name.strip_prefix("trim.") {
            if let Some(v) = voice_by_name(v) {
                self.voices[v].trim = value.num();
            }
        } else if name == "quijadaPitch" {
            self.voices[QU].pitch = value.num();
            self.voices[QU].retune();
        } else if name == "guiroPitch" {
            self.voices[GU].pitch = value.num();
            self.voices[GU].retune();
        }
    }

    /// `voices[v].trigger(...)` from a message, for a `v` the JS can index.
    fn audition(&mut self, v: f64, vel: f64) {
        if !(v >= 0.0 && v < NUM_VOICES as f64 && v == v.trunc()) {
            return; // the JS throws reading voices[v] (or skips it) here
        }
        let v = v as usize;
        let gate = if v == GU { js_round(self.sr * 0.25) } else { 0.0 };
        self.voices[v].trigger(vel, gate);
        self.hit_mask |= 1 << v;
    }
}

impl Engine for MiniPops {
    fn new(sr: f64) -> Self {
        let mut m = MiniPops {
            sr,
            voices: (0..NUM_VOICES).map(|i| Voice::new(sr, i)).collect(),
            keys: [0; NUM_KEYS],
            section: 0,
            tempo: 120.0,
            volume: 0.8,
            balance: 0.5,
            extra_qu: 0.0,
            extra_gu: 0.0,
            extra_ta: 0.0,
            len: 16.0,
            div: 2.0,
            parts: Vec::new(),
            samples_per_step: 0.0,
            playing: false,
            step: 0.0,
            counter: 0.0,
            start_delay: 0.0,
            start_at: None,
            pend_voice: [0; MAX_PENDING],
            pend_at: [0; MAX_PENDING],
            pend_gate: [0; MAX_PENDING],
            pend_count: 0,
            hit_mask: 0,
            bal_lp: 0.0,
        };
        m.timing();
        m
    }

    fn message(&mut self, msg: &Value, _out: &mut Outbox) {
        match msg.get("type").str_or("") {
            "param" => {
                if let Some(name) = msg.get("param").as_str() {
                    self.param(name, msg.get("value"));
                }
            }
            "preset" => {
                let p = msg.get("params");
                if p.fields().iter().any(|(k, _)| k.starts_with("key.")) {
                    self.keys = [0; NUM_KEYS];
                }
                for (k, v) in p.fields() {
                    self.param(k, v);
                }
                self.rebuild();
            }
            "play" => {
                if let Value::Num(bpm) = msg.get("bpm") {
                    self.tempo = *bpm;
                    self.timing();
                }
                // `Math.max(0, Math.round((startTime - currentTime) * sr))`,
                // finished in process() where the clock is known.
                match msg.get("startTime") {
                    Value::Num(t) => self.start_at = Some(*t),
                    _ => {
                        self.start_at = None;
                        self.start_delay = 0.0;
                    }
                }
                self.playing = true;
                self.step = 0.0;
                self.counter = 0.0;
                self.pend_count = 0;
            }
            "stop" => {
                self.playing = false;
                self.pend_count = 0;
            }
            "trigger" => {
                let v = match msg.get("voice") {
                    Value::Str(s) => voice_by_name(s).map(|i| i as f64).unwrap_or(f64::NAN),
                    Value::Num(n) => *n,
                    _ => f64::NAN,
                };
                let vel = num_nullish(msg.get("velocity"), 1.0);
                self.audition(v, vel);
            }
            "noteOn" => {
                let n = NUM_VOICES as f64;
                let v = ((num_nullish(msg.get("note"), 36.0) - 36.0) % n + n) % n;
                let vel = jmin(1.0, num_nullish(msg.get("velocity"), 100.0) / 100.0);
                self.audition(v, vel);
            }
            _ => {}
        }
    }

    fn process(&mut self, l: &mut [f32], r: &mut [f32], ctx: &Ctx, out: &mut Outbox) {
        if let Some(t) = self.start_at.take() {
            self.start_delay = jmax(0.0, js_round((t - ctx.current_time) * self.sr));
        }
        let n = l.len();
        // Tone balance: a one-pole split at 800 Hz, lows down and highs up as the
        // slider rises; centre is flat.
        let k_bal = 1.0 - (-TWO_PI * 800.0 / self.sr).exp();
        let lo_g = 1.3 - 0.6 * self.balance;
        let hi_g = 0.4 + 1.2 * self.balance;
        let vol = self.volume * 0.55;

        for i in 0..n {
            // Hits booked for between the steps. Counted down before this
            // sample's step is read, so a hit booked N samples ahead lands N
            // samples later, not N - 1.
            let mut k = 0usize;
            while k < self.pend_count {
                // `--pendAt[k] <= 0` compares the unwrapped new value and
                // stores it ToInt32'd.
                let nv = self.pend_at[k] as i64 - 1;
                self.pend_at[k] = nv as i32;
                if nv <= 0 {
                    self.hit(self.pend_voice[k] as usize, self.pend_gate[k] as f64);
                    self.pend_count -= 1;
                    let last = self.pend_count;
                    self.pend_voice[k] = self.pend_voice[last];
                    self.pend_at[k] = self.pend_at[last];
                    self.pend_gate[k] = self.pend_gate[last];
                    // k-- then k++: look at the moved entry next
                } else {
                    k += 1;
                }
            }
            if self.playing {
                if self.start_delay > 0.0 {
                    self.start_delay -= 1.0;
                } else {
                    if self.counter <= 1e-6 {
                        self.step_hits();
                        out.msg("step").num("step", self.step).num("len", self.len).num("div", self.div).end();
                        self.counter += self.samples_per_step;
                        self.step = (self.step + 1.0) % self.len;
                    }
                    self.counter -= 1.0;
                }
            }

            let mut mix = 0.0;
            for v in self.voices.iter_mut() {
                mix += v.process();
            }

            self.bal_lp += (mix - self.bal_lp) * k_bal;
            let y = self.bal_lp * lo_g + (mix - self.bal_lp) * hi_g;
            // The machine is mono; the output stage rounds the loudest peaks.
            let s = fast_tanh(y * vol) as f32;
            l[i] = s;
            r[i] = s;
        }
        if self.hit_mask != 0 {
            out.msg("hits").num("mask", self.hit_mask as f64).end();
            self.hit_mask = 0;
        }
    }
}

export_engine!(MiniPops);
