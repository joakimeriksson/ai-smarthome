//! Port of `synthex/packages/engine/src/dsp/polyblep.ts`.
//!
//! PolyBLEP-corrected oscillators (saw, square with PWM, triangle, sine) with
//! band-limited hard sync.
//! Reference: Välimäki & Huovilainen, "Antialiasing Oscillators in Subtractive Synthesis".
//!
//! All oscillators expose a stateful `next(dt)` returning the next sample in
//! [-1, 1]. dt = freq / sampleRate; clamp the caller side to keep the
//! BLEP correction window valid (roughly dt < 0.4).
//!
//! Discontinuities are corrected with the two-sample PolyBLEP. For a step of
//! size A at time τ samples after the current sample (0 < τ <= 1), the current
//! sample gets A * stepBefore(τ) and the next one A * stepAfter(1 - τ). A
//! slope change of S (per sample) gets the integrated form, slopeBefore /
//! slopeAfter (PolyBLAMP), which the triangle's corners and every sync reset
//! need.
//!
//! The TS's abstract `SyncedOsc` base is [`Core`] here, with each shape's
//! `value` / `slope` passed to [`Core::apply_sync`] as closures (static
//! dispatch).

use std::f64::consts::PI;

#[inline]
fn step_before(tau: f64) -> f64 {
    let u = 1.0 - tau;
    u * u / 2.0
}
#[inline]
fn step_after(t: f64) -> f64 {
    let u = 1.0 - t;
    -u * u / 2.0
}
#[inline]
fn slope_before(tau: f64) -> f64 {
    let u = 1.0 - tau;
    u * u * u / 6.0
}
#[inline]
fn slope_after(t: f64) -> f64 {
    let u = 1.0 - t;
    -u * u * u / 6.0
}

#[inline]
fn frac(x: f64) -> f64 {
    x - x.floor()
}

/// An oscillator with a phase in [0, 1) that a master can hard-sync (`PhaseOsc`).
///
/// `sync(tau)` is called before this sample's `next()` when the master wraps
/// τ samples (0 < τ <= 1) after the current sample: the slave then plays its
/// naive value for this sample, jumps to phase (1 - τ) · dt for the next one,
/// and spreads the jump's step and slope change over the two samples with
/// the PolyBLEP / PolyBLAMP residuals above. The hardware's slave is a saw
/// core reset by the master's edge, so a synced triangle restarts from its
/// trough with a step, which is what gives sync its edge; an integrated
/// triangle only bends there and drifts to a DC offset (Metallic, slot 13,
/// before 2026-10-31).
#[derive(Default)]
pub struct Core {
    pub phase: f64,
    /// True when the last `next()` crossed the end of a cycle.
    pub wrapped: bool,
    /// Time in samples until the pending sync reset, < 0 when none.
    sync_tau: f64,
    /// Residual owed to the sample after a sync reset, and whether that sample skips its own wrap residual.
    pending: f64,
    after_sync: bool,
}

impl Core {
    fn new() -> Self {
        Core { phase: 0.0, wrapped: false, sync_tau: -1.0, pending: 0.0, after_sync: false }
    }

    pub fn reset(&mut self, phase: f64) {
        self.phase = phase;
        self.wrapped = false;
        self.sync_tau = -1.0;
        self.pending = 0.0;
        self.after_sync = false;
    }

    pub fn sync(&mut self, tau: f64) {
        self.sync_tau = if tau < 0.0 {
            0.0
        } else if tau > 1.0 {
            1.0
        } else {
            tau
        };
    }

    /// Handles a pending sync for this sample: returns the residual to add to
    /// the naive output at `self.phase`, moves the phase to where the restarted
    /// cycle is at the next sample, and books the next sample's residual.
    #[inline]
    fn apply_sync(&mut self, dt: f64, value: impl Fn(f64) -> f64, slope: impl Fn(f64) -> f64) -> f64 {
        let tau = self.sync_tau;
        self.sync_tau = -1.0;
        let at_reset = frac(self.phase + tau * dt); // where the free-running cycle would have been
        let a = value(0.0) - value(at_reset); // the step
        let s = (slope(0.0) - slope(at_reset)) * dt; // the slope change, per sample
        self.pending = a * step_after(1.0 - tau) + s * slope_after(1.0 - tau);
        self.after_sync = true;
        self.phase = (1.0 - tau) * dt;
        self.wrapped = false;
        a * step_before(tau) + s * slope_before(tau)
    }

