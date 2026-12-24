// SID parity scenarios: the generic per-preset ones (exactly as parity.mjs
// builds them) plus what only the SID processor has — chip model switches,
// GT2 tables sent and re-pointed mid-note (short, oversized and junk tables,
// fractional pointers), portamento, pitch bend, delayed vibrato, the layer
// oscillator, idle chips waking up, odd message values (null, missing,
// out-of-range voices), and other sample rates and block sizes, including a
// 4096-frame block where the JS cycle budget wraps int32.

import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = dirname(fileURLToPath(import.meta.url))
const DATA = resolve(HERE, '../../../synthex/packages/studio/public/synths/sid.json')

export function scenarios(sr, { quick, lcg, presetMessages, pitchedScenario }) {
  const data = JSON.parse(readFileSync(DATA, 'utf8'))
  const presets = data.presets
  const byName = n => presets.find(p => p.name === n) ?? presets[0]

  // The generic list, built the way parity.mjs builds it.
  const list = presets.map((preset, i) => {
    const seed = 1000 + i * 7919
    return { name: preset.name ?? `#${i}`, seed, ...pitchedScenario('sid', preset, data.params, 3, seed, sr) }
  })

  const make = (name, seconds, build, opts = {}) => {
    const rate = opts.sr ?? sr
    const ev = []
    const at = (sec, msg) => ev.push([Math.floor(sec * rate), msg])
    build(at, rate)
    ev.sort((a, b) => a[0] - b[0])
    list.push({ name, seed: 4242 + list.length, frames: opts.frames ?? Math.floor(seconds * rate), events: ev, ...opts })
  }
  const load = (at, t, preset) => { for (const m of presetMessages('sid', preset)) at(t, m) }
  const note = (at, t, voice, n, len, velocity = 100) => {
    at(t, { type: 'noteOn', voice, note: n, velocity })
    at(t + len, { type: 'noteOff', voice })
  }

  make('x chipModel 8580 <-> 6581', 1.6, at => {
    load(at, 0, byName('Hubbard Filter Bass'))
    at(0.005, { type: 'chipModel', value: 8580 })
    note(at, 0.02, 0, 36, 0.5)
    note(at, 0.1, 1, 48, 0.6, 70)
    at(0.4, { type: 'param', param: 'filterReso', value: 15 })
    at(0.55, { type: 'chipModel', value: 6581 })
    note(at, 0.7, 2, 55, 0.5)
    at(0.9, { type: 'chipModel', value: '8580' }) // a string is not === 8580
    at(1.1, { type: 'chipModel', value: 8580 })
  })

  make('x portamento + pitch bend', 1.8, at => {
    load(at, 0, byName('Hubbard Lead'))
    at(0, { type: 'param', param: 'portamento', value: true })
    at(0, { type: 'param', param: 'portamentoTime', value: 0.3 })
    at(0, { type: 'param', param: 'pitchBendRange', value: 7 })
    const run = [60, 67, 64, 72, 72, 55]
    run.forEach((n, i) => note(at, 0.02 + i * 0.2, i % 3, n, 0.25))
    at(0.5, { type: 'param', param: 'pitchBend', value: 0.5 })
    at(0.8, { type: 'param', param: 'pitchBend', value: -1 })
    // A preset keeps the performance controls.
    load(at, 1.0, byName('Galway PWM Lead'))
    note(at, 1.05, 0, 48, 0.3)
    note(at, 1.25, 0, 60, 0.3)
    at(1.3, { type: 'param', param: 'portamentoTime', value: 0 })
    note(at, 1.45, 1, 41, 0.2)
  })

  make('x delayed vibrato', 1.6, at => {
    load(at, 0, byName('Galway Vibrato Lead'))
    at(0, { type: 'param', param: 'vibDepth', value: 45 })
    at(0, { type: 'param', param: 'vibRate', value: 6.3 })
    at(0, { type: 'param', param: 'vibDelay', value: 0.1 })
    note(at, 0.02, 0, 69, 0.9)
    note(at, 0.3, 1, 76, 0.5)
    at(0.7, { type: 'param', param: 'vibDepth', value: 0 }) // drops the offset mid-note
    at(0.9, { type: 'param', param: 'vibDepth', value: true }) // `true > 0`
    at(1.1, { type: 'param', param: 'vibRate', value: null })
  })

  make('x layer oscillator + delay', 1.6, at => {
    load(at, 0, byName('Hubbard Echo Blip'))
    note(at, 0.02, 0, 60, 0.4)
    at(0.3, { type: 'param', param: 'layerOn', value: true })
    at(0.3, { type: 'param', param: 'layerDetune', value: 12 })
    at(0.3, { type: 'param', param: 'layerFine', value: 3.7 })
    at(0.3, { type: 'param', param: 'layerDelay', value: 4 })
    at(0.3, { type: 'param', param: 'layerWave', value: 0x21 })
    note(at, 0.35, 1, 48, 0.5)
    note(at, 0.45, 2, 52, 0.05) // released before the delayed layer gate fires
    at(0.6, { type: 'param', param: 'layerPW', value: 300 })
    note(at, 0.7, 1, 50, 0.4)
    // A preset replaces the patch: the layer keys above are gone after this.
    load(at, 1.0, byName('Galway PWM Bass'))
    note(at, 1.05, 2, 40, 0.3)
  })

  make('x GT2 tables re-sent and re-pointed', 2.0, at => {
    load(at, 0, byName('Major Arp'))
    note(at, 0.02, 0, 60, 0.8)
    // A short wavetable (reads past its end are undefined) with a jump.
    const lt = [0x41, 0x00, 0x21, 0x01, 0xff], rt = [0x00, 0x0c, 0x80, 0xa0, 0x02]
    at(0.2, { type: 'tableData', tableType: 0, ltable: lt, rtable: rt.slice(0, 3) })
    at(0.25, { type: 'tableStartPtrs', ptrs: { wave: 1 } })
    note(at, 0.3, 1, 64, 0.5)
    // Junk bytes: wrap modulo 256, NaN -> 0, fractions truncate.
    at(0.5, { type: 'tableData', tableType: 1, ltable: [0x88, 0x04, 0xff, 300, -5, 1.5], rtable: [0x40, 0x20, 0x01, 'x', null, 0xf0] })
    at(0.5, { type: 'tableStartPtrs', ptrs: { pulse: 1 } })
    note(at, 0.55, 2, 67, 0.6)
    at(0.7, { type: 'tableStartPtrs', ptrs: { wave: 1.5, pulse: 2 } }) // fractional pointer
    note(at, 0.75, 0, 62, 0.3)
    // Filter table: cutoff, a sweep, a type/reso step, a jump.
    at(0.9, { type: 'tableData', tableType: 2, ltable: [0x00, 0x08, 0x90, 0xff], rtable: [0x20, 0x05, 0xc0, 0x02] })
    at(0.9, { type: 'param', param: 'filterOn', value: true })
    at(0.95, { type: 'tableStartPtrs', ptrs: { filter: 1 } })
    note(at, 1.0, 1, 57, 0.6)
    at(1.2, { type: 'tableData', tableType: 3, ltable: [1], rtable: [1] }) // ignored
    at(1.2, { type: 'tableData', tableType: 1.5, ltable: [1], rtable: [1] }) // ignored
    at(1.25, { type: 'tableData', tableType: 0, ltable: 7, rtable: [] }) // a length: 7 zeros
    at(1.3, { type: 'tableEnabled', value: 0 })
    note(at, 1.35, 2, 59, 0.2)
    at(1.5, { type: 'tableEnabled', value: 'yes' })
    at(1.5, { type: 'tableStartPtrs' }) // no ptrs: only resets the filter table
    note(at, 1.55, 0, 65, 0.3)
  })

  make('x preset swaps under held notes', 1.8, at => {
    load(at, 0, byName('Laser Harp'))
    note(at, 0.02, 0, 57, 1.2)
    note(at, 0.1, 1, 64, 1.2)
    load(at, 0.4, byName('Filter Acid'))
    note(at, 0.45, 2, 45, 0.3)
    load(at, 0.8, byName('Hubbard Snare'))
    note(at, 0.85, 2, 50, 0.1)
    load(at, 1.1, byName('Triangle Sparkle'))
    at(1.15, { type: 'preset' }) // no params: ignored
    note(at, 1.2, 2, 72, 0.3)
  })

  make('x odd message values', 1.6, at => {
    load(at, 0, byName('Sync Lead'))
    at(0.01, { type: 'noteOn', voice: 0, note: 60 }) // no velocity
    at(0.02, { type: 'noteOn', voice: 3, note: 60, velocity: 90 }) // no such voice
    at(0.02, { type: 'noteOn', voice: -1, note: 60, velocity: 90 })
    at(0.02, { type: 'noteOn', voice: 1.5, note: 60, velocity: 90 })
    at(0.03, { type: 'noteOff', voice: 7 })
    at(0.1, { type: 'param', param: 'osc2SweepSpeed', value: 2.5 }) // decayRates[2.5] is undefined
    at(0.1, { type: 'param', param: 'osc2EnvAmt', value: 0.4 })
    note(at, 0.12, 1, 62, 0.3, 120)
    at(0.2, { type: 'param', param: 'filterCutoff', value: null })
    at(0.25, { type: 'param', param: 'filterVelAmt', value: 0.5 })
    at(0.25, { type: 'param', param: 'filterEnvAmt', value: -0.6 })
    note(at, 0.3, 2, 48, 0.4, 30)
    at(0.4, { type: 'param', param: 'noSuchParam', value: 3 })
    at(0.45, { type: 'param', param: 'pulseWidth' }) // value undefined -> NaN
    note(at, 0.5, 0, 55, 0.2)
    at(0.6, { type: 'param', param: 'osc2Detune', value: 0.7 })
    at(0.6, { type: 'param', param: 'masterVolume', value: 9.9 })
    at(0.7, { type: 'param', param: 'osc2EnvAmt' }) // undefined !== 0: sweep still arms
    note(at, 0.72, 1, 67, 0.3)
    at(0.8, { type: 'noteOn', voice: 2, velocity: 80 }) // no note
    at(0.9, { type: 'noteOn', voice: 2, velocity: 80 })
    at(1.0, { type: 'noteOff', voice: 2 })
    at(1.1, { type: 'unknownType', value: 1 })
    at(1.1, { type: 'param', param: 'hardSync', value: 0 })
    at(1.1, { type: 'param', param: 'ringMod', value: 1 })
    note(at, 1.15, 0, 52, 0.3)
  })

  make('x idle chips wake', 3.0, at => {
    load(at, 0, byName('Hubbard Blip'))
    note(at, 0.02, 0, 72, 0.05)
    // Long enough after the release for every chip to idle (IDLE_SAMPLES).
    at(1.2, { type: 'param', param: 'filterOn', value: true }) // register writes wake them
    at(1.6, { type: 'param', param: 'filterMode', value: 32 })
    note(at, 2.2, 1, 60, 0.1)
  })

  // Other rates and partitions: 44.1 kHz with 96-frame blocks and a partial
  // last block, and 4096-frame blocks (the JS cycle budget wraps int32 there,
  // so most of each block is the held last sample — as in the reference).
  make('x 44.1 kHz, 96-frame blocks', 1.2, (at, rate) => {
    load(at, 0, byName('Galway Fat PWM'))
    note(at, 0.02, 0, 48, 0.5)
    note(at, 0.3, 1, 55, 0.5)
    note(at, 0.6, 2, 62, 0.4)
  }, { sr: 44100, block: 96, frames: Math.floor(1.2 * 44100) + 37 })
  make('x 4096-frame blocks', 1.0, at => {
    load(at, 0, byName('Ring Bell'))
    note(at, 0.0, 0, 60, 0.5)
    note(at, 0.2, 1, 67, 0.5)
  }, { block: 4096 })

  return list
}
