// Parity scenarios for the Synthex voice (rust/synths/synthex against the
// TypeScript VoiceCore, bundled in synthex/packages/engine/dist-worklet/).
//
// One mono voice per scenario, one scenario per factory patch (all 80: the 40
// ROM PRESETS and the 40 MEMORIES, from ../fixtures/synthex-patches.json; a
// lower layer that differs from the upper gets its own scenario). Each plays,
// as the app's Synth would drive a voice:
//   - a JoystickPerformance and the patch, sometimes after a note on the
//     worklet's default patch;
//   - notes across the keyboard, a retrigger while sounding (legato and
//     multi-trigger paths, portamento), a steal mid-release, a note-off into
//     silence and a note from idle after it (the idle LFO advance);
//   - Panel Glide and per-oscillator glide set by `param`, pitch `bend`,
//     joystick moves through the whole square, `lfoSync` on phrase starts;
//   - `param` edits drawn from every field the voice reads, including every
//     waveform, filter mode and LFO shape, sync, ring mod and cross-mod;
//   - every fourth scenario, a whole `patch` change while a note sounds.

import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = dirname(fileURLToPath(import.meta.url))
const PATCHES = JSON.parse(readFileSync(resolve(HERE, '../fixtures/synthex-patches.json'), 'utf8'))

const WAVES = ['triangle', 'sawtooth', 'square', 'sine', 'noise']
const MODES = ['lp24', 'lp12', 'bp12', 'bp6', 'hp12']
const SHAPES = ['tri', 'square', 'sample-hold', 'random', 'ramp', 'ramp-down', 'square-uni']
const SLOTS = [
  'lfo1ToOsc1Pitch', 'lfo1ToOsc2Pitch', 'lfo1ToCutoff', 'lfo1ToOsc1Pwm', 'lfo1ToOsc2Pwm', 'lfo1ToAmp',
  'lfo2ToOsc1Pitch', 'lfo2ToOsc2Pitch', 'lfo2ToCutoff', 'lfo2ToOsc1Pwm', 'lfo2ToOsc2Pwm', 'lfo2ToAmp',
  'env1ToCutoff', 'env1ToOsc2Pitch', 'joyXToLfo1Depth', 'joyXToLfo2Depth', 'joyYToCutoff',
  'velToAmp', 'velToCutoff',
]

/** [path, value(rnd)] for every patch field the voice reads. */
function paramPool(rnd) {
  const pick = (a) => a[Math.floor(rnd() * a.length)]
  const u = (lo, hi) => lo + rnd() * (hi - lo)
  const pool = [
    ['osc1.wave', () => pick(WAVES)], ['osc2.wave', () => pick(WAVES)],
    ['osc1.octave', () => pick([-2, -1, 0, 1, 2])], ['osc2.octave', () => pick([-2, -1, 0, 1, 2])],
    ['osc1.pwm', () => u(0, 1)], ['osc2.pwm', () => u(0, 1)],
    ['osc2.detune', () => u(-1200, 1200)], ['osc2.sync', () => rnd() < 0.6],
    ['osc1.glide.amount', () => u(-24, 24)], ['osc2.glide.amount', () => u(-24, 24)],
    ['osc1.glide.speed', () => u(0, 0.5)], ['osc2.glide.speed', () => u(0, 0.5)],
    ['mix.osc1', () => u(0, 1)], ['mix.osc2', () => u(0, 1)], ['mix.noise', () => u(0, 0.5)],
    ['mix.noiseColor', () => pick(['white', 'pink'])], ['mix.ringMod', () => rnd() < 0.5],
    ['mix.crossMod', () => u(0, 1)], ['mix.crossMod2', () => u(0, 1)],
    ['filter.mode', () => pick(MODES)], ['filter.cutoff', () => u(0, 1)],
    ['filter.resonance', () => u(0, 1)], ['filter.envAmount', () => u(-1, 2)], ['filter.keyTrack', () => u(0, 1)],
    ['envFilter.a', () => u(0, 0.3)], ['envFilter.d', () => u(0, 1)], ['envFilter.s', () => u(0, 1)], ['envFilter.r', () => u(0, 1)],
    ['envAmp.a', () => u(0, 0.1)], ['envAmp.d', () => u(0, 1)], ['envAmp.s', () => u(0, 1)], ['envAmp.r', () => u(0, 0.6)],
    ['glide.mode', () => pick(['off', 'glide', 'portamento'])], ['glide.time', () => u(0, 0.4)],
    ['glide.amount', () => u(-12, 12)], ['glide.osc1', () => rnd() < 0.5], ['glide.osc2', () => rnd() < 0.5],
    ['multiTrigger', () => rnd() < 0.5],
  ]
  for (const l of ['lfo1', 'lfo2']) {
    pool.push([`${l}.shape`, () => pick(SHAPES)], [`${l}.rate`, () => u(0.1, 40)], [`${l}.sync`, () => rnd() < 0.5],
      [`${l}.delay`, () => u(0, 0.5)], [`${l}.depthA`, () => u(0, 1)], [`${l}.depthB`, () => u(0, 1)])
  }
  for (const s of SLOTS) pool.push([`modMatrix.${s}`, () => u(-1, 1)])
  // The walk stops at a non-object, so these must be no-ops in both engines.
  pool.push(['filter.cutoff.deep', () => 1], ['nothing.here', () => 1])
  return pool.map(([path, v]) => [path, v])
}

