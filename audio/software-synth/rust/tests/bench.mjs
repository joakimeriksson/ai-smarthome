// Speed: each Rust/WASM engine against its JavaScript reference.
//
//   node rust/tests/bench.mjs [kind ...]
//
// Renders every parity scenario (all presets: full chords, FX as each preset
// sets them) through both engines in Node and reports the share of real time
// each needs on one core, plus the cost per 128-frame quantum. Every worklet in
// the studio shares ONE audio thread, so the sum over tracks is what has to fit.

import { existsSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { loadProcessor, render } from './harness.mjs'
import { KINDS, scenariosFor } from './parity.mjs'

const HERE = dirname(fileURLToPath(import.meta.url))
const ROOT = resolve(HERE, '../..')
const SR = 48000

async function time(cls, list) {
  // One warm-up pass so both JITs reach their steady state.
  render(cls, list[0])
  let frames = 0
  const t0 = performance.now()
  for (const sc of list) { render(cls, sc); frames += sc.frames }
  return { ms: performance.now() - t0, frames }
}

const wanted = process.argv.slice(2).filter(a => !a.startsWith('--'))
const kinds = (wanted.length ? wanted : Object.keys(KINDS))
  .filter(k => existsSync(resolve(ROOT, `js/wasm/${k}-processor.js`)))
console.log('engine       JS % RT   WASM % RT   speed-up   WASM us/quantum')
for (const kind of kinds) {
  const spec = KINDS[kind]
  const list = await scenariosFor(kind, SR)
  const ref = await loadProcessor(pathToFileURL(resolve(ROOT, spec.ref ?? `js/${kind}-processor.js`)).href, spec.processor)
  const rs = await loadProcessor(pathToFileURL(resolve(ROOT, `js/wasm/${kind}-processor.js`)).href, spec.processor)
  const a = await time(ref, list)
  const b = await time(rs, list)
  const rt = (r) => (r.ms / 1000) / (r.frames / SR) * 100
  const quantum = (b.ms * 1000) / (b.frames / 128)
  console.log(`${kind.padEnd(10)} ${rt(a).toFixed(2).padStart(8)}  ${rt(b).toFixed(2).padStart(10)}  ${(a.ms / b.ms).toFixed(2).padStart(8)}x  ${quantum.toFixed(1).padStart(12)}`)
}
