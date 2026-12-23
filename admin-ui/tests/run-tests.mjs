import { spawnSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const adminUiDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const outDir = fs.mkdtempSync(path.join(os.tmpdir(), 'linlang-admin-tests-'))

function cleanup() {
  fs.rmSync(outDir, { recursive: true, force: true })
}

try {
  // Emit compiled ES modules into an isolated temp directory while running full strict type checks.
  const tscBin = path.join(adminUiDir, 'node_modules', '.bin', 'tsc')
  const compile = spawnSync(tscBin, ['-p', 'tsconfig.test.json', '--outDir', outDir], {
    cwd: adminUiDir,
    stdio: 'inherit',
  })
  if (compile.status !== 0) {
    process.exit(compile.status ?? 1)
  }

  // Mark the temp output directory as ESM and register a lightweight resolver hook
  // so Vite-style extensionless relative imports (e.g. `../api`) resolve to `.js`.
  fs.writeFileSync(path.join(outDir, 'package.json'), JSON.stringify({ type: 'module' }))
  const hookPath = path.join(outDir, 'resolve-hook.mjs')
  fs.writeFileSync(
    hookPath,
    `import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

export async function resolve(specifier, context, nextResolve) {
  if ((specifier.startsWith('./') || specifier.startsWith('../')) && !path.extname(specifier) && context.parentURL) {
    const parentDir = path.dirname(fileURLToPath(context.parentURL))
    const asFile = path.resolve(parentDir, specifier + '.js')
    if (fs.existsSync(asFile)) {
      return { url: pathToFileURL(asFile).href, shortCircuit: true }
    }
    const asIndex = path.resolve(parentDir, specifier, 'index.js')
    if (fs.existsSync(asIndex)) {
      return { url: pathToFileURL(asIndex).href, shortCircuit: true }
    }
  }
  return nextResolve(specifier, context)
}
`,
  )
  const registerPath = path.join(outDir, 'register-hook.mjs')
  fs.writeFileSync(
    registerPath,
    `import { register } from 'node:module'
import { pathToFileURL } from 'node:url'
register(pathToFileURL(${JSON.stringify(hookPath)}).href)
`,
  )

  const compiledTestsDir = path.join(outDir, 'tests')
  const testFiles = fs
    .readdirSync(compiledTestsDir)
    .filter(name => name.endsWith('.test.js'))
    .sort()
    .map(name => path.join(compiledTestsDir, name))

  if (testFiles.length === 0) {
    console.error('No compiled test files found')
    process.exit(1)
  }

  const run = spawnSync(
    process.execPath,
    ['--import', registerPath, '--test', ...testFiles],
    { cwd: adminUiDir, stdio: 'inherit' },
  )
  process.exit(run.status ?? 1)
} finally {
  cleanup()
}
