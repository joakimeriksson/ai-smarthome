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

// JSON with JavaScript's numbers intact: typed arrays become arrays, BigInt
// becomes a number, and NaN / ±Infinity (which JSON.stringify writes as null)
// travel as bare NaN / Infinity / -Infinity tokens that host::json accepts.
const NONFINITE = '\u0000nonfinite:'
function replacer(_k, v) {
  if (ArrayBuffer.isView(v)) return Array.from(v, x => typeof x === 'bigint' ? Number(x) : x)
  if (typeof v === 'number' && !Number.isFinite(v)) return NONFINITE + String(v)
  if (typeof v === 'bigint') return Number(v)
  return v
}
const NONFINITE_RE = /"\\u0000nonfinite:(NaN|Infinity|-Infinity)"/g
function serialize(msg) {
  const json = JSON.stringify(msg, replacer)
  return json === undefined ? 'null' : json.replace(NONFINITE_RE, '$1')
}

// Messages that play notes rather than set state: not replayed after a restart.
const EVENT_TYPES = new Set(['noteOn', 'noteOff', 'trigger', 'bend', 'pressure', 'lfoSync'])
// A preset or patch replaces the whole sound: earlier state messages are moot.
const RESET_TYPES = new Set(['preset', 'patch'])
const MAX_RESTARTS = 3
const RESTART_WINDOW_S = 2

/**
 * One state message's slot in the replay log: the last message per
 * (type, parameter) is all a restart needs.
 */
function stateKey(msg) {
  const sub = msg.param ?? msg.path ?? msg.tableType ?? msg.channel ?? msg.voice ?? ''
  return `${msg.type}:${sub}`
}

/** Compile once per module, instantiate per node. */
export function defineWasmProcessor(name, base64, { stereo = true } = {}) {
  const module = new WebAssembly.Module(decodeBase64(base64))

  class WasmSynthProcessor extends AudioWorkletProcessor {
    constructor(options) {
      super(options)
      this.seed = options?.processorOptions?.seed
      this.failed = false
      this.dropped = 0
      this.state = new Map()         // replay log for a restart, see _restart()
      this.restarts = []             // currentTime of recent restarts
      this._instantiate()
      this.port.onmessage = (e) => this.deliver(e.data)
      // Messages to apply before the first quantum (a preset, a note): the
      // port's first message can arrive after rendering has started, and an
      // OfflineAudioContext may finish before it arrives at all.
      for (const m of options?.processorOptions?.messages ?? []) this.deliver(m)
    }

    _instantiate() {
      this.inst = new WebAssembly.Instance(module, {})
      // A plain copy of the exports (same functions, same memory): the export
      // object itself is frozen, and tests inject a trap through this one.
      this.ex = { ...this.inst.exports }
      const s = this.seed
      const lo = s !== undefined ? s >>> 0 : (Math.random() * 4294967296) >>> 0
      const hi = s !== undefined ? 0 : (Math.random() * 4294967296) >>> 0
      this.ex.sx_init(sampleRate, lo, hi)
      this.dropped = 0
      this._bind()
    }

    _bind() {
      this.buffer = this.ex.memory.buffer
      this.u8 = new Uint8Array(this.buffer)
      this.outL = new Float32Array(this.buffer, this.ex.sx_out_l(), 4096)
      this.outR = new Float32Array(this.buffer, this.ex.sx_out_r(), 4096)
    }

    _send(json) {
      // UTF-8 needs at most 3 bytes per UTF-16 unit.
      const ptr = this.ex.sx_msg_buf(json.length * 3)
      if (this.ex.memory.buffer !== this.buffer) this._bind()
      const len = utf8Encode(json, this.u8, ptr)
      const status = this.ex.sx_msg(len)
      if (this.ex.memory.buffer !== this.buffer) this._bind()
      return status
    }

    deliver(msg) {
      if (this.failed) return
      let json
      try {
        json = serialize(msg)
      } catch (err) {
        // A message JSON cannot carry (a cycle): drop it, as a bad message to
        // the JS processor would only have affected itself.
        this._report(err, false)
        return
      }
      try {
        if (this._send(json) !== 0) this._report(new Error(`unparsable message ${json.slice(0, 80)}`), false)
        else if (msg && typeof msg === 'object' && !EVENT_TYPES.has(msg.type)) {
          if (RESET_TYPES.has(msg.type)) this.state.clear()
          const key = stateKey(msg)
          this.state.delete(key)
          this.state.set(key, json)
        }
        this._flush()
      } catch (err) {
        // The engine trapped on this message: restart without it.
        this._restart(err)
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

    _report(err, restarted) {
      this.port.postMessage({ type: 'wasmError', message: String((err && err.message) || err), restarted })
    }

    /**
     * A trap (a Rust panic is `unreachable` under panic=abort) leaves the
     * instance's memory in an unknown state, so the engine is started fresh
     * and the state messages since the last preset are replayed: the track
     * keeps its sound and only the notes that were sounding are lost. A
     * message that trapped is not in the log, so it cannot trap again. More
     * than MAX_RESTARTS within RESTART_WINDOW_S stops the engine for good.
     */
    _restart(err) {
      const now = typeof currentTime === 'number' ? currentTime : 0
      this.restarts = this.restarts.filter(t => now - t < RESTART_WINDOW_S)
      this.restarts.push(now)
      if (this.restarts.length > MAX_RESTARTS) {
        this.failed = true
        this._report(err, false)
        return
      }
      this._report(err, true)
      try {
        this._instantiate()
        for (const json of this.state.values()) this._send(json)
        this.ex.sx_outbox_clear()
      } catch (again) {
        this.failed = true
        this._report(again, false)
      }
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
        for (const ch of out) ch.fill(0)
        this._restart(err)
      }
      return true
    }
  }

  registerProcessor(name, WasmSynthProcessor)
  return WasmSynthProcessor
}
