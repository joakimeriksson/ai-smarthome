// Drum machine scenarios for rust/tests/parity.mjs.
//
// The generic drum scenario plays each preset's pattern as `trigger` messages
// and never starts the processor's own sequencer. These add, per preset, the
// kit as the studio sends it (ch.N.field params), then the internal sequencer
// (setPattern / setStep / play / stop / bpm / swing), so the posted `step`
// messages are compared too; plus scenarios for every voice type, hi-hat
// choke and retrigger tails, `preset` messages with full channel lists, the
// 6 s voice ceiling, and the JS coercions the processor leans on.

import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = dirname(fileURLToPath(import.meta.url))
const DATA = resolve(HERE, '../../../synthex/packages/studio/public/synths/drum.json')

const DEFAULT_CHANNELS = [
  { type: 0, tone: 55, decay: 0.55, color: 0.35, level: 0.9, pan: 0 },
  { type: 1, tone: 172, decay: 0.45, color: 0.55, blend: 0.5, level: 0.75, pan: 0 },
  { type: 2, tone: 300, decay: 0.3, color: 0.5, level: 0.55, pan: 0.15 },
  { type: 3, tone: 300, decay: 0.5, color: 0.5, level: 0.5, pan: 0.15 },
  { type: 4, tone: 200, decay: 0.5, color: 0.4, level: 0.7, pan: -0.15 },
  { type: 5, tone: 110, decay: 0.5, color: 0.4, level: 0.7, pan: -0.25 },
  { type: 6, tone: 436, decay: 0.35, color: 0.5, level: 0.6, pan: 0.2 },
  { type: 7, tone: 540, decay: 0.45, color: 0.5, level: 0.5, pan: 0.3 },
]

function drumScenario(preset, params, seed, sr, quick, lcg, randomParamValue) {
  const rnd = lcg(seed)
  const ev = []
  const at = (sec, msg) => ev.push([Math.floor(sec * sr), msg])
  const pattern = preset.pattern ?? []
  for (let step = 0; step < 16; step++) {
    for (let ch = 0; ch < pattern.length; ch++) {
      const v = pattern[ch]?.[step] ?? 0
      if (v > 0) at(0.01 + step * 0.125, { type: 'trigger', channel: ch, velocity: v / 127 })
    }
  }
  const per = params.filter(p => p.perChannel)
  for (let i = 0; i < 8 && per.length; i++) {
    const p = per[Math.floor(rnd() * per.length)]
    const ch = Math.floor(rnd() * 8)
    at(rnd() * 1.8, { type: 'param', param: `ch.${ch}.${p.param}`, value: randomParamValue(p, rnd) })
  }
  ev.sort((a, b) => a[0] - b[0])
  return { frames: Math.floor((quick ? 1.0 : 2.2) * sr), events: ev }
}

/** The preset's kit, as the studio applies it: one ch.N.field param each. */
function kitParams(preset) {
  const msgs = []
  ;(preset.kit ?? []).forEach((k, ch) => {
    for (const [field, value] of Object.entries(k ?? {})) msgs.push({ type: 'param', param: `ch.${ch}.${field}`, value })
  })
  return msgs
}

/** The internal sequencer: pattern, play, swing/tempo moves, step edits, stop and restart. */
function sequencerScenario(preset, params, seed, sr, quick, lcg, randomParamValue) {
  const rnd = lcg(seed)
  const ev = []
  const at = (sec, msg) => ev.push([Math.floor(sec * sr), msg])
  for (const m of kitParams(preset)) at(0, m)
  at(0, { type: 'setPattern', pattern: preset.pattern })
  at(0, { type: 'param', param: 'bpm', value: 96 + Math.floor(rnd() * 60) + rnd() })
  at(0.005, { type: 'play' })
  at(0.3, { type: 'param', param: 'swing', value: rnd() * 0.5 })
  for (let i = 0; i < 6; i++) {
    at(0.2 + rnd() * 1.6, { type: 'setStep', channel: Math.floor(rnd() * 8), step: Math.floor(rnd() * 16), value: Math.floor(rnd() * 128) })
  }
  const per = params.filter(p => p.perChannel)
  for (let i = 0; i < 6; i++) {
    const p = per[Math.floor(rnd() * per.length)]
    at(rnd() * 2, { type: 'param', param: `ch.${Math.floor(rnd() * 8)}.${p.param}`, value: randomParamValue(p, rnd) })
  }
  at(0.9, { type: 'param', param: 'bpm', value: 70 + rnd() * 100 })
  at(1.1, { type: 'param', param: 'masterVolume', value: 0.3 + rnd() * 0.9 })
  at(1.3, { type: 'stop' })
  at(1.45, { type: 'play' })
  at(1.6, { type: 'param', param: 'swing', value: 0.9 })     // clamped to 0.5
  at(1.9, { type: 'param', param: 'swing', value: -0.2 })    // clamped to 0
  ev.sort((a, b) => a[0] - b[0])
  return { frames: Math.floor((quick ? 1.2 : 2.4) * sr), events: ev }
}

