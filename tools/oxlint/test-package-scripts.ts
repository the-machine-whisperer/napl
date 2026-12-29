import {spawnSync} from 'node:child_process'
import {readFileSync} from 'node:fs'
import {join} from 'node:path'
import process from 'node:process'

const repoRoot = process.cwd()

const ALLOWED_SCRIPTS = new Set(['build', 'typecheck', 'test', 'test:a11y', 'lint', 'dev', 'deploy', 'prepare'])

const isGeneratedTree = (path: string): boolean => path.startsWith('.napl/') || path.includes('/.napl/')

const trackedManifests = (): string[] => {
  const proc = spawnSync('git', ['ls-files', '*package.json'], {cwd: repoRoot, encoding: 'utf8'})
  if (proc.status !== 0) {
    throw new Error(`git ls-files failed: ${proc.stderr ?? ''}`)
  }
  return (proc.stdout ?? '')
    .split('\n')
    .map((line) => line.trim())
    .filter((line) => line.length > 0)
    .filter((line) => !isGeneratedTree(line))
}

const scriptNames = (path: string): string[] => {
  const raw = readFileSync(join(repoRoot, path), 'utf8')
  const parsed = JSON.parse(raw) as {scripts?: Record<string, unknown>}
  return parsed.scripts ? Object.keys(parsed.scripts) : []
}

const failures: string[] = []

for (const manifest of trackedManifests()) {
  const offenders = scriptNames(manifest).filter((name) => !ALLOWED_SCRIPTS.has(name))
  if (offenders.length > 0) {
    failures.push(`${manifest}: disallowed script(s) ${offenders.join(', ')}`)
  }
}

if (failures.length > 0) {
  console.error(`package-scripts gate failed: only ${[...ALLOWED_SCRIPTS].join(', ')} are allowed`)
  for (const failure of failures) console.error(`  - ${failure}`)
  process.exitCode = 1
} else {
  console.log('all tracked package.json scripts are within the allowlist')
}
