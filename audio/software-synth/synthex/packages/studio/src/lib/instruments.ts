// Instrument layer — the studio's "plugin" abstraction.
//
// The six standalone synths in ../../../js already share one protocol: a
// single stereo AudioWorkletNode per synth, driven by
//   { type: 'noteOn', voice, note, velocity } | { type: 'noteOff', voice }
//   { type: 'param', param, value }
//   { type: 'preset', params, fx }
// so they can all be hosted here unchanged. Synthex is wrapped through its
// own engine API. Nothing in the standalone pages is modified — the studio
// only loads copies of their processors (see scripts/sync-worklets.mjs).
//
// What runs in the worklets is the Rust/WASM port of each engine (rust/ at
// the repo's software-synth root), behind the same processor names and
// protocol; see ENGINE below.

import { Synth, factoryDefault, PRESETS, type Patch } from '@synthex/engine'

export type InstrumentKind = 'va' | 'ws' | 'sid' | 'fm' | 'pm' | 'drum' | 'minipops' | 'synthex'

export interface InstrumentDef {
  kind: InstrumentKind
  name: string
  subtitle: string
  /**
   * The instrument's own identity, taken from the standalone synth's theme
   * rather than invented here — so a track in the rack is the same colour
   * as the machine you open when you click through to it.
   *
   * `chassis` is the panel material, `ink` is legible text on that material,
   * `accent` is the lit colour (meters, LEDs) and must read on the dark rack.
   */
  chassis: string
  ink: string
  accent: string
  /** Voice count; SID is 3 like the real chip, the rest are 8. */
  polyphony: number
  /** Percussion instruments are driven by channel triggers, not pitches. */
  percussion?: boolean
  /**
   * A rhythm box runs its own clock from the transport's start and plays
   * the rhythm keys that are down; it has no step grid of its own.
   */
  rhythmBox?: boolean
}

export const INSTRUMENTS: InstrumentDef[] = [
  { kind: 'va',      name: 'VA Synth',   subtitle: 'Virtual Analog',
    chassis: '#6a4526', ink: '#ffd9a8', accent: '#ff9d2e', polyphony: 8 },
  { kind: 'ws',      name: 'WaveSynth',  subtitle: 'Wavetable',
    chassis: '#111c31', ink: '#e8eefc', accent: '#ff8c1a', polyphony: 8 },
  { kind: 'sid',     name: 'SID Synth',  subtitle: 'C64 MOS 6581',
    chassis: '#4038c8', ink: '#d5d2ff', accent: '#8f88ff', polyphony: 3 },
  { kind: 'fm',      name: 'FM Synth',   subtitle: 'DX7-style 6-op',
    chassis: '#33291e', ink: '#efe6d6', accent: '#e8842a', polyphony: 8 },
  { kind: 'pm',      name: 'PM Synth',   subtitle: 'Karplus-Strong',
    chassis: '#e8e2d6', ink: '#3a322a', accent: '#c47a3f', polyphony: 8 },
  { kind: 'drum',    name: 'Drums',      subtitle: 'TR-808 Model',
    chassis: '#ded7c9', ink: '#4a3a28', accent: '#e8531f', polyphony: 8, percussion: true },
  { kind: 'minipops', name: 'Mini Pops', subtitle: 'Korg Mini Pops 7 rhythm box',
    chassis: '#27272b', ink: '#e9e4d6', accent: '#ff5a3c', polyphony: 1, rhythmBox: true },
  { kind: 'synthex', name: 'Synthex',    subtitle: 'Elka Synthex tribute',
    chassis: '#17161a', ink: '#e8e2d8', accent: '#d65a1c', polyphony: 8 },
]

export const DRUM_CHANNELS = ['Kick', 'Snare', 'CH Hat', 'OH Hat', 'Clap', 'Tom', 'Rim', 'Cowbell']

