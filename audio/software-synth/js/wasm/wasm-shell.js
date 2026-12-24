// AudioWorklet shell for the Rust/WASM engines (../../rust/).
//
// Each `<kind>-processor.js` here registers the same processor name as its
// JavaScript reference in ../, so a host can load either file unchanged. The
// engine's WebAssembly bytes arrive as an ES-module import (base64, written
// by rust/build.mjs): the AudioWorkletGlobalScope has no fetch() and no atob(),
// and a plain import keeps the processor one addModule() call like the others.
//
// Per port message: JSON.stringify → UTF-8 into the instance's memory →
// sx_msg(). Per quantum: sx_process() and two Float32Array copies. Messages
// the engine posts back come out of its outbox as JSON lines. Nothing here
// allocates per sample; the views are rebuilt only when memory grows.

const B64 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/'
const B64_REV = new Uint8Array(128)
for (let i = 0; i < 64; i++) B64_REV[B64.charCodeAt(i)] = i

export function decodeBase64(s) {
  let n = s.length
  while (n > 0 && s[n - 1] === '=') n--
  const out = new Uint8Array((n * 3) >> 2)
  let o = 0, acc = 0, bits = 0
  for (let i = 0; i < n; i++) {
    acc = (acc << 6) | B64_REV[s.charCodeAt(i)]
    bits += 6
    if (bits >= 8) { bits -= 8; out[o++] = (acc >> bits) & 0xff }
  }
  return out
}

function utf8Encode(str, mem, ptr) {
  let o = ptr
  for (let i = 0; i < str.length; i++) {
    let c = str.charCodeAt(i)
    if (c >= 0xd800 && c < 0xdc00 && i + 1 < str.length) {
      const d = str.charCodeAt(i + 1)
      if (d >= 0xdc00 && d < 0xe000) { c = 0x10000 + ((c - 0xd800) << 10) + (d - 0xdc00); i++ }
    }
    if (c < 0x80) mem[o++] = c
    else if (c < 0x800) { mem[o++] = 0xc0 | (c >> 6); mem[o++] = 0x80 | (c & 63) }
    else if (c < 0x10000) { mem[o++] = 0xe0 | (c >> 12); mem[o++] = 0x80 | ((c >> 6) & 63); mem[o++] = 0x80 | (c & 63) }
    else { mem[o++] = 0xf0 | (c >> 18); mem[o++] = 0x80 | ((c >> 12) & 63); mem[o++] = 0x80 | ((c >> 6) & 63); mem[o++] = 0x80 | (c & 63) }
  }
  return o - ptr
}

function utf8Decode(mem, ptr, len) {
  let s = ''
  const end = ptr + len
  for (let i = ptr; i < end;) {
    const b = mem[i++]
    if (b < 0x80) s += String.fromCharCode(b)
    else if (b < 0xe0) s += String.fromCharCode(((b & 31) << 6) | (mem[i++] & 63))
    else if (b < 0xf0) s += String.fromCharCode(((b & 15) << 12) | ((mem[i++] & 63) << 6) | (mem[i++] & 63))
    else {
      const c = ((b & 7) << 18) | ((mem[i++] & 63) << 12) | ((mem[i++] & 63) << 6) | (mem[i++] & 63)
      s += String.fromCodePoint(c)
    }
  }
  return s
}

// Typed arrays (sample data, tables) stringify as objects; send them as arrays.
function replacer(_k, v) {
  return ArrayBuffer.isView(v) ? Array.from(v) : v
}

/** Compile once per module, instantiate per node. */
export function defineWasmProcessor(name, base64, { stereo = true } = {}) {
  const module = new WebAssembly.Module(decodeBase64(base64))

  class WasmSynthProcessor extends AudioWorkletProcessor {
    constructor(options) {
      super(options)
      this.inst = new WebAssembly.Instance(module, {})
      this.ex = this.inst.exports
      const seed = options?.processorOptions?.seed
      const lo = seed !== undefined ? seed >>> 0 : (Math.random() * 4294967296) >>> 0
      const hi = seed !== undefined ? 0 : (Math.random() * 4294967296) >>> 0
      this.ex.sx_init(sampleRate, lo, hi)
      this.failed = false
      this.dropped = 0
      this._bind()
      this.port.onmessage = (e) => this.deliver(e.data)
      // Messages to apply before the first quantum (a preset, a note): the
      // port's first message can arrive after rendering has started, and an
      // OfflineAudioContext may finish before it arrives at all.
      for (const m of options?.processorOptions?.messages ?? []) this.deliver(m)
    }

    _bind() {
      this.buffer = this.ex.memory.buffer
      this.u8 = new Uint8Array(this.buffer)
      this.outL = new Float32Array(this.buffer, this.ex.sx_out_l(), 4096)
      this.outR = new Float32Array(this.buffer, this.ex.sx_out_r(), 4096)
    }

    deliver(msg) {
      if (this.failed) return
      try {
        const json = JSON.stringify(msg, replacer)
        // UTF-8 needs at most 3 bytes per UTF-16 unit.
        const ptr = this.ex.sx_msg_buf(json.length * 3)
        if (this.ex.memory.buffer !== this.buffer) this._bind()
        const len = utf8Encode(json, this.u8, ptr)
        this.ex.sx_msg(len)
        if (this.ex.memory.buffer !== this.buffer) this._bind()
        this._flush()
      } catch (err) {
        this._fail(err)
      }
    }

    _flush() {
      // The outbox is bounded; report an overflow rather than lose messages silently.
      const dropped = this.ex.sx_outbox_dropped()
      if (dropped !== this.dropped) {
        this.dropped = dropped
        this.port.postMessage({ type: 'wasmOverflow', dropped, highWater: this.ex.sx_outbox_high_water() })
      }
      const len = this.ex.sx_outbox_len()
      if (len === 0) return
      const text = utf8Decode(this.u8, this.ex.sx_outbox(), len)
      this.ex.sx_outbox_clear()
      for (const line of text.split('\n')) if (line) this.port.postMessage(JSON.parse(line))
    }

    _fail(err) {
      this.failed = true
      this.port.postMessage({ type: 'wasmError', message: String(err && err.message || err) })
    }

    process(_inputs, outputs) {
      const out = outputs[0]
      if (!out || out.length === 0) return true
      if (this.failed) { for (const ch of out) ch.fill(0); return true }
      const n = out[0].length
      try {
        this.ex.sx_process(n, typeof currentTime === 'number' ? currentTime : 0)
        if (this.ex.memory.buffer !== this.buffer) this._bind()
        out[0].set(this.outL.subarray(0, n))
        // A mono engine (Synthex's voice) writes channel 0 only, like its reference.
        if (stereo && out.length > 1) out[1].set(this.outR.subarray(0, n))
        this._flush()
      } catch (err) {
        this._fail(err)
      }
      return true
    }
  }

  registerProcessor(name, WasmSynthProcessor)
  return WasmSynthProcessor
}