export function scenarios(sr, { quick, lcg, randomParamValue }) {
  const data = JSON.parse(readFileSync(DATA, 'utf8'))
  const list = []
  data.presets.forEach((preset, i) => {
    const seed = 1000 + i * 7919
    list.push({ name: preset.name, seed, ...drumScenario(preset, data.params, seed, sr, quick, lcg, randomParamValue) })
  })
  data.presets.forEach((preset, i) => {
    const seed = 5000 + i * 104729
    list.push({ name: `${preset.name} / sequencer`, seed, ...sequencerScenario(preset, data.params, seed, sr, quick, lcg, randomParamValue) })
  })

  // Every voice type, at several accents, on every channel slot; retriggers
  // while ringing (tail voices) and type switches under a sounding voice.
  {
    const ev = []
    const at = (sec, msg) => ev.push([Math.floor(sec * sr), msg])
    const rnd = lcg(77)
    for (let ty = 0; ty < 12; ty++) {
      const ch = ty % 8
      const t0 = ty * 0.18
      at(t0, { type: 'param', param: `ch.${ch}.type`, value: ty })
      at(t0, { type: 'param', param: `ch.${ch}.tone`, value: [55, 180, 300, 320, 200, 95, 450, 560, 300, 400, 260, 2400][ty] })
      at(t0, { type: 'param', param: `ch.${ch}.decay`, value: 0.2 + rnd() * 0.8 })
      at(t0, { type: 'param', param: `ch.${ch}.color`, value: rnd() })
      at(t0 + 0.001, { type: 'trigger', channel: ch, velocity: 0.3 + rnd() * 0.7 })
      at(t0 + 0.06, { type: 'trigger', channel: ch, velocity: 1 })        // retrigger: old voice becomes the tail
      at(t0 + 0.065, { type: 'trigger', channel: ch, velocity: 0.5 })     // and again: the tail is stolen
    }
    // Switch a ringing kick's channel to cowbell mid-voice: its state carries on.
    at(2.2, { type: 'param', param: 'ch.0.type', value: 0 })
    at(2.21, { type: 'trigger', channel: 0 })
    at(2.3, { type: 'param', param: 'ch.0.type', value: 7 })
    at(2.4, { type: 'param', param: 'ch.0.type', value: 2.5 })  // no case: silence, voice still ages
    ev.sort((a, b) => a[0] - b[0])
    list.push({ name: 'all voice types', seed: 4242, frames: Math.floor(2.7 * sr), events: ev })
  }

  // Hi-hat choke by type: a closed hat on any channel fades every open hat,
  // live and tail, wherever they sit.
  {
    const ev = []
    const at = (sec, msg) => ev.push([Math.floor(sec * sr), msg])
    at(0, { type: 'param', param: 'ch.5.type', value: 3 })   // a second open hat
    at(0, { type: 'param', param: 'ch.3.decay', value: 1 })
    at(0, { type: 'param', param: 'ch.5.decay', value: 0.9 })
    for (let k = 0; k < 4; k++) {
      const t = 0.01 + k * 0.4
      at(t, { type: 'trigger', channel: 3, velocity: 0.9 })
      at(t + 0.05, { type: 'trigger', channel: 3, velocity: 0.6 })
      at(t + 0.07, { type: 'trigger', channel: 5, velocity: 0.8 })
      at(t + 0.2 + k * 0.03, { type: 'trigger', channel: 2, velocity: 0.7 })
    }
    at(1.7, { type: 'param', param: 'ch.6.type', value: 2 })   // a closed hat elsewhere chokes too
    at(1.71, { type: 'trigger', channel: 3 })
    at(1.8, { type: 'trigger', channel: 6 })
    ev.sort((a, b) => a[0] - b[0])
    list.push({ name: 'hat choke', seed: 99, frames: Math.floor(2.0 * sr), events: ev })
  }

  // Full `preset` messages: channel lists (with and without blend/pan), pattern, bpm.
  {
    const ev = []
    const at = (sec, msg) => ev.push([Math.floor(sec * sr), msg])
    const p0 = data.presets[1]
    const chans = DEFAULT_CHANNELS.map((c, ch) => ({ ...c, ...(p0.kit?.[ch] ?? {}) }))
    delete chans[1].blend                                   // undefined blend reads as 0.5
    delete chans[4].pan                                     // undefined pan reads as centre
    chans[6] = { type: 11, tone: 2500, decay: 0.5, color: 0.5, level: 0.6, pan: -1.5, blend: null }
    chans[7] = { type: 8, tone: 310, decay: 0.8, color: 0.7, level: 0.35, pan: 2 }
    at(0, { type: 'preset', channels: chans, pattern: p0.pattern, bpm: 132 })
    at(0.002, { type: 'play' })
    const p1 = data.presets[5]
    at(1.0, { type: 'preset', channels: DEFAULT_CHANNELS.map((c, ch) => ({ ...c, ...(p1.kit?.[ch] ?? {}), type: [0, 1, 2, 3, 9, 10, 5, 7][ch] })),
      pattern: p1.pattern, bpm: 0 })                        // bpm 0 is falsy: tempo kept
    at(1.6, { type: 'preset', pattern: data.presets[2].pattern, bpm: 88.5 })
    ev.sort((a, b) => a[0] - b[0])
    list.push({ name: 'preset messages', seed: 31337, frames: Math.floor(2.6 * sr), events: ev })
  }

  // The 6 s ceiling: a long cymbal and kick still ringing get faded like a choke.
  {
    const ev = []
    const at = (sec, msg) => ev.push([Math.floor(sec * sr), msg])
    at(0, { type: 'param', param: 'ch.7.type', value: 8 })
    at(0, { type: 'param', param: 'ch.7.decay', value: 1 })
    at(0, { type: 'param', param: 'ch.0.decay', value: 1 })
    at(0, { type: 'param', param: 'ch.0.tone', value: 30 })
    at(0.01, { type: 'trigger', channel: 7, velocity: 1 })
    at(0.01, { type: 'trigger', channel: 0, velocity: 1 })
    list.push({ name: '6 s ceiling', seed: 6, frames: Math.floor((quick ? 2 : 6.4) * sr), events: ev })
  }

  // JS coercions: odd param names, missing/null/boolean/string values,
  // out-of-range pattern bytes, velocity 0, odd tempos.
  {
    const ev = []
    const at = (sec, msg) => ev.push([Math.floor(sec * sr), msg])
    const rows = Array.from({ length: 8 }, (_, ch) => Array.from({ length: 16 }, (_, s) => ((ch * 5 + s * 3) % 7 === 0 ? 300 + ch : 0)))
    rows[3] = [true, 0, -1, 0, 1.9, 0, '64', 0]             // short row, booleans, strings, negatives
    rows[6] = null
    at(0, { type: 'setPattern', pattern: rows })
    at(0, { type: 'param', param: 'bpm', value: '140' })
    at(0.001, { type: 'play' })
    at(0.05, { type: 'param', param: 'ch.02.tone', value: 340 })          // parseInt("02")
    at(0.06, { type: 'param', param: 'ch.0x1.color', value: 0.9 })       // parseInt("0x1") = 1
    at(0.07, { type: 'param', param: 'ch.4x.decay', value: 0.9 })        // parseInt("4x") = 4
    at(0.08, { type: 'param', param: 'ch.x.tone', value: 999 })          // NaN: ignored
    at(0.09, { type: 'param', param: 'ch.9.tone', value: 999 })          // past the channels
    at(0.1, { type: 'param', param: 'ch.5.level', value: true })
    at(0.11, { type: 'param', param: 'ch.5.color', value: null })
    at(0.12, { type: 'param', param: 'ch.1.blend', value: '0.8' })
    at(0.13, { type: 'param', param: 'ch.2.pan', value: '-0.6' })
    at(0.14, { type: 'param', param: 'ch.7.type', value: '7' })          // a string type matches no case
    at(0.15, { type: 'param', param: 'ch.4.wobble', value: 3 })
    at(0.2, { type: 'trigger', channel: 4, velocity: 0 })                 // 0 || 1.0
    at(0.21, { type: 'trigger', channel: 8, velocity: 1 })
    at(0.3, { type: 'setStep', channel: 0, step: 1, value: 511 })         // Uint8: 255
    at(0.31, { type: 'setStep', channel: 1, step: 2.5, value: 100 })      // no-op
    at(0.32, { type: 'setStep', channel: 2, step: 16, value: 100 })
    at(0.33, { type: 'setStep', channel: 3, step: 4 })                    // undefined: 0
    at(0.34, { type: 'setStep', channel: 7, step: 0, value: true })
    at(0.7, { type: 'param', param: 'swing', value: 0.35 })
    at(0.9, { type: 'param', param: 'bpm', value: 'fast' })               // NaN: the sequencer stalls
    at(1.1, { type: 'param', param: 'bpm', value: 175 })                  // ...until the counter is reset
    at(1.2, { type: 'play' })
    at(1.55, { type: 'param', param: 'masterVolume', value: 1.4 })
    at(1.6, { type: 'unknown' })
    ev.sort((a, b) => a[0] - b[0])
    list.push({ name: 'js coercions', seed: 2024, frames: Math.floor(2.0 * sr), events: ev })
  }
  return list
}