    /// Advances the phase for the next sample when no sync intervened.
    #[inline]
    fn advance(&mut self, dt: f64) {
        self.phase += dt;
        if self.phase >= 1.0 {
            self.phase -= 1.0;
            self.wrapped = true;
        } else {
            self.wrapped = false;
        }
    }
}

pub struct PolyBlepSaw {
    pub c: Core,
}

impl PolyBlepSaw {
    pub fn new() -> Self {
        PolyBlepSaw { c: Core::new() }
    }

    #[inline]
    pub fn next(&mut self, dt: f64) -> f64 {
        let c = &mut self.c;
        let ph = c.phase;
        let mut saw = 2.0 * ph - 1.0;
        let syncing = c.sync_tau >= 0.0;
        // Own wrap (step -2): the sample before it, unless a sync reset comes first.
        if ph > 1.0 - dt && (!syncing || (1.0 - ph) / dt < c.sync_tau) {
            saw -= 2.0 * step_before((1.0 - ph) / dt);
        }
        // The sample after it, unless this cycle was started by a sync (then `pending` has it).
        if c.after_sync {
            saw += c.pending;
            c.after_sync = false;
        } else if ph < dt {
            saw -= 2.0 * step_after(ph / dt);
        }
        if syncing {
            saw += c.apply_sync(dt, |p| 2.0 * p - 1.0, |_| 2.0);
        } else {
            c.advance(dt);
        }
        saw
    }
}

/// Square / pulse with variable PWM: +1 for phase < pwm, -1 after. Steps of
/// +2 at the wrap and -2 at the duty edge, each BLEP-corrected.
/// `pwm` is the duty cycle in [0.05, 0.95] — caller clamps.
pub struct PolyBlepSquare {
    pub c: Core,
    pwm: f64,
    /// With `next(dt, pwm, true)`: the same cycle's pulse of width 1 - pwm, i.e. this pulse mirrored in
    /// time and inverted. The Synthex's ring modulator switches between the two (see VoiceCore).
    pub mirror: f64,
    pending_mirror: f64,
}

impl PolyBlepSquare {
    pub fn new() -> Self {
        PolyBlepSquare { c: Core::new(), pwm: 0.5, mirror: 0.0, pending_mirror: 0.0 }
    }

    pub fn reset(&mut self, phase: f64) {
        self.c.reset(phase);
        self.pending_mirror = 0.0;
    }

    /// The pulse of width w from this oscillator's phase, before `next()` moves it.
    #[inline]
    fn companion(&mut self, dt: f64, w: f64) -> f64 {
        let ph = self.c.phase;
        let mut s = if ph < w { 1.0 } else { -1.0 };
        let tau = self.c.sync_tau;
        let syncing = tau >= 0.0;
        let tau_wrap = (1.0 - ph) / dt;
        let tau_edge = (w - ph) / dt;
        if ph > 1.0 - dt && (!syncing || tau_wrap < tau) {
            s += 2.0 * step_before(tau_wrap);
        }
        if ph < w && tau_edge < 1.0 && (!syncing || tau_edge < tau) {
            s -= 2.0 * step_before(tau_edge);
        }
        if self.c.after_sync {
            s += self.pending_mirror;
        } else if ph < dt {
            s += 2.0 * step_after(ph / dt);
        }
        if ph >= w && ph < w + dt {
            s -= 2.0 * step_after((ph - w) / dt);
        }
        if syncing {
            let a = 1.0 - (if frac(ph + tau * dt) < w { 1.0 } else { -1.0 });
            self.pending_mirror = a * step_after(1.0 - tau);
            s += a * step_before(tau);
        }
        s
    }