/** The Mini Pops 7's ten keys: [A rhythm, B rhythm] per key, as printed on its panel. */
export const MINIPOPS_KEYS: [string, string][] = [
  ['Waltz', 'Jazz Waltz'], ['Samba', 'Meringue'], ['Mambo', 'Cha-cha'], ['Rumba', 'Beguine'],
  ['Tango', 'Habanera'], ['Bossanova', 'Slow Rock'], ['Rock 1', 'Rock 2'], ['Rock 3', 'Rock 4'],
  ['March 2/4', 'March 6/8'], ['Swing', 'Latin Swing'],
]

/** The Mini Pops 7's sounds, in the order its keyboard play maps notes onto them (from C2). */
export const MINIPOPS_VOICES = ['Bass drum', 'Snare 1', 'Snare 2', 'Hi-hat', 'Cymbal 1', 'Cymbal 2',
  'Cow bell', 'Conga', 'Large bongo', 'Small bongo', 'Claves', 'Quijada', 'Guiro', 'Tambourine']

/** Voice-type names, indexed by the processor's `ch.N.type` values. */
export const DRUM_TYPE_NAMES = ['Kick', 'Snare', 'CH Hat', 'OH Hat', 'Clap', 'Tom', 'Rim',
  'Cowbell', 'Cymbal', 'Maraca', 'Conga', 'Claves']

/**
 * Display name for a drum channel: its assigned voice if a kit re-typed it
 * (`ch.N.type` in the track's params), else its default role.
 */
export function drumChannelName(ch: number, params: Record<string, number | string | boolean>): string {
  const t = params[`ch.${ch}.type`]
  if (typeof t === 'number' && DRUM_TYPE_NAMES[t] && t !== ch) return DRUM_TYPE_NAMES[t]
  return DRUM_CHANNELS[ch] ?? `Ch ${ch + 1}`
}

export function instrumentDef(kind: InstrumentKind): InstrumentDef {
  const def = INSTRUMENTS.find(i => i.kind === kind)
  if (!def) throw new Error(`unknown instrument kind: ${kind}`)
  return def
}

/** What every track's instrument can do, regardless of engine underneath. */
export interface Instrument {
  readonly kind: InstrumentKind
  /** Connect this to the track's mixer strip. */
  readonly output: AudioNode
  noteOn(note: number, velocity: number): void
  noteOff(note: number): void
  /**
   * Key pressure (aftertouch) on a held note: glide to `value` (0..1) over
   * `seconds`. Optional — only engines with a pressure source (VA) act on it.
   */
  pressure?(note: number, value: number, seconds: number): void
  /** One held note's pitch: glide to `semitones` over `seconds` (VA only). */
  bend?(note: number, semitones: number, seconds: number): void
  allNotesOff(): void
  setParam(param: string, value: number | string | boolean): void
  dispose(): void
}

// ---------------------------------------------------------------------------
// Worklet-backed instruments (VA / WS / SID / FM / PM)
// ---------------------------------------------------------------------------

/**
 * Which engine the worklets run. The default is the Rust/WASM engines in
 * worklets/wasm/ (rust/ in the repo; each registers the same processor name
 * and speaks the same protocol as its JavaScript reference, and is tested
 * against it sample for sample). `?engine=js` in the URL plays the
 * JavaScript references instead, for A/B listening and debugging.
 */
export const ENGINE: 'wasm' | 'js' =
  typeof location !== 'undefined' && new URLSearchParams(location.search).get('engine') === 'js' ? 'js' : 'wasm'

const WORKLET_KINDS = new Set(['va', 'ws', 'sid', 'fm', 'pm', 'drum', 'minipops'])

const PROCESSOR_NAME: Record<string, string> = {
  va: 'va-synth-processor',
  ws: 'ws-synth-processor',
  sid: 'sid-synth-processor',
  fm: 'fm-synth-processor',
  pm: 'pm-synth-processor',
  drum: 'drum-machine-processor',
  minipops: 'minipops-processor',
}

