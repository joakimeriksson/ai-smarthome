// PM synth parity scenarios: the generic pitched scenario over every factory
// preset, plus what it does not reliably reach — each exciter on purpose
// (pluck, strike, bow, hammer) with stiffness, pitch bend (and its range,
// including the `|| default` fallbacks at 0), the pickup comb switched off,
// the body resonator resized while it rings, a retriggered sounding string
// (the keep-a-quarter path), the exciter changed under a held note, notes at
// both ends of the delay line, a release long enough for voices to retire,
// fx param paths and a preset whose fx assigns without resetting, null for
// the `??` fields, and voice indices the JS ignores.

export function scenarios(sr, { quick, pitchedScenario }) {
  const list = []
  const presets = loadPresets()
  presets.data.presets.forEach((preset, i) => {
    const seed = 1000 + i * 7919
    list.push({ name: preset.name ?? `#${i}`, seed, ...pitchedScenario('pm', preset, presets.data.params, 8, seed, sr) })
  })

  const custom = (name, seconds, build) => {
    const ev = []
    const at = (sec, msg) => ev.push([Math.floor(sec * sr), msg])
    build(at)
    ev.sort((a, b) => a[0] - b[0])
    list.push({ name, seed: 4242, frames: Math.floor(seconds * sr), events: ev })
  }

  for (const exciter of [0, 1, 2, 3]) {
    custom(`exciter ${exciter}: inharm, bend, pickup off, body`, 2.0, (at) => {
      at(0, { type: 'preset', params: { exciter, color: 0.8, brightness: 0.7, decay: 0.5, damping: 0.4, release: 0.2,
        inharm: 0.6, pickup: 0.01, bodyAmount: 0.5, bodySize: 0.3, stereoWidth: 0.8, masterVolume: 0.9 } })
      at(0.01, { type: 'noteOn', voice: 0, note: 40, velocity: 127 })
      at(0.02, { type: 'noteOn', voice: 1, note: 96, velocity: 70 })   // dispersion cap near the top
      at(0.03, { type: 'noteOn', voice: 2, note: 18, velocity: 90 })   // long loop at the bottom
      at(0.2, { type: 'param', param: 'pitchBend', value: 0.7 })
      at(0.35, { type: 'param', param: 'pitchBendRange', value: 12 })
      at(0.5, { type: 'param', param: 'pitchBendRange', value: 0 })   // `|| 2`
      at(0.6, { type: 'param', param: 'pitchBend', value: -1 })
      at(0.7, { type: 'param', param: 'bodySize', value: 0.9 })
      at(0.8, { type: 'param', param: 'pickup', value: 0.4 })
      at(0.9, { type: 'param', param: 'inharm', value: 1 })
      at(1.0, { type: 'noteOff', voice: 0 })
      at(1.0, { type: 'noteOff', voice: 1 })
      at(1.05, { type: 'param', param: 'pitchBend', value: 0 })
      at(1.1, { type: 'noteOff', voice: 2 })
    })
  }

  // Retrigger a sounding string, change the exciter under a held note (the
  // voice keeps the model it started with), and retrigger a bowed voice as a
  // string and back.
  custom('retrigger and exciter swaps', 2.2, (at) => {
    at(0, { type: 'preset', params: { exciter: 0, decay: 0.9, release: 0.5, bodyAmount: 0 } })
    at(0.01, { type: 'noteOn', voice: 3, note: 52, velocity: 100 })
    at(0.15, { type: 'noteOn', voice: 3, note: 55, velocity: 60 })
    at(0.3, { type: 'param', param: 'exciter', value: 2 })
    at(0.35, { type: 'noteOn', voice: 4, note: 60, velocity: 110 })
    at(0.5, { type: 'param', param: 'exciter', value: '3' })
    at(0.55, { type: 'noteOn', voice: 3, note: 57, velocity: 127 })
    at(0.7, { type: 'noteOn', voice: 4, note: 62, velocity: 90 })
    at(0.9, { type: 'param', param: 'exciter', value: 2.9 })        // |0 → 2: bow
    at(0.95, { type: 'noteOn', voice: 4, note: 64, velocity: 80 })
    at(1.2, { type: 'noteOff', voice: 3 })
    at(1.25, { type: 'noteOff', voice: 4 })
    at(1.3, { type: 'param', param: 'exciter', value: 1 })
    at(1.35, { type: 'noteOn', voice: 4, note: 67, velocity: 100 })
    at(1.6, { type: 'noteOff', voice: 4 })
  })

  // Short decay and release so voices fall under SILENCE and retire, then
  // a note on a retired voice; null in the `??` fields; ignored indices.
  custom('retire, nullish fields, bad voices', quick ? 2.0 : 3.0, (at) => {
    at(0, { type: 'preset', params: { exciter: 1, decay: 0.05, release: 0, damping: 0.9 } })
    for (let v = 0; v < 8; v++) at(0.01 + v * 0.02, { type: 'noteOn', voice: v, note: 48 + v * 3, velocity: 100 })
    for (let v = 0; v < 8; v++) at(0.3 + v * 0.01, { type: 'noteOff', voice: v })
    at(0.5, { type: 'noteOn', voice: 8, note: 60, velocity: 100 })
    at(0.5, { type: 'noteOn', voice: -1, note: 60, velocity: 100 })
    at(0.5, { type: 'noteOff', voice: 1.5 })
    at(0.6, { type: 'param', param: 'color', value: null })
    at(0.6, { type: 'param', param: 'release', value: null })
    at(1.2, { type: 'noteOn', voice: 2, note: 72, velocity: 50 })
    at(1.25, { type: 'param', param: 'exciter', value: 2 })
    at(1.3, { type: 'noteOn', voice: 5, note: 45, velocity: 120 })
    at(1.8, { type: 'noteOff', voice: 2 })
    at(1.8, { type: 'noteOff', voice: 5 })
  })

  // Every fx unit through `fx.*` params, then a preset whose fx assigns onto
  // the units without resetting what the params set.
  custom('fx params and fx preset', 2.5, (at) => {
    at(0, { type: 'preset', params: { exciter: 0, decay: 0.8, release: 0.6 }, fx: {} })
    at(0.01, { type: 'param', param: 'fx.chorus.enabled', value: true })
    at(0.01, { type: 'param', param: 'fx.chorus.rate', value: 1.3 })
    at(0.01, { type: 'param', param: 'fx.chorus.depth', value: 0.004 })
    at(0.01, { type: 'param', param: 'fx.delay.enabled', value: true })
    at(0.01, { type: 'param', param: 'fx.delay.timeL', value: 0.21 })
    at(0.01, { type: 'param', param: 'fx.delay.feedback', value: 0.6 })
    at(0.01, { type: 'param', param: 'fx.reverb.enabled', value: 1 })
    at(0.02, { type: 'noteOn', voice: 0, note: 60, velocity: 110 })
    at(0.02, { type: 'noteOn', voice: 1, note: 67, velocity: 90 })
    at(0.6, { type: 'preset', params: { brightness: 0.9 }, fx: { delay: { mix: 0.6 }, chorus: { mix: 0.5 } } })
    at(0.65, { type: 'noteOn', voice: 2, note: 72, velocity: 120 })
    at(1.2, { type: 'param', param: 'fx.delay.enabled', value: false })
    at(1.4, { type: 'noteOff', voice: 0 })
    at(1.4, { type: 'noteOff', voice: 1 })
    at(1.5, { type: 'noteOff', voice: 2 })
  })

  // Eight-voice chord, loud enough to drive the soft limiter.
  custom('soft limiter', 1.5, (at) => {
    at(0, { type: 'preset', params: { exciter: 3, masterVolume: 1, decay: 1, color: 1, bodyAmount: 1, bodySize: 0 } })
    for (let v = 0; v < 8; v++) at(0.01, { type: 'noteOn', voice: v, note: 36 + v * 5, velocity: 127 })
  })

  return list
}

import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

function loadPresets() {
  const here = dirname(fileURLToPath(import.meta.url))
  const data = JSON.parse(readFileSync(resolve(here, '../../../synthex/packages/studio/public/synths/pm.json'), 'utf8'))
  return { data }
}
