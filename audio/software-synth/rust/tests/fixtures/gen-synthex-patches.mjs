// Writes synthex-patches.json beside this file: the 80 factory patches of
// synthex/packages/engine/src/presets/factory.ts (40 ROM PRESETS, 40 cassette
// MEMORIES) as the LayerPatch objects a voice receives, so the parity
// scenarios (../scenarios/synthex.mjs) run under plain `node`.
//
//   node rust/tests/fixtures/gen-synthex-patches.mjs
//
// factory.ts is bundled with esbuild (a devDependency of packages/engine), so
// the fixture is exactly what the TypeScript builds. Rerun after editing the
// factory bank; the scenarios do not read factory.ts themselves.

import { writeFileSync, mkdtempSync, rmSync } from 'node:fs'
import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

const HERE = dirname(fileURLToPath(import.meta.url))
const ENGINE = resolve(HERE, '../../../synthex/packages/engine')
const require = createRequire(join(ENGINE, 'package.json'))
const { build } = require('esbuild')

const dir = mkdtempSync(join(tmpdir(), 'synthex-factory-'))
const out = join(dir, 'factory.mjs')
try {
  await build({ entryPoints: [join(ENGINE, 'src/presets/factory.ts')], outfile: out, bundle: true, format: 'esm', platform: 'neutral', logLevel: 'error' })
  const { PRESETS, MEMORIES } = await import(pathToFileURL(out).href)
  const entries = []
  const add = (bank, address, name, patch) => {
    const upper = patch.upper
    const lower = JSON.stringify(patch.lower) === JSON.stringify(upper) ? undefined : patch.lower
    entries.push({ bank, address, name, upper, ...(lower ? { lower } : {}) })
  }
  for (const s of PRESETS) add('preset', s.address, s.patch.name, s.patch)
  for (const s of MEMORIES) if (s.patch) add('memory', s.address, s.name, s.patch)
  writeFileSync(join(HERE, 'synthex-patches.json'), '[\n' + entries.map(e => JSON.stringify(e)).join(',\n') + '\n]\n')
  console.log(`[gen-synthex-patches] ${entries.length} patches -> synthex-patches.json`)
} finally {
  rmSync(dir, { recursive: true, force: true })
}
