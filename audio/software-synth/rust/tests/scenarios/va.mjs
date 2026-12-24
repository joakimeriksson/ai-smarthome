// VA parity scenarios: the generic preset scenarios, plus what they miss.
// The studio's presets carry their effects inside params (where the processor
// ignores them), so the effects chain, the per-voice bend/pressure messages,
// the mod matrix sources and the stereo unison filters get scenarios here.

import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = dirname(fileURLToPath(import.meta.url))
const DATA = resolve(HERE, '../../../synthex/packages/studio/public/synths/va.json')

export function scenarios(sr, { quick, pitchedScenario }) {
  const data = JSON.parse(readFileSync(DATA, 'utf8'))
  const generic = data.presets.map((preset, i) => {
    const seed = 1000 + i * 7919
    return { name: preset.name ?? `#${i}`, seed, ...pitchedScenario('va', preset, data.params, 8, seed, sr) }
  })
  const init = data.presets[0].params
  const frames = Math.floor((quick ? 1.0 : 1.6) * sr)

  function scenario(name, seed, params, fx, script) {
    const ev = []
    const at = (sec, msg) => ev.push([Math.floor(sec * sr), msg])
    at(0, { type: 'preset', params: { ...init, ...params }, fx })
    script(at)
    ev.sort((a, b) => a[0] - b[0])
    return { name, seed, frames, events: ev }
  }
  const chord = (at, t0, notes, off) => {
    notes.forEach((n, v) => at(t0 + v * 0.004, { type: 'noteOn', voice: v, note: n, velocity: 60 + v * 9 }))
    notes.forEach((_, v) => at(off + v * 0.01, { type: 'noteOff', voice: v }))
  }
  const param = (at, sec, p, value) => at(sec, { type: 'param', param: p, value })

  const extra = [
    scenario('fx chain', 424242, { osc2Level: 0.6, osc2Detune: 7, filterCutoff: 3000, filterEnvAmount: 0.4 }, {
      distortion: { enabled: true, drive: 3, type: 0, postGain: 0.8 },
      eq: { enabled: true, bands: [{ gain: 6 }, { gain: -4, q: 2 }, { gain: 3, freq: 6000 }] },
      chorus: { enabled: true, rate: 0.7, depth: 0.004, mix: 0.4 },
      delay: { enabled: true, timeL: 0.12, timeR: 0.21, feedback: 0.5, damping: 0.4, mix: 0.3 },
      reverb: { enabled: true, roomSize: 0.9, damping: 0.3, mix: 0.3 },
    }, at => {
      chord(at, 0.01, [48, 55, 60, 64], 0.7)
      param(at, 0.25, 'fx.dist.type', 1)
      param(at, 0.35, 'fx.dist.drive', 6)
      param(at, 0.4, 'fx.eq.1.gain', 9)
      param(at, 0.45, 'fx.eq.1.freq', 2500)
      param(at, 0.5, 'eq.2.gain', -8)
      param(at, 0.55, 'fx.eq.0.type', 'peaking')
      param(at, 0.6, 'fx.chorus.depth', 0.006)
      param(at, 0.8, 'fx.dist.enabled', false)
      param(at, 0.9, 'fx.reverb.mix', 0.5)
      param(at, 1.0, 'fx.delay.timeL', 0.3)
      param(at, 1.2, 'fx.eq.enabled', false)
    }),
    scenario('expression', 777, {
      portamento: true, portamentoTime: 0.08, lfo1Waveform: 4, lfo1Rate: 9, lfo1Delay: 0.1, lfo1FadeIn: 0.2,
      lfo2Waveform: 5, lfo2Rate: 3, lfo2Sync: false, filterCutoff: 2500, filterResonance: 0.5,
      modAttack: 0.2, modSustain: 0.4, masterPan: 0.2,
      mod: [
        { src: 'pressure', dst: 'cutoff', amount: 0.8 },
        { src: 'velocity', dst: 'amp', amount: -0.3 },
        { src: 'keyFollow', dst: 'pan', amount: 0.5 },
        { src: 'modEnv', dst: 'pitch', amount: 0.6 },
      ],
    }, {}, at => {
      at(0.01, { type: 'noteOn', voice: 0, note: 60, velocity: 100 })
      at(0.015, { type: 'noteOn', voice: 1, note: 67, velocity: 70 })
      at(0.1, { type: 'pressure', voice: 0, value: 0.9, time: 0.2 })
      at(0.12, { type: 'bend', voice: 1, value: 2, time: 0.15 })
      at(0.3, { type: 'bend', voice: 1, value: -1 })
      at(0.35, { type: 'pressure', voice: 0, value: 0.1, time: 0.1 })
      at(0.4, { type: 'noteOn', voice: 0, note: 64, velocity: 90, legato: true })
      at(0.5, { type: 'noteOn', voice: 0, note: 57, velocity: 90 })
      param(at, 0.45, 'pitchBend', 0.5)
      param(at, 0.55, 'mod.1.src', 'lfo1')
      param(at, 0.55, 'mod.1.dst', 'lfo2Rate')
      param(at, 0.6, 'mod.2.dst', 'resonance')
      param(at, 0.6, 'mod.2.src', 'lfo2')
      param(at, 0.65, 'mod.3.dst', 'lfo1Rate')
      param(at, 0.7, 'mod.0.amount', 0)
      param(at, 0.75, 'pitchBend', 0)
      at(0.8, { type: 'noteOff', voice: 0 })
      at(0.85, { type: 'noteOff', voice: 1 })
      at(0.9, { type: 'noteOn', voice: 2, note: 72, velocity: 110 })
      at(1.3, { type: 'noteOff', voice: 2 })
    }),
    scenario('unison stereo svf', 99, {
      unisonCount: 6, unisonSpread: 0.8, unisonDetune: 25, filterType: 1, filterMode: 0, filterResonance: 0.7,
      osc1Waveform: 1, osc2Waveform: 4, osc2Level: 0.3, oscSync: true, crossModAmount: 0.7,
      subLevel: 0.5, noiseLevel: 0.2, hpfCutoff: 200, saturationDrive: 3, pulseWidth: 0.3,
      mod: [
        { src: 'lfo1', dst: 'pwm', amount: 0.7 },
        { src: 'lfo2', dst: 'osc2Pitch', amount: 0.2 },
        { src: 'off', dst: 'off', amount: 0 },
        { src: 'off', dst: 'off', amount: 0 },
      ],
    }, {}, at => {
      chord(at, 0.01, [40, 52, 59, 64, 71, 76, 83, 88], 0.9)
      param(at, 0.2, 'filterMode', 1)
      param(at, 0.35, 'filterMode', 2)
      param(at, 0.5, 'filterMode', 3)
      param(at, 0.6, 'filterCutoff', 20000)
      param(at, 0.7, 'unisonCount', 2)
      param(at, 0.8, 'filterType', 0)
    }),
    scenario('ring sync tri sine', 31337, {
      ringMod: true, osc1Waveform: 2, osc2Waveform: 3, osc2Level: 0.8, osc2Octave: 12, osc2Detune: -13,
      oscSync: true, filterType: 1, filterMode: 2, lfo2Waveform: 2, lfo1Waveform: 3, lfo1Rate: 5,
      driftAmount: 1, ampAttack: 0.0005, ampRelease: 0.2,
      mod: [
        { src: 'lfo2', dst: 'lfo1Rate', amount: 0.5 },
        { src: 'lfo1', dst: 'cutoff', amount: 0.3 },
        { src: 'velocity', dst: 'resonance', amount: 0.5 },
        { src: 'modEnv', dst: 'osc2Pitch', amount: 0.3 },
      ],
    }, {}, at => {
      for (let i = 0; i < 10; i++) {
        at(0.02 + i * 0.12, { type: 'noteOn', voice: i % 3, note: 36 + i * 5, velocity: 50 + i * 7 })
        at(0.1 + i * 0.12, { type: 'noteOff', voice: i % 3 })
      }
      param(at, 0.5, 'ringMod', false)
      param(at, 0.7, 'crossModAmount', 1)
      param(at, 0.9, 'osc1Waveform', 0)
    }),
  ]
  // Hard sync again: under the 37-frame partition check the reference's V8
  // Math.pow lands on other inputs than in 128-frame blocks, and one of them
  // differs from the port's in the last bit (2.2e-2 after sync). Proven libm,
  // not the port: with the reference's Math.pow/sin swapped for the port's
  // (a wasm build of synths/va/src/jsmath.rs + Rust's sin), the 37-frame
  // renders match exactly. parity.mjs reports it as a known limit.
  extra.find(s => s.name === 'ring sync tri sine').libmSensitive = true
  // Hard sync turns a last-bit pitch difference into a waveform step, so this
  // one passes only where WASM's math is V8's to the bit. It does when the
  // reference's Math.pow/Math.sin are swapped for the WASM ones (the port's
  // own arithmetic is exact), but Node on arm64 runs fdlibm with clang's FMA
  // contraction, which the WASM build does not reproduce (see
  // synths/va/src/jsmath.rs). Opt in with VA_MATH_CANARY=1.
  const canary = [
    scenario('sync sweep unison porta', 2024, {
      oscSync: true, osc2Level: 0.7, osc2Octave: 12, osc2Waveform: 1, crossModAmount: 0.4,
      unisonCount: 4, unisonSpread: 0, unisonDetune: 30, portamento: true, portamentoTime: 0.2,
      lfo1Waveform: 0, lfo1Rate: 6.3, lfo2Waveform: 1, lfo2Rate: 0.7, filterKeyTrack: 1, driftAmount: 0.8,
      mod: [
        { src: 'lfo1', dst: 'pitch', amount: 0.15 },
        { src: 'lfo2', dst: 'osc2Pitch', amount: 0.4 },
        { src: 'lfo1', dst: 'pwm', amount: 0.5 },
        { src: 'modEnv', dst: 'cutoff', amount: 0.5 },
      ],
    }, {}, at => {
      const notes = [36, 43, 48, 55, 60, 67, 72, 79]
      notes.forEach((n, i) => at(0.01 + i * 0.15, { type: 'noteOn', voice: 0, note: n, velocity: 100 }))
      at(0.02, { type: 'noteOn', voice: 1, note: 31, velocity: 90 })
      at(1.3, { type: 'noteOff', voice: 0 })
      at(1.35, { type: 'noteOff', voice: 1 })
    }),
  ]
  return [...generic, ...extra, ...(process.env.VA_MATH_CANARY ? canary : [])]
}
