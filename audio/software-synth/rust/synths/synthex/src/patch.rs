//! The parts of `synthex/packages/engine/src/patch.ts` (the `LayerPatch`
//! schema, PLAN.md §4) that the voice reads, plus the worklet's
//! `defaultPatch()` from `worklets/voice-processor.ts`.
//!
//! The TS voice keeps the patch as a plain object and `setParam` writes into
//! it by dotted path, so the source of truth here is the same JSON tree
//! ([`PatchTree`]); after every `patch` / `param` message it is read into the
//! typed [`LayerPatch`] that `render` uses, outside the audio loop. Reading
//! follows JavaScript: a missing field is `undefined`, i.e. NaN in arithmetic
//! and falsy as a flag; flags use truthiness; string enums compare with `===`
//! (anything else is `Other`).
//!
//! Not reproduced: a *string* in a numeric field (JS `+` would concatenate
//! it; here it is `Number(x)`), and a missing intermediate object (JS throws).

use crate::adsr::AdsrParams;
use host::Value;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wave {
    Triangle,
    Sawtooth,
    Square,
    Sine,
    Noise,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FilterMode {
    Lp24,
    Lp12,
    Bp12,
    Bp6,
    Hp12,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LfoShape {
    Tri,
    Square,
    SampleHold,
    Random,
    Ramp,
    RampDown,
    SquareUni,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GlideMode {
    Off,
    Glide,
    Portamento,
    Other,
}

#[derive(Clone, Copy, Debug)]
pub struct OscParams {
    pub wave: Wave,
    pub octave: f64,
    pub pwm: f64,
    /// OSC2 only (NaN on OSC1, which has none).
    pub detune: f64,
    /// OSC2 only.
    pub sync: bool,
    pub glide_amount: f64,
    pub glide_speed: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct LfoParams {
    pub shape: LfoShape,
    pub rate: f64,
    pub sync: bool,
    pub delay: f64,
    // Synthex split-depth routing. Multipliers applied on top of the per-slot
    // mod-matrix amounts: depthA scales pitch+PWM destinations; depthB scales
    // cutoff+amp destinations. 1 = matrix amount as-is; 0 = no contribution.
    pub depth_a: f64,
    pub depth_b: f64,
}

/// The `ModSlot`s the voice reads (`joyYToLfoFiltDepth` and `velToEnv1` are in
/// the schema but no DSP uses them).
#[derive(Clone, Copy, Debug)]
pub struct ModMatrix {
    pub lfo1_to_osc1_pitch: f64,
    pub lfo1_to_osc2_pitch: f64,
    pub lfo1_to_cutoff: f64,
    pub lfo1_to_osc1_pwm: f64,
    pub lfo1_to_osc2_pwm: f64,
    pub lfo1_to_amp: f64,
    pub lfo2_to_osc1_pitch: f64,
    pub lfo2_to_osc2_pitch: f64,
    pub lfo2_to_cutoff: f64,
    pub lfo2_to_osc1_pwm: f64,
    pub lfo2_to_osc2_pwm: f64,
    pub lfo2_to_amp: f64,
    pub env1_to_cutoff: f64,
    pub env1_to_osc2_pitch: f64,
    pub joy_x_to_lfo1_depth: f64,
    pub joy_x_to_lfo2_depth: f64,
    pub joy_y_to_cutoff: f64,
    pub vel_to_amp: f64,
    pub vel_to_cutoff: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct LayerPatch {
    pub osc1: OscParams,
    pub osc2: OscParams,
    pub mix_osc1: f64,
    pub mix_osc2: f64,
    pub mix_noise: f64,
    pub noise_pink: bool,
    pub ring_mod: bool,
    /// OSC1 → OSC2 PWM
    pub cross_mod: f64,
    /// OSC2 → OSC1 PWM (the other direction)
    pub cross_mod2: f64,
    pub filter_mode: FilterMode,
    pub cutoff: f64,
    pub resonance: f64,
    pub env_amount: f64,
    pub key_track: f64,
    pub env_filter: AdsrParams,
    pub env_amp: AdsrParams,
    pub lfo1: LfoParams,
    pub lfo2: LfoParams,
    pub mm: ModMatrix,
    pub glide_time: f64,
    pub glide_amount: f64,
    pub glide_mode: GlideMode,
    pub glide_osc1: bool,
    pub glide_osc2: bool,
    /// false = legato (skip env retrigger when sustaining)
    pub multi_trigger: bool,
}

/// `obj[key]` read as a number: `undefined` (absent, or `obj` not an object) is NaN.
pub fn num(obj: &Value, key: &str) -> f64 {
    if obj.has(key) {
        obj.get(key).num()
    } else {
        f64::NAN
    }
}

fn flag(obj: &Value, key: &str) -> bool {
    obj.get(key).truthy()
}

fn wave(v: &Value) -> Wave {
    match v.as_str() {
        Some("triangle") => Wave::Triangle,
        Some("sawtooth") => Wave::Sawtooth,
        Some("square") => Wave::Square,
        Some("sine") => Wave::Sine,
        Some("noise") => Wave::Noise,
        _ => Wave::Other,
    }
}

fn filter_mode(v: &Value) -> FilterMode {
    match v.as_str() {
        Some("lp24") => FilterMode::Lp24,
        Some("lp12") => FilterMode::Lp12,
        Some("bp12") => FilterMode::Bp12,
        Some("bp6") => FilterMode::Bp6,
        Some("hp12") => FilterMode::Hp12,
        _ => FilterMode::Other,
    }
}

fn lfo_shape(v: &Value) -> LfoShape {
    match v.as_str() {
        Some("tri") => LfoShape::Tri,
        Some("square") => LfoShape::Square,
        Some("sample-hold") => LfoShape::SampleHold,
        Some("random") => LfoShape::Random,
        Some("ramp") => LfoShape::Ramp,
        Some("ramp-down") => LfoShape::RampDown,
        Some("square-uni") => LfoShape::SquareUni,
        _ => LfoShape::Other,
    }
}

fn glide_mode(v: &Value) -> GlideMode {
    match v.as_str() {
        Some("off") => GlideMode::Off,
        Some("glide") => GlideMode::Glide,
        Some("portamento") => GlideMode::Portamento,
        _ => GlideMode::Other,
    }
}

fn osc(v: &Value) -> OscParams {
    let g = v.get("glide");
    OscParams {
        wave: wave(v.get("wave")),
        octave: num(v, "octave"),
        pwm: num(v, "pwm"),
        detune: num(v, "detune"),
        sync: flag(v, "sync"),
        glide_amount: num(g, "amount"),
        glide_speed: num(g, "speed"),
    }
}

fn adsr(v: &Value) -> AdsrParams {
    AdsrParams { a: num(v, "a"), d: num(v, "d"), s: num(v, "s"), r: num(v, "r") }
}

fn lfo(v: &Value) -> LfoParams {
    LfoParams {
        shape: lfo_shape(v.get("shape")),
        rate: num(v, "rate"),
        sync: flag(v, "sync"),
        delay: num(v, "delay"),
        depth_a: num(v, "depthA"),
        depth_b: num(v, "depthB"),
    }
}

impl LayerPatch {
    pub fn from_value(p: &Value) -> Self {
        let mix = p.get("mix");
        let f = p.get("filter");
        let m = p.get("modMatrix");
        let g = p.get("glide");
        LayerPatch {
            osc1: osc(p.get("osc1")),
            osc2: osc(p.get("osc2")),
            mix_osc1: num(mix, "osc1"),
            mix_osc2: num(mix, "osc2"),
            mix_noise: num(mix, "noise"),
            noise_pink: mix.get("noiseColor").as_str() == Some("pink"),
            ring_mod: flag(mix, "ringMod"),
            cross_mod: num(mix, "crossMod"),
            cross_mod2: num(mix, "crossMod2"),
            filter_mode: filter_mode(f.get("mode")),
            cutoff: num(f, "cutoff"),
            resonance: num(f, "resonance"),
            env_amount: num(f, "envAmount"),
            key_track: num(f, "keyTrack"),
            env_filter: adsr(p.get("envFilter")),
            env_amp: adsr(p.get("envAmp")),
            lfo1: lfo(p.get("lfo1")),
            lfo2: lfo(p.get("lfo2")),
            mm: ModMatrix {
                lfo1_to_osc1_pitch: num(m, "lfo1ToOsc1Pitch"),
                lfo1_to_osc2_pitch: num(m, "lfo1ToOsc2Pitch"),
                lfo1_to_cutoff: num(m, "lfo1ToCutoff"),
                lfo1_to_osc1_pwm: num(m, "lfo1ToOsc1Pwm"),
                lfo1_to_osc2_pwm: num(m, "lfo1ToOsc2Pwm"),
                lfo1_to_amp: num(m, "lfo1ToAmp"),
                lfo2_to_osc1_pitch: num(m, "lfo2ToOsc1Pitch"),
                lfo2_to_osc2_pitch: num(m, "lfo2ToOsc2Pitch"),
                lfo2_to_cutoff: num(m, "lfo2ToCutoff"),
                lfo2_to_osc1_pwm: num(m, "lfo2ToOsc1Pwm"),
                lfo2_to_osc2_pwm: num(m, "lfo2ToOsc2Pwm"),
                lfo2_to_amp: num(m, "lfo2ToAmp"),
                env1_to_cutoff: num(m, "env1ToCutoff"),
                env1_to_osc2_pitch: num(m, "env1ToOsc2Pitch"),
                joy_x_to_lfo1_depth: num(m, "joyXToLfo1Depth"),
                joy_x_to_lfo2_depth: num(m, "joyXToLfo2Depth"),
                joy_y_to_cutoff: num(m, "joyYToCutoff"),
                vel_to_amp: num(m, "velToAmp"),
                vel_to_cutoff: num(m, "velToCutoff"),
            },
            glide_time: num(g, "time"),
            glide_amount: num(g, "amount"),
            glide_mode: glide_mode(g.get("mode")),
            glide_osc1: flag(g, "osc1"),
            glide_osc2: flag(g, "osc2"),
            multi_trigger: flag(p, "multiTrigger"),
        }
    }
}

/// The patch object as the TS holds it.
pub struct PatchTree(pub Value);

impl PatchTree {
    /// `VoiceCore.setParam`'s walk: descend while the next segment is a
    /// (truthy) object, give up otherwise, then assign the last segment.
    /// `value: None` is `undefined` (a message without `value`).
    pub fn set_path(&mut self, path: &str, value: Option<&Value>) {
        let segs: Vec<&str> = path.split('.').collect();
        let Some((last, walk)) = segs.split_last() else { return };
        let mut target = &mut self.0;
        for seg in walk {
            match field_mut(target, seg) {
                Some(next @ Value::Obj(_)) => target = next,
                _ => return,
            }
        }
        let Value::Obj(fields) = target else { return };
        match value {
            Some(v) => match fields.iter_mut().rev().find(|(k, _)| k == last) {
                Some((_, slot)) => *slot = v.clone(),
                None => fields.push((last.to_string(), v.clone())),
            },
            // Assigning `undefined` reads back like an absent field.
            None => fields.retain(|(k, _)| k != last),
        }
    }
}

fn field_mut<'a>(v: &'a mut Value, key: &str) -> Option<&'a mut Value> {
    match v {
        Value::Obj(fields) => fields.iter_mut().rev().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

/// `defaultPatch()` of worklets/voice-processor.ts: what a voice plays before
/// its first `patch` message.
pub const DEFAULT_PATCH_JSON: &str = r#"{
  "osc1": { "wave": "sawtooth", "octave": 0, "pwm": 0.5, "glide": { "amount": 0, "speed": 0.05 } },
  "osc2": { "wave": "sawtooth", "octave": 0, "detune": 0, "pwm": 0.5, "sync": false, "glide": { "amount": 0, "speed": 0.05 } },
  "mix": { "osc1": 0.5, "osc2": 0.5, "noise": 0, "noiseColor": "white", "ringMod": false, "crossMod": 0, "crossMod2": 0 },
  "filter": { "mode": "lp24", "cutoff": 0.6, "resonance": 0.2, "envAmount": 0.3, "keyTrack": 0.5 },
  "envFilter": { "a": 0.005, "d": 0.4, "s": 0.4, "r": 0.3 },
  "envAmp": { "a": 0.005, "d": 0.2, "s": 0.8, "r": 0.3 },
  "lfo1": { "shape": "tri", "rate": 5.0, "sync": false, "delay": 0, "depthA": 1, "depthB": 1 },
  "lfo2": { "shape": "tri", "rate": 0.4, "sync": false, "delay": 0, "depthA": 1, "depthB": 1 },
  "modMatrix": {
    "lfo1ToOsc1Pitch": 0, "lfo1ToOsc2Pitch": 0, "lfo1ToCutoff": 0,
    "lfo1ToOsc1Pwm": 0, "lfo1ToOsc2Pwm": 0, "lfo1ToAmp": 0,
    "lfo2ToOsc1Pitch": 0, "lfo2ToOsc2Pitch": 0, "lfo2ToCutoff": 0,
    "lfo2ToOsc1Pwm": 0, "lfo2ToOsc2Pwm": 0, "lfo2ToAmp": 0,
    "env1ToCutoff": 1, "env1ToOsc2Pitch": 0,
    "joyXToLfo1Depth": 0, "joyXToLfo2Depth": 0,
    "joyYToCutoff": 0, "joyYToLfoFiltDepth": 0,
    "velToAmp": 0, "velToCutoff": 0, "velToEnv1": 0
  },
  "velocity": { "amp": 0, "cutoff": 0, "env1": 0 },
  "glide": { "time": 0, "amount": 0, "mode": "off", "osc1": true, "osc2": true },
  "keyAssign": "poly",
  "multiTrigger": true,
  "pan": 0
}"#;

/// `JoystickPerformance`: panel controls, not patch memory (see patch.ts).
#[derive(Clone, Copy, Debug)]
pub struct Performance {
    /// TO OSC. right slider — pitch-bend depth, 0..1 → 0..7 st
    pub bend_osc: f64,
    /// TO FILTER right slider — cutoff-shift depth, 0..1
    pub bend_filt: f64,
    /// TO OSC. left slider — LFO2→pitch depth (stick left)
    pub lfo2_osc: f64,
    /// TO FILTER left slider — LFO2→cutoff depth (stick right)
    pub lfo2_filt: f64,
}

impl Performance {
    /// voice-core.ts `defaultPerformance()`.
    pub fn default_perf() -> Self {
        Performance { bend_osc: 0.3, bend_filt: 0.3, lfo2_osc: 0.5, lfo2_filt: 0.5 }
    }
    pub fn from_value(v: &Value) -> Self {
        Performance {
            bend_osc: num(v, "bendOsc"),
            bend_filt: num(v, "bendFilt"),
            lfo2_osc: num(v, "lfo2Osc"),
            lfo2_filt: num(v, "lfo2Filt"),
        }
    }
}