    #[inline]
    pub fn next(&mut self, dt: f64, pwm: f64, with_mirror: bool) -> f64 {
        if with_mirror {
            self.mirror = self.companion(dt, 1.0 - pwm);
        }
        self.pwm = pwm;
        let c = &mut self.c;
        let ph = c.phase;
        let mut s = if ph < pwm { 1.0 } else { -1.0 };
        let syncing = c.sync_tau >= 0.0;
        let tau_wrap = (1.0 - ph) / dt;
        let tau_edge = (pwm - ph) / dt;
        if ph > 1.0 - dt && (!syncing || tau_wrap < c.sync_tau) {
            s += 2.0 * step_before(tau_wrap);
        }
        if ph < pwm && tau_edge < 1.0 && (!syncing || tau_edge < c.sync_tau) {
            s -= 2.0 * step_before(tau_edge);
        }
        if c.after_sync {
            s += c.pending;
            c.after_sync = false;
        } else if ph < dt {
            s += 2.0 * step_after(ph / dt);
        }
        if ph >= pwm && ph < pwm + dt {
            s -= 2.0 * step_after((ph - pwm) / dt);
        }
        if syncing {
            s += c.apply_sync(dt, |p| if p < pwm { 1.0 } else { -1.0 }, |_| 0.0);
        } else {
            c.advance(dt);
        }
        s
    }
}

/// Triangle from the phase: -1 at the start of the cycle, +1 at the middle,
/// slopes ±4 per cycle. Its two corners are PolyBLAMP-corrected, and a sync
/// reset restarts it from -1 with a step, as the hardware's folded saw does.
pub struct PolyBlepTriangle {
    pub c: Core,
}

impl PolyBlepTriangle {
    pub fn new() -> Self {
        PolyBlepTriangle { c: Core::new() }
    }

    #[inline]
    pub fn next(&mut self, dt: f64) -> f64 {
        let c = &mut self.c;
        let ph = c.phase;
        let mut tri = 1.0 - 4.0 * (ph - 0.5).abs();
        let syncing = c.sync_tau >= 0.0;
        let s = 8.0 * dt; // slope change at the trough, per sample (-s at the peak)
        let tau_wrap = (1.0 - ph) / dt;
        let tau_peak = (0.5 - ph) / dt;
        if ph > 1.0 - dt && (!syncing || tau_wrap < c.sync_tau) {
            tri += s * slope_before(tau_wrap);
        }
        if ph < 0.5 && tau_peak < 1.0 && (!syncing || tau_peak < c.sync_tau) {
            tri -= s * slope_before(tau_peak);
        }
        if c.after_sync {
            tri += c.pending;
            c.after_sync = false;
        } else if ph < dt {
            tri += s * slope_after(ph / dt);
        }
        if ph >= 0.5 && ph < 0.5 + dt {
            tri -= s * slope_after((ph - 0.5) / dt);
        }
        if syncing {
            tri += c.apply_sync(
                dt,
                |p| 1.0 - 4.0 * (p - 0.5).abs(),
                |p| if p < 0.5 { 4.0 } else { -4.0 },
            );
        } else {
            c.advance(dt);
        }
        tri
    }
}

/// Sine. Used for "pure" waveforms in some patches (pan flutes, tremolo
/// piano). Alias-free on its own; a sync reset is a corrected step.
pub struct SineOsc {
    pub c: Core,
}

impl SineOsc {
    pub fn new() -> Self {
        SineOsc { c: Core::new() }
    }

    #[inline]
    pub fn next(&mut self, dt: f64) -> f64 {
        let c = &mut self.c;
        let mut out = (c.phase * 2.0 * PI).sin();
        if c.after_sync {
            out += c.pending;
            c.after_sync = false;
        }
        if c.sync_tau >= 0.0 {
            out += c.apply_sync(dt, |p| (p * 2.0 * PI).sin(), |p| 2.0 * PI * (p * 2.0 * PI).cos());
        } else {
            c.advance(dt);
        }
        out
    }
}
