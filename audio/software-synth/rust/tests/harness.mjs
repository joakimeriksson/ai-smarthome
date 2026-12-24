// Node harness that runs an AudioWorkletProcessor without a browser: the
// globals a worklet sees (sampleRate, currentTime, AudioWorkletProcessor,
// registerProcessor) are stubbed, and process() is called block by block.
// The same harness runs the JavaScript reference processors in js/ and the
// Rust/WASM shells in js/wasm/, so the two can be compared sample for sample.
//
// Math.random is replaced by SplitMix64 (the generator in rust/crates/host),
// seeded per instance, so a port that draws random numbers in the reference's
// order renders the same noise.

const registry = new Map()
let sharedTime = 0

globalThis.sampleRate = 48000
Object.defineProperty(globalThis, 'currentTime', { get: () => sharedTime, configurable: true })

class StubPort {
  constructor() { this.onmessage = null; this.sent = [] }
  postMessage(m) { this.sent.push(m) }
}
globalThis.AudioWorkletProcessor = class AudioWorkletProcessor {
  constructor() { this.port = new StubPort() }
}
globalThis.registerProcessor = (name, cls) => { registry.set(name, cls) }

// --- SplitMix64, bit-identical to host::Rng ---------------------------------
const M64 = (1n << 64n) - 1n
let rngState = 0n
function splitmix() {
  rngState = (rngState + 0x9E3779B97F4A7C15n) & M64
  let z = rngState
  z = ((z ^ (z >> 30n)) * 0xBF58476D1CE4E5B9n) & M64
  z = ((z ^ (z >> 27n)) * 0x94D049BB133111EBn) & M64
  return z ^ (z >> 31n)
}
const nativeRandom = Math.random
export function seedRandom(seed) {
  rngState = BigInt(seed >>> 0)
  Math.random = () => Number(splitmix() >> 11n) / 9007199254740992
}
export function restoreRandom() { Math.random = nativeRandom }

export async function loadProcessor(file, name) {
  await import(file)
  const cls = registry.get(name)
  if (!cls) throw new Error(`${file} did not register ${name}`)
  return cls
}

/**
 * Render a scenario: `events` are [frame, message] pairs (sorted), delivered at
 * the start of the block containing that frame, as a MessagePort would.
 * Returns { left, right, posted } where posted lists [frame, message].
 */
/**
 * With `exact`, a block is split at each event's frame so the message lands
 * on that exact sample whatever the block size: that is how render partition
 * independence is tested (the same events, cut into different blocks, must
 * give the same samples).
 */
export function render(cls, { seed = 12345, frames, events, block = 128, sr = 48000, exact = false }) {
  globalThis.sampleRate = sr
  seedRandom(seed)
  const inst = new cls({ processorOptions: { seed } })
  const left = new Float32Array(frames)
  const right = new Float32Array(frames)
  const posted = []
  const L = new Float32Array(block), R = new Float32Array(block)
  let ei = 0
  for (let f = 0; f < frames;) {
    let n = Math.min(block, frames - f)
    if (exact && ei < events.length && events[ei][0] > f) n = Math.min(n, events[ei][0] - f)
    sharedTime = f / sr
    while (ei < events.length && events[ei][0] < f + (exact ? 1 : n)) {
      const msg = structuredClone(events[ei][1])
      inst.port.onmessage?.({ data: msg })
      ei++
    }
    const outL = n === block ? L : new Float32Array(n)
    const outR = n === block ? R : new Float32Array(n)
    outL.fill(0); outR.fill(0)
    inst.process([[]], [[outL, outR]], {})
    left.set(outL, f); right.set(outR, f)
    for (const m of inst.port.sent) posted.push([f, m])
    inst.port.sent.length = 0
    f += n
  }
  restoreRandom()
  return { left, right, posted }
}

export function compare(a, b) {
  let maxDiff = 0, first = -1, peak = 0, sumSq = 0
  for (const ch of ['left', 'right']) {
    const x = a[ch], y = b[ch]
    for (let i = 0; i < x.length; i++) {
      const d = Math.abs(x[i] - y[i])
      if (!(d <= maxDiff)) { // also catches NaN
        if (first < 0 && !(d <= 1e-6)) first = i
        maxDiff = Number.isNaN(d) ? Infinity : d
      }
      peak = Math.max(peak, Math.abs(x[i]))
      sumSq += x[i] * x[i]
    }
  }
  const rms = Math.sqrt(sumSq / (a.left.length * 2))
  return { maxDiff, first, peak, rms }
}
