# Rust/WASM engines

The web studio's synths run as Rust compiled to WebAssembly. Each one sits
behind the same AudioWorklet processor name and message protocol as its
JavaScript original, so the studio needed no changes beyond which file it
loads. The JavaScript processors in `../js/` stay where they are, unchanged:
the standalone pages still play them, and they are the **reference** every
Rust engine is tested against, sample for sample.

| kind | Rust crate | reference |
|---|---|---|
| fm | `synths/fm` | `js/fm-processor.js` |
| va | `synths/va` | `js/va-processor.js` |
| ws | `synths/ws` | `js/ws-processor.js` |
| pm | `synths/pm` | `js/pm-processor.js` |
| sid | `synths/sid` | `js/sid-processor.js` |
| drum | `synths/drum` | `js/drum-processor.js` |
| minipops | `synths/minipops` | `js/minipops-processor.js` |
| synthex | `synths/synthex` | `synthex/packages/engine/src/dsp/voice-core.ts` (its bundled worklet) |

Shared crates: `crates/host` (the worklet boundary: exports, JSON messages,
the outbox, the reproducible `random()`) and `crates/dsp` (a port of
`js/dsp-lib.js`: envelope, ladder and SVF filters, halfband, chorus, delay,
Freeverb).

## How it runs

```
main thread ──postMessage──▶ js/wasm/<kind>-processor.js   (registers the reference's name)
                              └─ js/wasm/wasm-shell.js       JSON → instance memory → sx_msg()
                                 └─ <kind>.wasm.js           the module, base64, compiled once per scope
process() ── sx_process(n, currentTime) ── copy sx_out_l/sx_out_r ── outbox lines → postMessage
```

When an engine traps (a Rust panic is a WebAssembly `unreachable`), the
shell starts it fresh and replays the state messages since the last
preset (not the one that trapped), so the track keeps its sound and loses
only the notes that were sounding; it posts `{type:'wasmError', restarted}`
and gives up after 3 traps within 2 s. A message JSON cannot carry is
dropped with a report. NaN and ±Infinity cross as `NaN`/`Infinity` tokens
(plain JSON would turn them into `null`). The studio warns on the console
about either report, and falls back to an engine's JavaScript reference if
its WASM module does not load (`instruments.ts`). `tests/shell.mjs` covers
all of it.

The module is embedded as an ES-module import because an
AudioWorkletGlobalScope has neither `fetch()` nor `atob()`; that keeps each
engine a single `addModule()` like the JavaScript ones. Messages arrive as
JSON and are parsed in Rust outside `process()`; the JSON accessors follow
JavaScript's coercions (`true` is 1, missing fields are `undefined`/NaN,
truthiness) so a port reads a field the way its reference did.

## What the FM-1 projects taught, and where it went

The rules come from the FM-1 firmware work: ORRERY and ARGO (the Synthex,
ARP 2600 and Mini Pops engines on the JieLi chip), FM1-dock and KLING-KLANG
(the module host, VARIA/ensemble voices, robodrums, the Polymoog echo).

| FM-1 insight | here |
|---|---|
| **The old engine is the oracle**: a rewrite is rendered sample for sample against the engine it replaces, on every preset (ORRERY `enscmp`, KLING-KLANG `minipops_check.py` + `take.mjs`, FM6 vs Melodee) | `tests/parity.mjs`: every factory preset plus each port's own scenarios, 243 in all, against the JS processors in a Node harness that stubs the worklet globals (the `take.mjs` approach) |
| **Fixed point** (Q20 audio, u32 phase, Q30 coefficients) | **not used, on purpose.** The chip has no FPU, so the firmware is integer. Both FM-1 reviews conclude the same for WASM: float is native there, and fixed point only pays for bit-exact parity with an integer engine. These references are float JavaScript, so the ports compute in f64 in the JS's order and store f32 where the JS used `Float32Array`; that is what makes them bit-exact |
| **No allocation, locks or waits in audio**; bounded queues that expose high-water and overflow counters (ORRERY `AGENTS.md`, FM1-dock `RULES.md`) | buffers sized in `new()`; the outbox is bounded, counts drops (`sx_outbox_dropped`, `sx_outbox_high_water`, unit-tested) and the shell posts `{type:'wasmOverflow'}` instead of losing messages silently |
| **Render partition independence** (ORRERY PLAN acceptance criterion) | parity re-renders every scenario cut into 37-frame blocks with each message split onto its exact frame, against the reference under the same cut. Not every reference is partition-independent itself (PM moves 7.6e-6, FM/VA update per block); the port must add nothing of its own |
| **Integer decays reach zero; release snaps to 0 below a threshold so it never runs forever** (FM1-dock `kk_dsp.h`, ORRERY EXECUTION.md) — and "in f32 WASM you need explicit flush, there is no FTZ" | `dsp::flush` (1e-30) on the ladder and SVF states and the reverb/delay feedback: after 10 min of tail the JS reference still outputs subnormals (4.5e-44), the WASM engine exact 0 |
| **Signed-shift UB / overflow** (ARGO `cfbf988`) | integer state uses `wrapping_*` and explicit casts that copy JS's int32/uint32 rules; release builds have overflow checks off, ports never rely on that |
| **Avoid indirect calls in the inner loop** (ORRERY `ARP_HOT`/`ARP_IN`) | engines are concrete types behind one `export_engine!`; no trait objects or closures per sample |
| **Measure the budget on the real thing, per part** (ORRERY `tools/prof`, VARIA load guard) | `tests/bench.mjs` per engine, `render-song.ts --engine` per song track, `tests/browser-check.mjs` in Chrome. Idle engines cost 0.02-0.6 % of a core, so no idle gate was added (it would change the sound for nothing) |
| **Fix upstream, never fork silently** (engines are copies from fm1-harbor; `take.py`) | the JS stays the source; a change goes there first, then into the Rust, and parity proves they agree. Bugs found in the references while porting are reproduced and listed below, not fixed on one side |
| Steal fades over a block instead of cutting (VARIA `steal()`); DC blocking; PolyBLEP; tanh `x(27+x²)/(27+9x²)` | already in the references (`fast_tanh` is that tanh; FM, Synthex and the drums DC-block) and ported as they are. The steal fade would change the sound, so it belongs in the JS first |

