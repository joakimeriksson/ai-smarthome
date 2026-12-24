// Mini Pops 7 parity scenarios beyond parity.mjs's generic rhythmBoxScenario:
// every preset through that generic scenario (re-created here, since this
// module is loaded from inside parity.mjs and cannot import it back), plus
// what it does not reach — play without startTime, a startTime off the block
// grid and one in the past, tempo moves while playing (param and a fresh
// `play` with bpm), the A/B lever mid-bar (the 16 → 12 step wrap), several
// keys at once mixing 12- and 16-step rhythms, the additional-rhythm sliders,
// trims and the two pitch trims mid-ring, keyboard noteOn, trigger by name,
// presets with and without key fields, and malformed messages the JS ignores.

import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = dirname(fileURLToPath(import.meta.url))
const DATA = resolve(HERE, '../../../synthex/packages/studio/public/synths/minipops.json')

/** parity.mjs's rhythmBoxScenario, line for line. */
function rhythmBoxScenario(preset, params, seed, sr, quick, lcg, randomParamValue) {
  const rnd = lcg(seed)
  const ev = []
  const at = (sec, msg) => ev.push([Math.floor(sec * sr), msg])
  for (const [param, value] of Object.entries(preset.params ?? {})) at(0, { type: 'param', param, value })
  at(0, { type: 'play', bpm: 100 + Math.floor(rnd() * 60), startTime: 0.02 })
  for (let i = 0; i < 4; i++) at(0.3 + i * 0.37, { type: 'trigger', voice: Math.floor(rnd() * 14), velocity: 0.5 + rnd() * 0.5 })
  for (let i = 0; i < 3; i++) {
    const p = params[Math.floor(rnd() * params.length)]
    at(rnd() * 2, { type: 'param', param: p.param, value: randomParamValue(p, rnd) })
  }
  at(quick ? 0.9 : 2.0, { type: 'stop' })
  ev.sort((a, b) => a[0] - b[0])
  return { frames: Math.floor((quick ? 1.2 : 2.6) * sr), events: ev }
}

const keys = (on) => Object.fromEntries(Array.from({ length: 10 }, (_, k) => [`key.${k}`, on.includes(k)]))