// One addModule() per processor per context — repeated calls would throw.
// The promise is kept so parallel preloads of one kind share a single load.
const loadedModules = new WeakMap<BaseAudioContext, Map<string, Promise<void>>>()

async function ensureModule(ctx: AudioContext, kind: InstrumentKind): Promise<void> {
  if (!WORKLET_KINDS.has(kind)) return
  let loaded = loadedModules.get(ctx)
  if (!loaded) {
    loaded = new Map()
    loadedModules.set(ctx, loaded)
  }
  let p = loaded.get(kind)
  if (!p) {
    p = loadWorklet(ctx, kind)
    loaded.set(kind, p)
  }
  await p
}

/**
 * The WASM engine, or the JavaScript reference if it will not load (a
 * checkout without js/wasm/, a stale copy, a browser without WebAssembly):
 * both register the same processor name, so the track plays either way
 * instead of falling silent. Said once on the console, so it is noticed.
 */
async function loadWorklet(ctx: AudioContext, kind: InstrumentKind): Promise<void> {
  if (ENGINE === 'wasm') {
    try {
      await ctx.audioWorklet.addModule(`worklets/wasm/${kind}-processor.js`)
      return
    } catch (err) {
      console.warn(`[studio] ${kind}: the WASM engine did not load (${String(err)}); playing the JavaScript reference`)
    }
  }
  await ctx.audioWorklet.addModule(`worklets/${kind}-processor.js`)
}

/**
 * The WASM shell posts `wasmError` when an engine trapped (it restarts the
 * engine with the track's state unless that keeps happening) and
 * `wasmOverflow` when its bounded outbox had to drop messages. Neither should
 * pass silently.
 */
function watchEngine(node: AudioWorkletNode, kind: string): void {
  node.port.addEventListener('message', (e: MessageEvent) => {
    const m = e.data as { type?: string; message?: string; restarted?: boolean; dropped?: number } | null
    if (m?.type === 'wasmError') {
      console.warn(`[studio] ${kind}: engine error${m.restarted ? ' (restarted with the track\'s sound)' : ' (stopped)'}: ${m.message}`)
    } else if (m?.type === 'wasmOverflow') {
      console.warn(`[studio] ${kind}: engine dropped ${m.dropped} messages to the main thread (outbox full)`)
    }
  })
  node.port.start()
  node.onprocessorerror = () => console.warn(`[studio] ${kind}: the worklet processor failed`)
}

/**
 * Pitched worklet synth. Voice allocation lives here (the standalone pages
 * each had their own copy) — round-robin with note→voice tracking, and
 * oldest-voice stealing when the pool is exhausted.
 */
class WorkletInstrument implements Instrument {
  readonly output: AudioNode
  private readonly node: AudioWorkletNode
  private readonly noteToVoice = new Map<number, number>()
  private readonly voiceNote: (number | null)[]
  private readonly voiceAge: number[]
  private counter = 0

  constructor(
    readonly kind: InstrumentKind,
    ctx: AudioContext,
    private readonly polyphony: number,
  ) {
    this.node = new AudioWorkletNode(ctx, PROCESSOR_NAME[kind]!, {
      numberOfOutputs: 1,
      outputChannelCount: [2],
    })
    watchEngine(this.node, kind)
    this.output = this.node
    this.voiceNote = new Array<number | null>(polyphony).fill(null)
    this.voiceAge = new Array<number>(polyphony).fill(0)
  }

  private alloc(note: number): number {
    // Re-use the voice already holding this note (retrigger).
    const held = this.noteToVoice.get(note)
    if (held !== undefined) return held
    // Prefer a free voice, else steal the least recently started one.
    let best = 0
    let bestAge = Infinity
    for (let i = 0; i < this.polyphony; i++) {
      if (this.voiceNote[i] === null) { best = i; break }
      if (this.voiceAge[i]! < bestAge) { bestAge = this.voiceAge[i]!; best = i }
    }
    const stolen = this.voiceNote[best]
    if (stolen !== null && stolen !== undefined) this.noteToVoice.delete(stolen)
    return best
  }