## Build and test

```sh
node rust/build.mjs            # cargo build → js/wasm/<kind>.wasm.js + <kind>-processor.js
node rust/build.mjs --check    # fails if a committed module's source hash is stale (no cargo needed)
node rust/tests/shell.mjs      # the shell: trap restart, non-finite numbers, bad messages
node rust/tests/parity.mjs     # every engine vs its reference, every preset (--verbose, --quick)
node rust/tests/bench.mjs      # % of real time, JS vs WASM
cd rust && cargo test          # unit tests of the shared crates
```

The generated `js/wasm/*` are committed, so the studio and the demo site
build without a Rust toolchain. Each payload is stamped with a hash of the
Rust sources it was built from, which is what `--check` compares: the same
answer on any machine and compiler, where rebuilt bytes would differ. Building needs rustup's stable toolchain with
the `wasm32-unknown-unknown` target. On this machine its `rust-lld` cannot
find `libLLVM.dylib` (it looks beside itself, the library is in the
toolchain's `lib/`); `build.mjs` points `DYLD_FALLBACK_LIBRARY_PATH` there
instead of touching the install. Homebrew's `cargo` comes first on `PATH`
and has no wasm target, so the script also puts rustup's toolchain first.

The studio loads the WASM engines by default; `?engine=js` in its URL loads
the JavaScript references instead (for A/B listening).

## Where it stands (2026-12-24)

Parity, `node rust/tests/parity.mjs`: every factory preset plus each port's
own scenarios (`tests/scenarios/`), 243 in all.

| kind | scenarios | worst sample difference | JS % RT | WASM % RT | speed-up |
|---|---|---|---|---|---|
| fm | 13 | 9.3e-10 | 10.1 | 6.4 | 1.6x |
| va | 20 | 1.5e-8 | 21.6 | 13.3 | 1.6x |
| ws | 14 | 1.9e-21 | 13.1 | 6.6 | 2.0x |
| pm | 20 | 0 | 1.1 | 0.6 | 1.8x |
| sid | 40 | 0 | 11.7 | 4.6 | 2.6x |
| drum | 21 | 0 | 2.9 | 0.9 | 3.4x |
| minipops | 35 | 0 | 0.9 | 0.2 | 5.5x |
| synthex (one voice) | 80 | 4.7e-10 | 1.5 | 0.3 | 5.4x |

(% RT: share of one core in real time for the scenarios, Node on an M-series
Mac.) The studio's Night Drive demo needs 14.5 % of a core on the WASM
engines against 25.5 % on the JavaScript ones (`render-song.ts --engine`).
`node rust/tests/browser-check.mjs` renders every engine in headless Chrome.

The few non-zero differences are libm: V8's `Math.pow`/`sin` and Rust's
round differently in the last bit for a few percent of inputs. VA ports
V8's fdlibm `pow` (`synths/va/src/jsmath.rs`) because hard sync turns one
flipped bit into an audible step; its opt-in canary (`VA_MATH_CANARY=1`)
still differs on Node/arm64, where V8's build fuses multiply-adds. The sound
is the same; the test can't be bit-exact there.

Found in the references while porting, reproduced deliberately (parity
first; fix the JS, then the Rust):

- **SID combined waveforms are a constant.** `JXG.decompress` in
  `js/sid-processor.js` expands all eight combined-waveform tables
  (`wave6581__ST` … `wave8580_PST`) to the single value 8075, so a
  combined waveform (e.g. pulse+triangle) outputs a fixed level instead of
  the 6581/8580's combined wave.

A port message is handled with `currentTime` already at the next
quantum's start (measured in Chrome: `rust/tests/browser/clock.html`
through `browser-check.mjs --page clock.html`), so Mini Pops computing a
`play` message's start delay at the top of the next `process()` lands on the
same frame as the JavaScript reading it in the handler.

## Adding or changing an engine

1. Change the JavaScript reference (or TypeScript, for Synthex) and its
   standalone page as before.
2. Mirror the change in the crate, `node rust/build.mjs <kind>`.
3. `node rust/tests/parity.mjs <kind>` must pass; extend
   `tests/scenarios/<kind>.mjs` if the change adds a message or feature the
   scenarios don't reach.
