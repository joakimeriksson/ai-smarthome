// WaveSynth parity scenarios: the generic per-preset ones, plus what they
// never reach — the mod matrix (every source and destination, the S&H and
// smooth-random LFOs, LFO delay/fade-in/free-run), the TPT SVF's HP/BP/notch
// modes near Nyquist, waveSeqA/waveSeqB messages (ping-pong, one-shot,
// zero-length, wave indices past 19), portamento, pitch bend, legato on a
// fresh voice, and envelope times changed under held notes.

import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = dirname(fileURLToPath(import.meta.url))
const DATA = resolve(HERE, '../../../synthex/packages/studio/public/synths/ws.json')

export function scenarios(sr, { pitchedScenario, quick }) {
  const data = JSON.parse(readFileSync(DATA, 'utf8'))
  const list = data.presets.map((preset, i) => {
    const seed = 1000 + i * 7919
    return { name: preset.name ?? `#${i}`, seed, ...pitchedScenario('ws', preset, data.params, 8, seed, sr) }
  })
  const byName = Object.fromEntries(data.presets.map(p => [p.name, p]))

  function scenario(name, seed, seconds, build) {
    const ev = []
    const at = (sec, msg) => ev.push([Math.floor(sec * sr), msg])
    build(at)
    ev.sort((a, b) => a[0] - b[0])
    list.push({ name, seed, frames: Math.floor((quick ? Math.min(seconds, 1.2) : seconds) * sr), events: ev })
  }
  const on = (voice, note, velocity = 100, legato) => ({ type: 'noteOn', voice, note, velocity, ...(legato ? { legato: true } : {}) })
  const off = voice => ({ type: 'noteOff', voice })
  const param = (p, value) => ({ type: 'param', param: p, value })

  // --- Mod matrix: every source into every destination -----------------------
  scenario('mod matrix: S&H / smooth random / envelopes', 424242, 2.0, at => {
    const base = byName['Scan Lead']
    at(0, {
      type: 'preset',
      params: {
        ...base.params,
        oscB: { wave: 11, mode: 1, scanPos: 0.6, level: 0.7 },
        abMix: 0.5,
        lfo1Rate: 7, lfo1Waveform: 4, lfo1Delay: 0.1, lfo1FadeIn: 0.2,
        lfo2Rate: 3, lfo2Waveform: 5, lfo2Sync: false,
        modA: 0.2, modD: 0.8, modS: 0.3, modR: 0.5,
        mod: [
          { src: 'lfo1', dst: 'pitch', amount: 0.3 },
          { src: 'lfo2', dst: 'cutoff', amount: 0.5 },
          { src: 'modEnv', dst: 'wavePosA', amount: 0.6 },
          { src: 'keyFollow', dst: 'pan', amount: 0.8 },
        ],
      },
      fx: base.fx,
    })
    ;[48, 60, 67, 76].forEach((n, v) => at(0.01 + v * 0.02, on(v, n, 50 + v * 20)))
    at(0.3, param('mod.1.src', 'velocity'))
    at(0.3, param('mod.1.dst', 'amp'))
    at(0.45, param('mod.2.dst', 'wavePosB'))
    at(0.55, param('mod.3.src', 'waveEnv'))
    at(0.55, param('mod.3.dst', 'lfo1Rate'))
    at(0.7, param('mod.0.amount', 0))           // `amount === 0` skips the slot
    at(0.8, param('mod.0.dst', 'lfo2Rate'))
    at(0.9, param('mod.0.amount', -0.7))
    at(1.0, param('mod.2.src', 'off'))
    at(1.05, param('lfo1Waveform', 5))          // reaches the next note only
    at(1.1, on(1, 55, 90))                      // steal while sounding: declick
    at(1.2, param('mod.3.dst', 'off'))
    at(1.3, param('modR', 0.05))                // env time under held notes
    ;[0, 1, 2, 3].forEach(v => at(1.4 + v * 0.05, off(v)))
  })

  scenario('mod matrix: tri/saw/square LFOs, SVF modes', 777, 1.8, at => {
    const base = byName['Ice Crystal']
    at(0, {
      type: 'preset',
      params: {
        ...base.params,
        filterType: 1, filterMode: 1, filterCutoff: 20000, filterKeyTrack: 1, filterResonance: 0.6,
        lfo1Rate: 5, lfo1Waveform: 1, lfo2Rate: 9, lfo2Waveform: 2,
        mod: [
          { src: 'lfo1', dst: 'pan', amount: 1 },
          { src: 'lfo2', dst: 'lfo1Rate', amount: 0.5 },
          { src: 'velocity', dst: 'cutoff', amount: 0.4 },
          { src: 'lfo1', dst: 'wavePosA', amount: 0.3 },
        ],
      },
      fx: base.fx,
    })
    ;[84, 91, 96, 103].forEach((n, v) => at(0.01 + v * 0.01, on(v, n, 70 + v * 15)))
    at(0.25, param('filterMode', 2))
    at(0.5, param('filterMode', 3))
    at(0.6, param('lfo1Waveform', 3))
    at(0.6, on(4, 72, 110))
    at(0.75, param('filterMode', 0))
    at(0.8, param('ampR', 0.2))
    at(0.85, param('filterType', 0))            // Moog with the same voices
    at(0.9, param('filterResonance', 1))
    ;[0, 1, 2, 3, 4].forEach(v => at(1.0 + v * 0.03, off(v)))
  })

  // --- Wave sequences --------------------------------------------------------
  scenario('wave sequences: ping-pong, one-shot, messages', 31337, 2.4, at => {
    const base = byName['Wave Pad']
    at(0, {
      type: 'preset',
      params: { ...base.params, oscB: { wave: 5, mode: 2, scanPos: 0, level: 0.8 }, abMix: 0.5, ampA: 0.01 },
      fx: base.fx,
      seqA: { steps: [{ wave: 2, duration: 120, crossfade: 0.5 }, { wave: 8, duration: 80, crossfade: 0 },
        { wave: 14, duration: 150, crossfade: 0.9 }], loopMode: 2, speed: 2 },
      seqB: { steps: [{ wave: 3, duration: 60, crossfade: 0.3 }, { wave: 23, duration: 90, crossfade: 0.6 },
        { wave: 18, duration: 100, crossfade: 1 }], loopMode: 0, speed: 1.5 },
    })
    at(0.01, on(0, 45, 100))
    at(0.02, on(1, 57, 80))
    // New sequences reach only notes started after them.
    at(0.4, { type: 'waveSeqA', steps: [{ wave: 19, duration: 50, crossfade: 0 }, { wave: 6, duration: 70, crossfade: 0 },
      { wave: 12, duration: 40, crossfade: 0.5 }], loopMode: 1, speed: 3 })
    at(0.4, { type: 'waveSeqB', steps: [{ wave: 9, duration: 0, crossfade: 0 }] })   // total 0: holds step 1
    at(0.5, on(2, 64, 90))
    at(0.7, on(0, 52, 120))                     // retrigger while sounding: cut at cycle end
    at(0.9, { type: 'waveSeqB', steps: [] })    // empty: sequence mode plays the osc's own wave
    at(1.0, on(3, 69, 100))
    at(1.2, { type: 'waveSeqA', steps: [{ wave: 1, duration: 30, crossfade: 0.8 }, { wave: 7, duration: 30, crossfade: 0.8 }],
      loopMode: 2 })
    at(1.25, on(1, 40, 127))
    at(1.6, param('oscA.mode', 1))
    at(1.7, param('oscA.mode', 0))
    at(1.75, param('oscA.wave', 13))
    ;[0, 1, 2, 3].forEach(v => at(1.8 + v * 0.04, off(v)))
  })

  // --- Portamento, pitch bend, legato ----------------------------------------
  scenario('portamento, pitch bend, legato', 9001, 2.0, at => {
    const base = byName['Bass Growl']
    at(0, {
      type: 'preset',
      params: { ...base.params, portamento: true, portamentoTime: 0.15, pitchBendRange: 7, oscBOctave: -12, oscBDetune: -13.5 },
      fx: base.fx, seqA: byName['Bass Growl'].seqA,
    })
    at(0.01, on(5, 50, 100, true))              // legato on a voice that never sounded
    ;[53, 57, 60, 62, 57].forEach((n, i) => at(0.2 + i * 0.12, on(5, n, 90, true)))
    at(0.3, param('pitchBend', -1))
    at(0.5, param('pitchBend', 0.5))
    at(0.7, param('pitchBendRange', 12))
    at(0.8, param('pitchBend', 0))
    at(0.85, off(5))
    at(0.9, on(5, 38, 100))                     // glides from the last pitch (voice stays "active")
    at(1.0, param('portamento', false))
    at(1.1, on(6, 74, 80))
    at(1.2, on(6, 79, 80, true))
    at(1.3, param('portamentoTime', 0.0005))
    at(1.3, param('portamento', true))
    at(1.4, on(6, 67, 80, true))
    at(1.5, off(5)); at(1.55, off(6))
  })

  return list
}