function scenarioFor(entry, layer, index, sr, { lcg, quick }) {
  const seed = 5000 + index * 7919
  const rnd = lcg(seed)
  const pool = paramPool(rnd)
  const ev = []
  const at = (sec, msg) => ev.push([Math.floor(sec * sr), msg])
  const u = (lo, hi) => lo + rnd() * (hi - lo)
  const note = () => 24 + Math.floor(rnd() * 73)          // C1 .. C7
  const vel = () => 0.2 + rnd() * 0.8
  const patch = entry[layer]

  at(0, { type: 'perf', perf: { bendOsc: rnd(), bendFilt: rnd(), lfo2Osc: rnd(), lfo2Filt: rnd() } })
  // A few voices start on the worklet's default patch.
  const t0 = index % 5 === 0 ? 0.06 : 0
  if (t0) { at(0.002, { type: 'noteOn', note: 57, velocity: 0.9 }); at(0.04, { type: 'noteOff' }) }
  at(t0, { type: 'patch', patch })

  // Glide on some voices: Panel Glide or portamento, and per-osc glide.
  const g = index % 3
  if (g === 1) {
    at(t0, { type: 'param', path: 'glide.mode', value: 'glide' })
    at(t0, { type: 'param', path: 'glide.amount', value: u(-12, 12) })
    at(t0, { type: 'param', path: 'glide.time', value: u(0.02, 0.3) })
    at(t0, { type: 'param', path: 'glide.osc1', value: rnd() < 0.5 })
  } else if (g === 2) {
    at(t0, { type: 'param', path: 'glide.mode', value: 'portamento' })
    at(t0, { type: 'param', path: 'glide.time', value: u(0.01, 0.2) })
    at(t0, { type: 'param', path: 'osc2.glide.amount', value: u(-7, 7) })
  }

  // Phrase 1: a note, a retrigger while it sounds, then into release and stolen.
  at(t0 + 0.01, { type: 'lfoSync' })
  at(t0 + 0.01, { type: 'noteOn', note: note(), velocity: vel() })
  at(t0 + u(0.15, 0.3), { type: 'noteOn', note: note(), velocity: vel() })
  at(0.42, { type: 'noteOff' })
  at(0.5, { type: 'noteOn', note: note(), velocity: vel() })
  at(0.62, { type: 'noteOn', note: note(), velocity: vel() })
  at(0.9, { type: 'noteOff' })

  // Bend and joystick, across the whole square.
  at(0.2, { type: 'bend', semitones: u(-2, 2) })
  at(0.55, { type: 'bend', semitones: u(-12, 12) })
  at(0.8, { type: 'bend', semitones: 0 })
  for (let k = 0; k < 6; k++) at(0.1 + k * 0.15, { type: 'joy', x: u(-1, 1), y: u(-1, 1) })
  at(1.0, { type: 'joy', x: 0, y: 0 })
  at(0.7, { type: 'perf', perf: { bendOsc: rnd(), bendFilt: rnd(), lfo2Osc: rnd(), lfo2Filt: rnd() } })

  // Parameter edits while notes sound.
  for (let k = 0; k < (quick ? 4 : 10); k++) {
    const [path, v] = pool[Math.floor(rnd() * pool.length)]
    at(u(0.05, 0.95), { type: 'param', path, value: v() })
  }

  // Every fourth voice: another factory patch arrives mid-note.
  if (index % 4 === 3) at(0.7, { type: 'patch', patch: PATCHES[(index * 13 + 7) % PATCHES.length].upper })

  // Short release so the voice goes idle, an idle stretch, then a note from idle.
  at(0.9, { type: 'param', path: 'envAmp.r', value: u(0.01, 0.05) })
  // Every other voice: a fast random LFO, so the idle advance crosses
  // several cycles per block (its two-wrap limit on the held levels).
  if (index % 2 === 0) {
    const l = index % 4 === 0 ? 'lfo1' : 'lfo2'
    at(0.95, { type: 'param', path: `${l}.shape`, value: rnd() < 0.5 ? 'sample-hold' : 'random' })
    at(0.95, { type: 'param', path: `${l}.rate`, value: u(200, 1200) })
    at(0.95, { type: 'param', path: `modMatrix.${l}ToCutoff`, value: u(0.2, 0.8) })
    at(0.95, { type: 'param', path: `modMatrix.${l}ToOsc1Pitch`, value: u(0.02, 0.2) })
  }
  at(1.25, { type: 'lfoSync' })
  at(1.25, { type: 'noteOn', note: note(), velocity: vel() })
  at(1.45, { type: 'noteOff' })

  ev.sort((a, b) => a[0] - b[0])
  const name = `${entry.bank} ${entry.address} ${entry.name}${layer === 'lower' ? ' (lower)' : ''}`
  return { name, seed, frames: Math.floor((quick ? 1.0 : 1.6) * sr), events: ev }
}

export function scenarios(sr, helpers) {
  const list = []
  PATCHES.forEach((entry) => {
    list.push(scenarioFor(entry, 'upper', list.length, sr, helpers))
    if (entry.lower) list.push(scenarioFor(entry, 'lower', list.length, sr, helpers))
  })
  return list
}
