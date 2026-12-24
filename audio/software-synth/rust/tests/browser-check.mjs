// Smoke test in a real browser: each WASM engine loads as an AudioWorklet
// module in Chrome, compiles, and renders sound in an OfflineAudioContext.
// (The Node parity test proves the samples; this proves the worklet scope:
// no fetch/atob there, module imports, memory views.)
//
//   node rust/tests/browser-check.mjs [kind ...]
//
// Serves audio/software-synth/ on a free port, runs headless Chrome with remote
// debugging, and reads the result from the page title (headless Chrome will not
// advance an OfflineAudioContext under --virtual-time-budget, so it runs in real time).

import { createServer } from 'node:http'
import { readFile } from 'node:fs/promises'
import { spawn } from 'node:child_process'
import { mkdtempSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, extname, join, resolve, sep } from 'node:path'
import { fileURLToPath } from 'node:url'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '../..')
const CHROME = process.env.CHROME ?? '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome'
const kinds = process.argv.slice(2).filter((a, i, all) => !a.startsWith('--') && all[i - 1] !== '--page')
const list = kinds.length ? kinds : ['fm', 'va', 'ws', 'pm', 'sid', 'drum', 'minipops', 'synthex']

const server = createServer(async (req, res) => {
  const path = join(ROOT, decodeURIComponent(new URL(req.url, 'http://x').pathname))
  // ROOT + sep: a bare prefix test would also serve a sibling like ROOT-other/.
  if (path !== ROOT && !path.startsWith(ROOT + sep)) { res.writeHead(403).end(); return }
  try {
    const body = await readFile(path)
    const type = { '.html': 'text/html', '.js': 'text/javascript', '.mjs': 'text/javascript' }[extname(path)] ?? 'application/octet-stream'
    res.writeHead(200, { 'content-type': type }).end(body)
  } catch { res.writeHead(404).end() }
})
await new Promise(r => server.listen(0, '127.0.0.1', r))
const port = server.address().port
const debugPort = 9300 + Math.floor(Math.random() * 600)
const pageArg = process.argv.indexOf('--page')
const page = pageArg > 0 ? process.argv[pageArg + 1] : 'check.html'
const url = `http://127.0.0.1:${port}/rust/tests/browser/${page}?kinds=${list.join(',')}`
const chrome = spawn(CHROME, ['--headless=new', '--disable-gpu', '--autoplay-policy=no-user-gesture-required', `--remote-debugging-port=${debugPort}`,
  `--user-data-dir=${mkdtempSync(join(tmpdir(), 'wasmcheck-'))}`, url], { stdio: 'ignore' })

let title = ''
for (let i = 0; i < 60 && !/^(DONE|FAIL)/.test(title); i++) {
  await new Promise(r => setTimeout(r, 500))
  try {
    const tabs = await (await fetch(`http://127.0.0.1:${debugPort}/json`)).json()
    title = tabs.find(t => t.url?.includes('/rust/tests/browser/'))?.title ?? ''
  } catch { /* chrome still starting */ }
}
chrome.kill()
server.close()
const lines = title.replace(/^DONE /, '').split(' | ')
for (const l of lines) console.log(l)
const silent = lines.filter(l => / rms 0\.0000/.test(l) || /ERR/.test(l))
if (!title.startsWith('DONE') || silent.length) {
  console.error(title.startsWith('DONE') ? `silent or failing: ${silent.join('; ')}` : `browser check did not finish: "${title}"`)
  process.exit(1)
}
