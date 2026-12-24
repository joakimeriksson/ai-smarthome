//! Elka Synthex voice: port of the TypeScript engine in
//! `synthex/packages/engine/src/dsp/` (VoiceCore and the DSP it uses) behind
//! the message protocol of `src/worklets/voice-processor.ts`.
//!
//! One mono AudioWorkletNode per voice, registered as `synthex-voice` (the
//! shell is generated with `{ stereo: false }` and copies channel 0 only).
//! Messages: `noteOn{note,velocity}`, `noteOff`, `patch{patch: LayerPatch}`,
//! `param{path,value}` (dotted path into the patch), `joy{x,y}`, `perf{perf}`,
//! `bend{semitones}`, `lfoSync`.
//!
//! The TypeScript is the reference: `rust/tests/parity.mjs synthex` renders
//! both (the TS via its esbuild bundle in `packages/engine/dist-worklet/`)
//! over every factory patch and requires them to agree sample for sample.
//!
//! Modules mirror `src/dsp/`: [`adsr`], [`lfo`], [`noise`], [`polyblep`],
//! [`svf`] (svf.ts + filter.ts), [`voice_core`], and [`patch`] (the schema as
//! the voice reads it). [`js`] holds the JavaScript `Math` semantics they need.

// The ports keep the TS's shapes: `next()` methods like its oscillators, explicit
// comparisons where `f64::clamp` would read differently from the TS's ternaries.
#![allow(clippy::new_without_default, clippy::should_implement_trait, clippy::manual_clamp)]

pub mod adsr;
pub mod js;
pub mod lfo;
pub mod noise;
pub mod patch;
pub mod polyblep;
pub mod svf;
pub mod voice_core;

use host::{export_engine, Ctx, Engine, Outbox, Value};
use patch::{num, Performance, DEFAULT_PATCH_JSON};
use voice_core::VoiceCore;

pub struct SynthexVoice {
    core: VoiceCore,
}

impl Engine for SynthexVoice {
    fn new(sample_rate: f64) -> Self {
        let patch = host::json::parse(DEFAULT_PATCH_JSON.as_bytes()).expect("default patch is valid JSON");
        SynthexVoice { core: VoiceCore::new(sample_rate, patch) }
    }

    fn message(&mut self, msg: &Value, _out: &mut Outbox) {
        let c = &mut self.core;
        match msg.get("type").str_or("") {
            "noteOn" => c.note_on(num(msg, "note"), num(msg, "velocity")),
            "noteOff" => c.note_off(),
            "patch" => c.set_patch(msg.get("patch").clone()),
            "param" => {
                if let Some(path) = msg.get("path").as_str() {
                    let value = if msg.has("value") { Some(msg.get("value")) } else { None };
                    c.set_param(path, value);
                }
            }
            "joy" => c.set_joy(num(msg, "x"), num(msg, "y")),
            "perf" => c.set_performance(Performance::from_value(msg.get("perf"))),
            "bend" => c.set_pitch_bend(num(msg, "semitones")),
            "lfoSync" => c.sync_lfo(),
            _ => {}
        }
    }

    fn process(&mut self, l: &mut [f32], _r: &mut [f32], _ctx: &Ctx, _out: &mut Outbox) {
        self.core.render(l);
    }
}

export_engine!(SynthexVoice);

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(s: &str) -> Value {
        host::json::parse(s.as_bytes()).unwrap()
    }

    #[test]
    fn default_patch_plays_and_releases() {
        let mut e = SynthexVoice::new(48000.0);
        let mut out = Outbox::new();
        let (mut l, mut r) = (vec![0f32; 128], vec![0f32; 128]);
        let mut peak = 0f32;
        e.message(&msg(r#"{"type":"noteOn","note":69,"velocity":1}"#), &mut out);
        for _ in 0..40 {
            e.process(&mut l, &mut r, &Ctx::default(), &mut out);
            peak = l.iter().fold(peak, |a, x| a.max(x.abs()));
        }
        assert!(peak > 0.05, "peak {peak}");
        e.message(&msg(r#"{"type":"noteOff"}"#), &mut out);
        for _ in 0..2000 {
            e.process(&mut l, &mut r, &Ctx::default(), &mut out);
        }
        assert!(e.core.idle());
        assert!(l.iter().all(|x| *x == 0.0));
    }

    #[test]
    fn set_param_walks_objects_only() {
        let mut e = SynthexVoice::new(48000.0);
        let mut out = Outbox::new();
        e.message(&msg(r#"{"type":"param","path":"filter.cutoff","value":0.25}"#), &mut out);
        assert_eq!(e.core.patch.cutoff, 0.25);
        // `filter.cutoff` is a number, so the walk stops there.
        e.message(&msg(r#"{"type":"param","path":"filter.cutoff.x","value":1}"#), &mut out);
        assert_eq!(e.core.patch.cutoff, 0.25);
        e.message(&msg(r#"{"type":"param","path":"osc1.wave","value":"square"}"#), &mut out);
        assert_eq!(e.core.patch.osc1.wave, patch::Wave::Square);
        // No `value`: undefined, NaN in arithmetic.
        e.message(&msg(r#"{"type":"param","path":"mix.osc1"}"#), &mut out);
        assert!(e.core.patch.mix_osc1.is_nan());
    }
}