  noteOn(note: number, velocity: number): void {
    const voice = this.alloc(note)
    this.voiceNote[voice] = note
    this.voiceAge[voice] = ++this.counter
    this.noteToVoice.set(note, voice)
    this.node.port.postMessage({ type: 'noteOn', voice, note, velocity })
  }

  noteOff(note: number): void {
    const voice = this.noteToVoice.get(note)
    if (voice === undefined) return
    this.noteToVoice.delete(note)
    this.voiceNote[voice] = null
    this.node.port.postMessage({ type: 'noteOff', voice })
  }

  pressure(note: number, value: number, seconds: number): void {
    const voice = this.noteToVoice.get(note)
    if (voice === undefined) return
    this.node.port.postMessage({ type: 'pressure', voice, value, time: seconds })
  }

  bend(note: number, semitones: number, seconds: number): void {
    const voice = this.noteToVoice.get(note)
    if (voice === undefined) return
    this.node.port.postMessage({ type: 'bend', voice, value: semitones, time: seconds })
  }

  allNotesOff(): void {
    for (let v = 0; v < this.polyphony; v++) {
      this.node.port.postMessage({ type: 'noteOff', voice: v })
      this.voiceNote[v] = null
    }
    this.noteToVoice.clear()
  }

  setParam(param: string, value: number | string | boolean): void {
    this.node.port.postMessage({ type: 'param', param, value })
  }

  /** Push a whole preset (same shape the standalone pages send). */
  loadPreset(params: Record<string, unknown>, fx: Record<string, unknown> = {},
    extras: Record<string, unknown> = {}): void {
    this.node.port.postMessage({ type: 'preset', params, fx, ...extras })
  }

  /** Raw processor message — for protocol beyond params (SID's GT2 tables). */
  post(msg: Record<string, unknown>): void {
    this.node.port.postMessage(msg)
  }

  dispose(): void {
    this.allNotesOff()
    this.node.disconnect()
  }
}

/**
 * Drum machine. Channel-triggered rather than pitched; its internal
 * sequencer stays idle because the studio transport drives the steps.
 */
class DrumInstrument implements Instrument {
  readonly kind = 'drum' as const
  readonly output: AudioNode
  private readonly node: AudioWorkletNode

  constructor(ctx: AudioContext) {
    this.node = new AudioWorkletNode(ctx, PROCESSOR_NAME['drum']!, {
      numberOfOutputs: 1,
      outputChannelCount: [2],
    })
    watchEngine(this.node, 'drum')
    this.output = this.node
  }

  trigger(channel: number, velocity = 1): void {
    this.node.port.postMessage({ type: 'trigger', channel, velocity })
  }

  /** Keyboard play: notes map upward from C2 onto the eight channels. */
  noteOn(note: number, velocity: number): void {
    const ch = ((note - 36) % DRUM_CHANNELS.length + DRUM_CHANNELS.length) % DRUM_CHANNELS.length
    this.trigger(ch, velocity)
  }

  noteOff(): void { /* one-shots — nothing to release */ }
  allNotesOff(): void { /* one-shots decay on their own */ }

  setParam(param: string, value: number | string | boolean): void {
    this.node.port.postMessage({ type: 'param', param, value })
  }

  dispose(): void {
    this.node.disconnect()
  }
}

/**
 * The Mini Pops 7: a preset rhythm box. It keeps its own clock, so the
 * studio only starts and stops it (aligned to the transport's first step)
 * and tells it the tempo; which keys are down is ordinary parameter state
 * (`key.N`, `section`), so it persists in the project like any edit.
 * Keyboard play strikes its fourteen sounds one-shot.
 */
class RhythmBoxInstrument extends WorkletInstrument {
  constructor(ctx: AudioContext) {
    super('minipops', ctx, 1)
  }

