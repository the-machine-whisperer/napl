import {spawn} from 'node:child_process'
import {createHash} from 'node:crypto'
import {cpSync, existsSync, mkdirSync, readdirSync, readFileSync, statSync, writeFileSync} from 'node:fs'
import {dirname, join, relative} from 'node:path'

export type Json = Record<string, unknown>
export type Result = {code: number; stdout: string; stderr: string; body: Json}
export type Run = (
  bin: string,
  args: string[],
  cwd: string,
  input?: string,
  env?: Record<string, string>,
) => Promise<Result>

export const PIN = '.napl/requires.json'

export function isRecord(value: unknown): value is Json {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

export function record(value: unknown): Json {
  return isRecord(value) ? value : {}
}

export function list(value: unknown): unknown[] {
  return Array.isArray(value) ? value : []
}

export function text(value: unknown): string {
  return typeof value === 'string' ? value : ''
}

export function parse(source: string): Json {
  try {
    return record(JSON.parse(source))
  } catch {
    return {}
  }
}

function limiter(width: number) {
  const waiting: (() => void)[] = []
  let running = 0
  return async function limit<T>(task: () => Promise<T>): Promise<T> {
    if (running >= width) await new Promise<void>((resolve) => waiting.push(resolve))
    else running += 1
    try {
      return await task()
    } finally {
      const next = waiting.shift()
      if (next) next()
      else running -= 1
    }
  }
}

export function runner(scratch: string): Run {
  const limit = limiter(12)
  const base = {
    PATH: process.env['PATH'] ?? '/usr/bin:/bin',
    LC_ALL: 'C',
    HOME: join(scratch, 'home'),
    XDG_DATA_HOME: join(scratch, 'data'),
    XDG_CONFIG_HOME: join(scratch, 'config'),
    TMPDIR: join(scratch, 'tmp'),
    GIT_CONFIG_NOSYSTEM: '1',
    GIT_AUTHOR_NAME: 'rig',
    GIT_AUTHOR_EMAIL: 'rig@example.invalid',
    GIT_COMMITTER_NAME: 'rig',
    GIT_COMMITTER_EMAIL: 'rig@example.invalid',
  }
  mkdirSync(base.HOME, {recursive: true})
  mkdirSync(base.TMPDIR, {recursive: true})
  return (bin, args, cwd, input = '', env = {}) =>
    limit(
      () =>
        new Promise<Result>((resolve) => {
          const child = spawn(bin, args, {cwd, env: {...base, ...env}, timeout: 150_000, killSignal: 'SIGKILL'})
          const out: Buffer[] = []
          const err: Buffer[] = []
          child.stdout.on('data', (chunk: Buffer) => out.push(chunk))
          child.stderr.on('data', (chunk: Buffer) => err.push(chunk))
          child.stdin.on('error', () => undefined)
          child.stdin.end(input)
          const done = (code: number) => {
            const stdout = Buffer.concat(out).toString()
            resolve({code, stdout, stderr: Buffer.concat(err).toString(), body: parse(stdout)})
          }
          child.on('error', () => done(127))
          child.on('close', (code) => done(code ?? 137))
        }),
    )
}

export async function must(run: Run, bin: string, args: string[], cwd: string): Promise<Result> {
  const result = await run(bin, args, cwd)
  if (result.code !== 0) {
    const said = `${result.stdout}${result.stderr}`.slice(0, 300)
    throw new Error(`setup: in ${cwd}: ${bin} ${args.join(' ')} answered ${result.code}: ${said}`)
  }
  return result
}

export function put(root: string, path: string, content: string | Buffer): void {
  mkdirSync(dirname(join(root, path)), {recursive: true})
  writeFileSync(join(root, path), content)
}

export function copy(from: string, to: string): string {
  cpSync(from, to, {recursive: true})
  return to
}

export function storeBytes(workspace: string): string {
  const hash = createHash('sha256')
  const walk = (path: string): void => {
    if (!existsSync(path)) return
    if (statSync(path).isDirectory()) {
      for (const name of readdirSync(path).toSorted()) walk(join(path, name))
      return
    }
    hash.update(relative(workspace, path)).update(readFileSync(path))
  }
  walk(join(workspace, '.napl/store'))
  walk(join(workspace, PIN))
  return hash.digest('hex')
}

export function pin(range: string, contract: number, v = 1): string {
  return `${JSON.stringify({contract, napl: range, v})}\n`
}

export function moduleFiles(workspace: string, name: string, sentence = `The ${name}.`): void {
  const prompt = `---\nmodule: ${name}\ndeps: []\ntargets: [rust]\n---\n# ${name}\n\n${sentence}\n`
  put(workspace, `crates/${name}/${name}.napl`, prompt)
  put(workspace, `crates/${name}/src/api.rs`, `pub fn ${name}() {}\n`)
}

export async function land(run: Run, bin: string, workspace: string, name: string, body: string): Promise<void> {
  put(workspace, `crates/${name}/src/api.rs`, body)
  await must(run, bin, ['add', '--module', name, '--no-verify'], workspace)
  const report = await must(run, bin, ['commit'], workspace)
  if (report.body['installed'] !== 1)
    throw new Error(`setup: ${bin} did not land ${name}: ${report.stdout.slice(0, 300)}`)
}

function sorted(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(sorted)
  if (!isRecord(value)) return value
  return Object.fromEntries(
    Object.keys(value)
      .toSorted()
      .map((key) => [key, sorted(value[key])]),
  )
}

export function writeObject(workspace: string, kind: string, body: Json): string {
  const payload = Buffer.from(`${JSON.stringify(sorted(body))}\n`)
  const bytes = Buffer.concat([Buffer.from(`napl-store ${kind} v1 ${payload.length}\n`), payload])
  const name = createHash('sha256').update(bytes).digest('hex')
  put(workspace, `.napl/store/objects/${name.slice(0, 2)}/${name.slice(2)}`, bytes)
  return name
}

export function headOf(workspace: string): string {
  return readFileSync(join(workspace, '.napl/store/HEAD'), 'utf8').trim()
}

export async function show(run: Run, bin: string, workspace: string, name: string): Promise<Json> {
  return record((await must(run, bin, ['show', name], workspace)).body['body'])
}

export async function states(run: Run, bin: string, workspace: string): Promise<Map<string, [string, Json]>> {
  const snapshot = await show(run, bin, workspace, headOf(workspace))
  const entries = await Promise.all(
    list(snapshot['states']).map(async (entry): Promise<[string, [string, Json]]> => {
      const name = text(record(entry)['state'])
      return [text(record(entry)['module']), [name, await show(run, bin, workspace, name)]]
    }),
  )
  return new Map(entries)
}

export async function history(run: Run, bin: string, workspace: string): Promise<string[]> {
  const log = await must(run, bin, ['log'], workspace)
  return list(log.body['entries'])
    .map((entry) => `${text(record(entry)['module'])}:${text(record(entry)['transition'])}`)
    .toSorted()
}

export async function mcp(
  run: Run,
  bin: string,
  workspace: string,
  calls: [string, Json][],
): Promise<{code: number; replies: Json[]}> {
  const open = {
    jsonrpc: '2.0',
    id: 0,
    method: 'initialize',
    params: {protocolVersion: '2025-06-18', capabilities: {}, clientInfo: {name: 'rig', version: '0'}},
  }
  const lines = [
    open,
    {jsonrpc: '2.0', method: 'notifications/initialized'},
    {jsonrpc: '2.0', id: 1, method: 'tools/list'},
    ...calls.map(([name, args], at) => ({
      jsonrpc: '2.0',
      id: at + 2,
      method: 'tools/call',
      params: {name, arguments: args},
    })),
  ]
  const result = await run(bin, ['mcp'], workspace, lines.map((line) => `${JSON.stringify(line)}\n`).join(''))
  return {code: result.code, replies: result.stdout.split('\n').filter(Boolean).map(parse)}
}
