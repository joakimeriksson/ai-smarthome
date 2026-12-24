// Parity: every Rust/WASM engine against its JavaScript reference.
//
//   node rust/tests/parity.mjs [kind ...] [--quick] [--verbose]
//
// For each factory preset (from the studio's public/synths/<kind>.json) a
// scenario is played through both engines: the preset message the studio
// sends, chords, a legato line, a voice steal, note-offs into the release,
// and random parameter moves drawn from the synth's editable parameter list.
// Both renders must agree to within TOLERANCE on every sample, and post the
// same messages back. This is the FM-1 projects' rule for an engine rewrite:
// the old engine is the oracle, compared sample for sample on every preset.

import { existsSync, readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { loadProcessor, render, compare } from './harness.mjs'

const HERE = dirname(fileURLToPath(import.meta.url))
const ROOT = resolve(HERE, '../..')                      // audio/software-synth
const DATA = resolve(ROOT, 'synthex/packages/studio/public/synths')

// f32 output: anything under ~1e-6 is the last bit of a float. The engines
// compute in f64 like the JS, so honest ports land at 0 or within an ulp.
export const TOLERANCE = 2e-6

const args = process.argv.slice(2)
const quick = args.includes('--quick')
const verbose = args.includes('--verbose')

// Scenario dice, independent of the engines' Math.random.
function lcg(seed) {
  let s = seed >>> 0
  return () => { s = (Math.imul(s, 1664525) + 1013904223) >>> 0; return s / 4294967296 }
}

function randomParamValue(p, rnd) {
  if (p.type === 'toggle') return rnd() < 0.5
  if (p.type === 'select') return Number(p.options[Math.floor(rnd() * p.options.length)].value)
  if (p.values) return p.values[Math.floor(rnd() * p.values.length)]
  const v = p.min + rnd() * (p.max - p.min)
  return p.step ? Math.round(v / p.step) * p.step : v
}

function presetMessages(kind, preset) {
  const msgs = []
  if (!preset.params) return msgs
  const extras = {}
  if (kind === 'ws') {
    const empty = { steps: [], loopMode: 0, speed: 1.0 }
    extras.seqA = preset.seqA ?? empty
    extras.seqB = preset.seqB ?? empty
  }
  msgs.push({ type: 'preset', params: preset.params, fx: preset.fx ?? {}, ...extras })
  if (kind === 'sid') {
    const t = preset.tables
    if (!t) msgs.push({ type: 'tableEnabled', value: false })
    else {
      const empty = () => new Array(255).fill(0)
      ;[t.wtbl, t.ptbl, t.ftbl].forEach((tbl, i) => msgs.push({
        type: 'tableData', tableType: i, ltable: tbl ? tbl.lt : empty(), rtable: tbl ? tbl.rt : empty() }))
      msgs.push({ type: 'tableStartPtrs', ptrs: { wave: t.wavePtr ?? 0, pulse: t.pulsePtr ?? 0, filter: t.filterPtr ?? 0 } })
      msgs.push({ type: 'tableEnabled', value: true })
    }
  }
  return msgs
}

/** Pitched synths: chords, a legato run, a steal, releases, parameter moves. */
function pitchedScenario(kind, preset, params, polyphony, seed, sr) {
  const rnd = lcg(seed)
  const ev = []
  const at = (sec, msg) => ev.push([Math.floor(sec * sr), msg])
  for (const m of presetMessages(kind, preset)) at(0, m)
  const vel = () => 40 + Math.floor(rnd() * 87)
  const chord = [48, 55, 60, 64, 67].slice(0, polyphony)
  chord.forEach((n, v) => at(0.01 + v * 0.003, { type: 'noteOn', voice: v, note: n, velocity: vel() }))
  chord.forEach((_, v) => at(0.45 + v * 0.01, { type: 'noteOff', voice: v }))
  // A run on the last voices, overlapping (legato flag for the synths that read it).
  const lead = polyphony - 1
  const run = [72, 74, 76, 79, 81, 84]
  run.forEach((n, i) => {
    at(0.5 + i * 0.07, { type: 'noteOn', voice: lead, note: n, velocity: vel(), legato: i > 0 })
  })
  at(0.5 + run.length * 0.07, { type: 'noteOff', voice: lead })
  // Steal voice 0 while it releases, at a low note.
  at(0.62, { type: 'noteOn', voice: 0, note: 36, velocity: 100 })
  at(0.9, { type: 'noteOff', voice: 0 })
  // Parameter moves while notes sound.
  const editable = params.filter(p => !p.perChannel)
  for (let i = 0; i < (quick ? 3 : 6) && editable.length; i++) {
    const p = editable[Math.floor(rnd() * editable.length)]
    at(0.2 + rnd() * 0.8, { type: 'param', param: p.param, value: randomParamValue(p, rnd) })
  }
  ev.sort((a, b) => a[0] - b[0])
  return { frames: Math.floor((quick ? 1.0 : 1.6) * sr), events: ev }
}

/** Drum machine: channel triggers, accents, per-channel edits. */
function drumScenario(kind, preset, params, seed, sr) {
  const rnd = lcg(seed)
  const ev = []
  const at = (sec, msg) => ev.push([Math.floor(sec * sr), msg])
  const pattern = preset.pattern ?? []
  // Play the preset's pattern as the studio does: triggers per 16th at 120 bpm.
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

/** Mini Pops: the preset's keys, its own clock running, struck voices. */
function rhythmBoxScenario(kind, preset, params, seed, sr) {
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

export const KINDS = {
  fm: { processor: 'fm-synth-processor', polyphony: 8 },
  va: { processor: 'va-synth-processor', polyphony: 8 },
  ws: { processor: 'ws-synth-processor', polyphony: 8 },
  pm: { processor: 'pm-synth-processor', polyphony: 8 },
  sid: { processor: 'sid-synth-processor', polyphony: 3 },
  drum: { processor: 'drum-machine-processor', scenario: drumScenario },
  minipops: { processor: 'minipops-processor', scenario: rhythmBoxScenario },
  // The TypeScript engine's own worklet, bundled by packages/engine/scripts/build-worklet.mjs.
  synthex: { processor: 'synthex-voice', ref: 'synthex/packages/engine/dist-worklet/synthex-voice-processor.js' },
}

/**
 * rust/tests/scenarios/<kind>.mjs may export `scenarios(sr)` returning
 * [{ name, seed, frames, events }] to replace (or extend) the generic ones,
 * so a port can test what only its synth has without editing this file.
 */
export async function scenariosFor(kind, sr = 48000) {
  return (await customScenarios(kind, sr)) ?? scenarios(kind, sr)
}

async function customScenarios(kind, sr) {
  const file = resolve(HERE, 'scenarios', `${kind}.mjs`)
  if (!existsSync(file)) return null
  const mod = await import(pathToFileURL(file).href)
  return mod.scenarios(sr, { quick, lcg, randomParamValue, presetMessages, pitchedScenario })
}

export function scenarios(kind, sr = 48000) {
  const spec = KINDS[kind]
  const data = JSON.parse(readFileSync(resolve(DATA, `${kind}.json`), 'utf8'))
  const presets = data.presets.length ? data.presets : [{ name: 'default' }]
  return presets.map((preset, i) => {
    const seed = 1000 + i * 7919
    const sc = spec.scenario
      ? spec.scenario(kind, preset, data.params, seed, sr)
      : pitchedScenario(kind, preset, data.params, spec.polyphony, seed, sr)
    return { name: preset.name ?? `#${i}`, seed, ...sc }
  })
}

async function main() {
  const wanted = args.filter(a => !a.startsWith('--'))
  const kinds = (wanted.length ? wanted : Object.keys(KINDS))
    .filter(k => existsSync(resolve(ROOT, `js/wasm/${k}-processor.js`)))
  let failed = 0
  for (const kind of kinds) {
    const spec = KINDS[kind]
    const ref = await loadProcessor(pathToFileURL(resolve(ROOT, spec.ref ?? `js/${kind}-processor.js`)).href, spec.processor)
    const rs = await loadProcessor(pathToFileURL(resolve(ROOT, `js/wasm/${kind}-processor.js`)).href, spec.processor)
    let worst = 0, bad = 0
    const list = await scenariosFor(kind)
    for (const sc of (quick ? list.slice(0, 4) : list)) {
      const a = render(ref, sc)
      const b = render(rs, sc)
      const c = compare(a, b)
      const posts = JSON.stringify(a.posted) === JSON.stringify(b.posted)
      // Render partition (an FM-1 acceptance rule): cut into odd 37-frame blocks,
      // with every message split onto its exact frame, the port must still
      // render what its reference renders under the same cut, so the port adds
      // no block-level behaviour of its own. (Some references are themselves
      // not partition-independent, e.g. PM moves 7.6e-6 at 37 frames and FM/VA
      // update per block: the oracle is the reference under the same cut.)
      let partition = true
      for (const block of quick ? [] : [37]) {
        const r = render(ref, { ...sc, block, exact: true })
        const p = render(rs, { ...sc, block, exact: true })
        const cp = compare(r, p)
        const same = JSON.stringify(r.posted) === JSON.stringify(p.posted)
        if (cp.maxDiff > TOLERANCE || !same) {
          if (sc.libmSensitive && same) {
            console.log(`  known ${kind} "${sc.name}": ${block}-frame cut differs by ${cp.maxDiff.toExponential(2)}: a last-bit libm difference amplified by hard sync (see the scenario)`)
            continue
          }
          partition = false
          console.log(`  FAIL ${kind} "${sc.name}": ${block}-frame blocks differ from the reference's (max diff ${cp.maxDiff.toExponential(2)}${same ? '' : ', messages differ'})`)
        }
      }
      const ok = c.maxDiff <= TOLERANCE && posts && partition
      worst = Math.max(worst, c.maxDiff)
      if (!ok) bad++
      if (!ok || verbose) {
        console.log(`  ${ok ? 'ok  ' : 'FAIL'} ${kind} "${sc.name}": max diff ${c.maxDiff.toExponential(2)}` +
          `${c.first >= 0 ? ` from frame ${c.first}` : ''}, peak ${c.peak.toFixed(3)}, rms ${c.rms.toFixed(4)}` +
          `${posts ? '' : `, posted ${a.posted.length} vs ${b.posted.length} messages`}`)
      }
      if (c.rms === 0 && !spec.silentOk) console.log(`  warn ${kind} "${sc.name}": reference rendered silence`)
    }
    const ran = quick ? Math.min(4, list.length) : list.length
    console.log(`${bad ? 'FAIL' : 'ok  '} ${kind}: ${ran - bad}/${ran} scenarios match (worst ${worst.toExponential(2)})`)
    failed += bad
  }
  if (!kinds.length) console.log('no WASM engines built (node rust/build.mjs)')
  process.exit(failed ? 1 : 0)
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) await main()