export function scenarios(sr, { quick, lcg, randomParamValue }) {
  const data = JSON.parse(readFileSync(DATA, 'utf8'))
  const list = data.presets.map((preset, i) => {
    const seed = 1000 + i * 7919
    return { name: preset.name ?? `#${i}`, seed, ...rhythmBoxScenario(preset, data.params, seed, sr, quick, lcg, randomParamValue) }
  })

  const custom = (name, seconds, build) => {
    const ev = []
    const at = (sec, msg) => ev.push([Math.floor(sec * sr), msg])
    build(at)
    ev.sort((a, b) => a[0] - b[0])
    list.push({ name, seed: 77, frames: Math.floor(seconds * sr), events: ev })
  }

  // Free-running start, then the tempo knob swept while the bar plays; the
  // tempo clamps (20..300) and a 12/8 key changes the steps per beat.
  custom('play now + tempo sweep', 3.0, (at) => {
    at(0, { type: 'preset', params: { ...keys([6]), section: 0, tambourine: 0.6 } })
    at(0, { type: 'play' })
    at(0.4, { type: 'param', param: 'tempo', value: 180 })
    at(0.8, { type: 'param', param: 'tempo', value: 999 })
    at(1.1, { type: 'param', param: 'tempo', value: 5 })
    at(1.3, { type: 'param', param: 'tempo', value: '133.5' })
    at(1.6, { type: 'param', param: 'section', value: 1 })
    at(1.6, { type: 'param', param: 'key.5', value: true })
    at(2.2, { type: 'param', param: 'tempo', value: 96 })
  })

  // A fresh `play` with bpm while running restarts at step 0; startTime off
  // the 128-frame grid, and one already in the past.
  custom('restart with bpm, startTime off-grid and past', 3.0, (at) => {
    at(0, { type: 'param', param: 'key.1', value: true })
    at(0, { type: 'play', bpm: 140, startTime: 0.0371 })
    at(0.9, { type: 'play', bpm: 77.7, startTime: 0.95123 })
    at(1.7, { type: 'stop' })
    at(1.75, { type: 'play', bpm: 200, startTime: 1.2 })
    at(2.4, { type: 'play', startTime: 'soon' })
  })

  // The A/B lever mid-bar: from step >= 12 onto a 12-step waltz the counter
  // wraps; the string forms of the lever; and back.
  custom('section A/B mid-bar', 3.2, (at) => {
    at(0, { type: 'preset', params: { ...keys([0, 6]), section: 0 } })
    at(0, { type: 'param', param: 'key.0', value: false })
    at(0, { type: 'play', bpm: 150 })
    at(1.35, { type: 'param', param: 'key.0', value: true })
    at(1.9, { type: 'param', param: 'section', value: 'b' })
    at(2.3, { type: 'param', param: 'section', value: '0' })
    at(2.7, { type: 'param', param: 'section', value: true })
  })

  // Several keys at once, 12- and 16-step mixed, every additional rhythm up,
  // swing's between-step hits, keys added and dropped while it runs.
  for (const [sec, on] of [[0, [0, 3, 9]], [1, [3, 5, 9]], [1, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]], [0, [4, 7, 8, 9]]]) {
    custom(`keys ${on.join('+')} section ${'AB'[sec]}`, 2.8, (at) => {
      at(0, { type: 'preset', params: { ...keys(on), section: sec, quijada: 0.8, guiro: 0.7, tambourine: 0.5, balance: 0.2 } })
      at(0, { type: 'play', bpm: 123, startTime: 0.01 })
      at(0.7, { type: 'param', param: 'key.2', value: 1 })
      at(1.1, { type: 'param', param: 'key.9', value: 0 })
      at(1.4, { type: 'param', param: 'balance', value: 0.9 })
      at(1.8, { type: 'param', param: 'guiro', value: 0 })
      at(2.0, { type: 'param', param: 'volume', value: 1.3 })
    })
  }

  // Service trims and the ratchets' pitch trims while they ring.
  custom('trims and pitch trims', 2.4, (at) => {
    at(0, { type: 'preset', params: { ...keys([3]), section: 1, quijada: 1, guiro: 1, tambourine: 1 } })
    at(0, { type: 'play', bpm: 110 })
    at(0.3, { type: 'param', param: 'trim.SD1', value: 1.7 })
    at(0.3, { type: 'param', param: 'trim.HH', value: 0.2 })
    at(0.5, { type: 'param', param: 'trim.TA', value: 2 })
    at(0.6, { type: 'param', param: 'trim.nope', value: 2 })
    at(0.75, { type: 'param', param: 'quijadaPitch', value: 1.37 })
    at(0.75, { type: 'param', param: 'guiroPitch', value: 0.71 })
    at(1.2, { type: 'trigger', voice: 'QU', velocity: 1 })
    at(1.25, { type: 'trigger', voice: 'GU' })
    at(1.6, { type: 'param', param: 'guiroPitch', value: 1.2 })
  })

  // Keyboard play and auditions with the clock stopped: every voice by note,
  // notes that wrap (below 36, above 49), velocity defaults, names, and
  // messages the JS skips or ignores.
  custom('noteOn, trigger by name, junk', 2.4, (at) => {
    for (let i = 0; i < 18; i++) at(0.01 + i * 0.11, { type: 'noteOn', note: 30 + i * 2, velocity: 40 + i * 5 })
    at(0.05, { type: 'noteOn' })
    at(0.07, { type: 'noteOff', note: 36 })
    at(0.2, { type: 'trigger', voice: 'CB' })
    at(0.4, { type: 'trigger', voice: 'XX', velocity: 1 })
    at(0.45, { type: 'trigger', voice: 99, velocity: 1 })
    at(0.5, { type: 'trigger', voice: 6, velocity: 0.3 })
    at(0.6, { type: 'param', param: 'key.12', value: true })
    at(0.6, { type: 'param', param: 'key.x', value: true })
    at(0.7, { type: 'param', param: 'nothing', value: 1 })
    at(0.8, { type: 'trigger', voice: 'CL', velocity: 1 })
  })

  // Presets while running: one with keys (clears the others), one without
  // (keeps them), one with no params at all.
  custom('presets while playing', 3.0, (at) => {
    at(0, { type: 'preset', params: { ...keys([1, 6]), tambourine: 0.4 } })
    at(0, { type: 'play', bpm: 132, startTime: 0.05 })
    at(0.8, { type: 'preset', params: { 'key.8': true, quijada: 0.9 } })
    at(1.5, { type: 'preset', params: { guiro: 0.5, balance: 0.7 } })
    at(2.1, { type: 'preset' })
    at(2.5, { type: 'stop' })
  })

  return list
}
