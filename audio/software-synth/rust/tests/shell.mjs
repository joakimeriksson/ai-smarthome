// The worklet shell's own behaviour, beyond parity:
//   - a trap in the engine restarts it with the track's state instead of
//     silencing the node for good (and gives up after repeated traps);
//   - NaN / Infinity in a message reach the engine as themselves;
//   - a message JSON cannot carry is dropped, not fatal.
//
//   node rust/tests/shell.mjs

import { dirname, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { loadProcessor, render, compare } from './harness.mjs'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '../..')
const fm = await loadProcessor(pathToFileURL(resolve(ROOT, 'js/wasm/fm-processor.js')).href, 'fm-synth-processor')
const ref = await loadProcessor(pathToFileURL(resolve(ROOT, 'js/fm-processor.js')).href, 'fm-synth-processor')
let failures = 0
const check = (ok, what) => { console.log(`${ok ? 'ok  ' : 'FAIL'} ${what}`); if (!ok) failures++ }

// A sound that is clearly not the default: an all-carrier algorithm, loud reverb.
const state = [
  { type: 'param', param: 'algorithm', value: 7 },
  { type: 'param', param: 'fx.reverb.enabled', value: true },
  { type: 'param', param: 'fx.reverb.mix', value: 0.6 },
  { type: 'param', param: 'masterVolume', value: 0.4 },
]
const note = (v, n) => ({ type: 'noteOn', voice: v, note: n, velocity: 100 })

// 1. Trap mid-render: the engine restarts with its state, plays the next note.
{
  const node = new fm({ processorOptions: { seed: 1 } })
  for (const m of state) node.port.onmessage({ data: m })
  node.port.onmessage({ data: note(0, 60) })
  const L = new Float32Array(128), R = new Float32Array(128)
  for (let i = 0; i < 20; i++) node.process([[]], [[L, R]])
  const real = node.ex.sx_process
  node.ex.sx_process = () => { node.ex.sx_process = real; throw new WebAssembly.RuntimeError('unreachable (injected)') }
  node.process([[]], [[L, R]])
  const err = node.port.sent.find(m => m.type === 'wasmError')
  check(err?.restarted === true, 'a trap in process() restarts the engine and says so')
  check(L.every(x => x === 0), 'the trapped quantum is silent rather than stale')
  // After the restart, a note must sound exactly as on a fresh engine given the same state.
  node.port.sent.length = 0
  const fresh = new fm({ processorOptions: { seed: 1 } })
  for (const m of state) fresh.port.onmessage({ data: m })
  node.port.onmessage({ data: note(1, 64) })
  fresh.port.onmessage({ data: note(1, 64) })
  let diff = 0, energy = 0
  for (let i = 0; i < 40; i++) {
    const a = new Float32Array(128), b = new Float32Array(128)
    node.process([[]], [[a, new Float32Array(128)]]); fresh.process([[]], [[b, new Float32Array(128)]])
    for (let k = 0; k < 128; k++) { diff = Math.max(diff, Math.abs(a[k] - b[k])); energy += a[k] * a[k] }
  }
  check(energy > 0 && diff === 0, `the restarted engine kept the track's sound (max diff ${diff}, energy ${energy.toFixed(3)})`)
}

// 2. Repeated traps stop it for good, with a report.
{
  const node = new fm({ processorOptions: { seed: 1 } })
  const L = new Float32Array(128), R = new Float32Array(128)
  const boom = () => { throw new WebAssembly.RuntimeError('unreachable (injected)') }
  for (let i = 0; i < 6; i++) { node.ex.sx_process = boom; node.process([[]], [[L, R]]) }
  check(node.failed === true && node.port.sent.some(m => m.type === 'wasmError' && m.restarted === false),
    'repeated traps stop the engine and report it')
}

// 3. Non-finite numbers travel as themselves: a NaN master volume silences the
//    reference (NaN output, clamped to NaN); it must do the same to the port.
{
  const sc = { frames: 4800, events: [[0, note(0, 60)], [0, { type: 'param', param: 'masterVolume', value: Infinity }]] }
  const a = render(ref, sc), b = render(fm, sc)
  check(compare(a, b).maxDiff === 0, 'Infinity reaches the engine as Infinity (renders match the reference)')
  const n = { frames: 4800, events: [[0, note(0, 60)], [0, { type: 'param', param: 'feedback', value: -Infinity }]] }
  check(compare(render(ref, n), render(fm, n)).maxDiff === 0, '-Infinity likewise')
}

// 4. A message JSON cannot carry is dropped with a report; the engine plays on.
{
  const node = new fm({ processorOptions: { seed: 1 } })
  const cyclic = { type: 'param', param: 'feedback' }; cyclic.value = cyclic
  node.port.onmessage({ data: cyclic })
  node.port.onmessage({ data: note(0, 60) })
  const L = new Float32Array(128), R = new Float32Array(128)
  let e = 0
  for (let i = 0; i < 10; i++) { node.process([[]], [[L, R]]); for (const x of L) e += x * x }
  check(!node.failed && e > 0 && node.port.sent.some(m => m.type === 'wasmError'), 'an unserialisable message is dropped, not fatal')
}

process.exit(failures ? 1 : 0)
