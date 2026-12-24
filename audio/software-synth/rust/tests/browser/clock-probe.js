// Records currentTime as seen by a port message handler and by the next process().
class ClockProbe extends AudioWorkletProcessor {
  constructor() { super(); this.pending = null; this.lastProcess = null
    this.port.onmessage = () => { this.pending = { atMessage: currentTime, lastProcessStart: this.lastProcess } } }
  process() {
    if (this.pending) { this.port.postMessage({ ...this.pending, nextProcess: currentTime, quantum: 128 / sampleRate }); this.pending = null }
    this.lastProcess = currentTime
    return true
  }
}
registerProcessor('clock-probe', ClockProbe)
