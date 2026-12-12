import {spawnSync} from 'node:child_process'
import {existsSync, readdirSync, readFileSync, rmSync} from 'node:fs'
import {join} from 'node:path'
import {ensureDir, writeAtomic} from './util.ts'

export type GitResult = {status: number; stdout: string; stderr: string}

function cleanEnv(): NodeJS.ProcessEnv {
  const env: NodeJS.ProcessEnv = {}
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith('GIT_')) env[key] = value
  }
  env['GIT_CONFIG_GLOBAL'] = '/dev/null'
  env['GIT_CONFIG_NOSYSTEM'] = '1'
  env['GIT_AUTHOR_NAME'] = 'sync-cas rig'
  env['GIT_AUTHOR_EMAIL'] = 'rig@example.invalid'
  env['GIT_COMMITTER_NAME'] = 'sync-cas rig'
  env['GIT_COMMITTER_EMAIL'] = 'rig@example.invalid'
  env['GIT_TERMINAL_PROMPT'] = '0'
  return env
}

export function git(dir: string, args: string[]): GitResult {
  const result = spawnSync(
    'git',
    ['-C', dir, '-c', 'core.hooksPath=/dev/null', '-c', 'commit.gpgsign=false', ...args],
    {
      encoding: 'utf8',
      env: cleanEnv(),
      maxBuffer: 256 * 1024 * 1024,
    },
  )
  return {status: result.status ?? -1, stdout: result.stdout ?? '', stderr: result.stderr ?? ''}
}

export function gitOk(dir: string, args: string[]): string {
  const result = git(dir, args)
  if (result.status !== 0) throw new Error(`git ${args.join(' ')} failed in ${dir}: ${result.stderr.trim()}`)
  return result.stdout
}

export function gitAvailable(): boolean {
  const result = spawnSync('git', ['--version'], {encoding: 'utf8'})
  return result.status === 0
}

export const BRANCHES = ['main', 'dev']

export function initCheckout(dir: string): void {
  if (existsSync(join(dir, '.git'))) rmSync(dir, {recursive: true, force: true})
  ensureDir(dir)
  gitOk(dir, ['init', '-q', '-b', 'main'])
  gitOk(dir, ['config', 'gc.auto', '0'])
  writeAtomic(join(dir, '.git', 'info', 'exclude'), '.napl/objects/\n')
  gitOk(dir, ['commit', '-q', '--allow-empty', '-m', 'init'])
  for (const branch of BRANCHES) {
    if (branch !== 'main') gitOk(dir, ['branch', branch])
  }
}

function staleLocks(dir: string): string[] {
  const gitDir = join(dir, '.git')
  const headsDir = join(gitDir, 'refs', 'heads')
  const branchLocks = existsSync(headsDir)
    ? readdirSync(headsDir)
        .filter((entry) => entry.endsWith('.lock'))
        .map((entry) => join(headsDir, entry))
    : []
  return [join(gitDir, 'index.lock'), join(gitDir, 'HEAD.lock'), join(gitDir, 'config.lock'), ...branchLocks]
}

export function recoverCheckout(dir: string): void {
  for (const file of staleLocks(dir)) rmSync(file, {force: true})
  gitOk(dir, ['reset', '-q', '--hard'])
}

export function currentBranch(dir: string): string {
  return gitOk(dir, ['symbolic-ref', '--short', 'HEAD']).trim()
}

export function switchBranch(dir: string, branch: string): void {
  if (currentBranch(dir) !== branch) gitOk(dir, ['switch', '-q', branch])
}

export function readHeadFile(dir: string): string | null {
  const file = join(dir, '.napl', 'HEAD')
  if (!existsSync(file)) return null
  const value = readFileSync(file, 'utf8').trim()
  return value === '' ? null : value
}

export function commitHead(dir: string, value: string, message: string): void {
  writeAtomic(join(dir, '.napl', 'HEAD'), `${value}\n`)
  gitOk(dir, ['add', '-A', '.napl/HEAD'])
  gitOk(dir, ['commit', '-q', '-m', message])
}

function isHeadAddition(line: string): boolean {
  return line.length === 65 && line.startsWith('+')
}

export function historyValues(dir: string, branch: string): Set<string> {
  const result = git(dir, ['log', branch, '--format=', '-p', '-U0', '--no-color', '--', '.napl/HEAD'])
  const lines = result.status === 0 ? result.stdout.split('\n') : []
  return new Set(lines.filter(isHeadAddition).map((line) => line.slice(1)))
}