  override noteOn(note: number, velocity: number): void {
    const n = MINIPOPS_VOICES.length
    const voice = ((note - 36) % n + n) % n
    this.post({ type: 'trigger', voice, velocity: Math.min(1, velocity / 100) })
  }

  override noteOff(): void { /* one-shots */ }
  override allNotesOff(): void { /* one-shots decay on their own */ }

  /** Start the clock at an AudioContext time (the transport's first step). */
  start(bpm: number, startTime?: number): void {
    this.post({ type: 'play', bpm, ...(startTime !== undefined ? { startTime } : {}) })
  }

  stop(): void {
    this.post({ type: 'stop' })
  }
}

/**
 * Synthex, wrapped from its own engine package. Shares the studio's
 * AudioContext and renders into the track strip instead of the speakers —
 * the standalone Synthex app is unaffected (it just omits `destination`).
 */
class SynthexInstrument implements Instrument {
  readonly kind = 'synthex' as const
  readonly output: AudioNode
  private readonly synth: Synth

  private constructor(synth: Synth, output: AudioNode) {
    this.synth = synth
    this.output = output
  }

  static async create(ctx: AudioContext): Promise<SynthexInstrument> {
    // The engine feeds this node; the studio connects it onward to the strip.
    const bus = new GainNode(ctx, { gain: 1 })
    // The Rust/WASM voice (registers 'synthex-voice' like the TypeScript
    // worklet the standalone app uses, which ?engine=js loads instead, and
    // which also stands in if the WASM module will not load).
    const make = (file: string): Synth => new Synth({
      context: ctx,
      destination: bus,
      polyphony: 8,
      workletUrl: `${import.meta.env.BASE_URL}worklets/${file}`,
    })
    let synth = make(ENGINE === 'wasm' ? 'wasm/synthex-processor.js' : 'synthex-voice-processor.js')
    try {
      await synth.init()
    } catch (err) {
      if (ENGINE !== 'wasm') throw err
      console.warn(`[studio] synthex: the WASM engine did not load (${String(err)}); playing the TypeScript reference`)
      synth = make('synthex-voice-processor.js')
      await synth.init()
    }
    // Boot on the iconic Laser Harp, like the standalone app does.
    const laser = PRESETS.find(s => s.address === 46)?.patch ?? factoryDefault()
    synth.setPatch(laser as Patch)
    return new SynthexInstrument(synth, bus)
  }

  noteOn(note: number, velocity: number): void { this.synth.noteOn(note, velocity) }
  noteOff(note: number): void { this.synth.noteOff(note) }
  allNotesOff(): void { this.synth.allNotesOff() }

  setParam(param: string, value: number | string | boolean): void {
    this.synth.setParam(param, value)
  }

  loadPatch(p: Patch): void { this.synth.setPatch(p) }

  dispose(): void {
    this.synth.allNotesOff()
    this.output.disconnect()
  }
}

// ---------------------------------------------------------------------------

/**
 * Warm the worklet modules for several instruments at once. Creating tracks
 * one after another means each addModule() fetch waits for the previous —
 * the demo song took seconds to appear. Fetching them in parallel first cuts
 * that to roughly the slowest single module.
 */
export async function preloadInstruments(
  ctx: AudioContext,
  kinds: InstrumentKind[],
): Promise<void> {
  const worklet = [...new Set(kinds)].filter(k => k !== 'synthex')
  await Promise.all(worklet.map(k => ensureModule(ctx, k)))
}

export async function createInstrument(
  ctx: AudioContext,
  kind: InstrumentKind,
): Promise<Instrument> {
  if (kind === 'synthex') return SynthexInstrument.create(ctx)
  await ensureModule(ctx, kind)
  if (kind === 'drum') return new DrumInstrument(ctx)
  if (kind === 'minipops') return new RhythmBoxInstrument(ctx)
  return new WorkletInstrument(kind, ctx, instrumentDef(kind).polyphony)
}

export { DrumInstrument, RhythmBoxInstrument, WorkletInstrument, SynthexInstrument }
