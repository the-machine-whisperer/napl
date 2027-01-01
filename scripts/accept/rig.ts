import {spawn} from 'node:child_process'
import {cpSync, existsSync, mkdirSync, readdirSync, readFileSync, renameSync, rmSync, writeFileSync} from 'node:fs'
import {dirname, join} from 'node:path'
import {createInterface} from 'node:readline'
import type {Readable} from 'node:stream'
import {list, parse, record, text, type Json} from '../verify/version-skew-lib.ts'
import {withheld} from './secrets.ts'

export {list, parse, record, text, type Json}

export type Ran = {code: number; out: string; err: string; signal: string | null; spawned: boolean}
export type Env = Record<string, string>

export const ROOT = join(import.meta.dirname, '../..')

export class Undecided extends Error {
  reason: string
  constructor(reason: string, detail: string) {
    super(detail)
    this.reason = reason
  }
}

export function readJson(path: string): Json {
  return record(JSON.parse(readFileSync(path, 'utf8')))
}

export function put(path: string, content: string): void {
  mkdirSync(dirname(path), {recursive: true})
  writeFileSync(path, content)
}

const groups = new Set<number>()

function halt(group: number): void {
  try {
    process.kill(-group, 'SIGKILL')
  } catch {
    return
  }
}

for (const signal of ['SIGINT', 'SIGTERM'] as const) {
  process.once(signal, () => {
    for (const group of groups) halt(group)
    process.exit(3)
  })
}

function collected(stream: Readable): () => string {
  const chunks: Buffer[] = []
  stream.on('data', (chunk: Buffer) => chunks.push(chunk))
  return () => Buffer.concat(chunks).toString()
}

export function run(
  program: string,
  args: string[],
  options: {cwd: string; env: Env; input?: string; seconds?: number},
): Promise<Ran> {
  return new Promise((resolve) => {
    const child = spawn(program, args, {cwd: options.cwd, env: options.env, detached: true})
    const out = collected(child.stdout)
    const err = collected(child.stderr)
    if (child.pid) groups.add(child.pid)
    const stop = () => child.pid && halt(child.pid)
    const timer = setTimeout(stop, (options.seconds ?? 120) * 1000)
    const done = (code: number, signal: string | null, extra = '') => {
      clearTimeout(timer)
      if (child.pid) groups.delete(child.pid)
      resolve({code, signal, out: out(), err: err() + extra, spawned: child.pid !== undefined})
    }
    child.stdin.on('error', () => undefined)
    child.on('error', (error) => done(127, null, error.message))
    child.on('close', (code, signal) => done(code ?? 128, signal))
    child.stdin.end(options.input ?? '')
  })
}

export async function must(program: string, args: string[], options: Parameters<typeof run>[2]): Promise<string> {
  const ran = await run(program, args, options)
  if (ran.code !== 0) throw new Error(`${program} ${args.join(' ')} exited ${ran.code}: ${ran.out}${ran.err}`)
  return ran.out
}

export function plain(shown: unknown): string {
  return text(shown)
    .replace(/^<napl-data>\n/, '')
    .replace(/\n<\/napl-data>$/, '')
    .replaceAll('&lt;', '<')
}

export function isolated(work: string, napl: string): Env {
  const env: Env = {
    PATH: `${dirname(napl)}:${process.env['PATH'] ?? '/usr/bin:/bin'}`,
    HOME: join(work, 'home'),
    XDG_DATA_HOME: join(work, 'data'),
    XDG_CONFIG_HOME: join(work, 'config'),
    TMPDIR: join(work, 'tmp'),
    GIT_CONFIG_NOSYSTEM: '1',
  }
  for (const name of ['HOME', 'XDG_DATA_HOME', 'XDG_CONFIG_HOME', 'TMPDIR']) {
    mkdirSync(env[name] ?? work, {recursive: true})
  }
  return env
}

export async function mcp(napl: string, workspace: string, env: Env) {
  const child = spawn(napl, ['mcp', '--workspace', workspace], {env, stdio: ['pipe', 'pipe', 'ignore']})
  child.stdin.on('error', () => undefined)
  const lines = createInterface({input: child.stdout})[Symbol.asyncIterator]()
  let id = 0
  const request = async (method: string, params: Json): Promise<Json> => {
    id += 1
    child.stdin.write(`${JSON.stringify({jsonrpc: '2.0', id, method, params})}\n`)
    const next = await lines.next()
    const reply = parse(next.done ? '' : text(next.value))
    if (reply['id'] !== id || reply['error']) throw new Error(`${method} answered ${JSON.stringify(reply)}`)
    return record(reply['result'])
  }
  await request('initialize', {
    protocolVersion: '2025-11-25',
    capabilities: {},
    clientInfo: {name: 'rig', version: '0'},
  })
  child.stdin.write(`${JSON.stringify({jsonrpc: '2.0', method: 'notifications/initialized'})}\n`)
  const call = async (name: string, args: Json): Promise<Json> => {
    const result = await request('tools/call', {name, arguments: args})
    if (result['isError'] === true) throw new Error(`${name} refused: ${JSON.stringify(result['structuredContent'])}`)
    return record(result['structuredContent'])
  }
  const close = () =>
    new Promise<void>((resolve) => {
      child.on('close', () => resolve())
      child.stdin.end()
    })
  return {call, close}
}

export async function naplJson(napl: string, workspace: string, env: Env, args: string[]): Promise<Json> {
  return parse(await must(napl, args, {cwd: workspace, env}))
}

export async function commitAll(workspace: string, env: Env, message: string): Promise<void> {
  await must('git', ['add', '-A'], {cwd: workspace, env})
  await must('git', ['commit', '--quiet', '--allow-empty', '-m', message], {cwd: workspace, env})
}

export type Rig = {napl: string; workspace: string; env: Env; person: string | null}

export async function approve(rig: Rig): Promise<void> {
  const {napl, workspace, env} = rig
  const principal = text((await naplJson(napl, workspace, env, ['config', 'principal']))['principal'])
  if (rig.person) {
    const ran = await run(rig.person, [workspace, principal], {cwd: workspace, env})
    if (ran.code !== 0) throw new Undecided('person-failed', `${rig.person} exited ${ran.code}: ${ran.err}`)
    return
  }
  const said = join(env['TMPDIR'] ?? dirname(workspace), `review-${process.pid}-${Math.random().toString(36).slice(2)}`)
  const quoted = (word: string) => `'${word.replaceAll("'", "'\\''")}'`
  await run('script', ['-qfec', `${quoted(napl)} review > ${quoted(said)}`, '/dev/null'], {
    cwd: workspace,
    env: {...withheld(process.env), ...env},
    input: 'y\n'.repeat(64),
  })
  const answer = parse(existsSync(said) ? readFileSync(said, 'utf8').replaceAll('\r', '').trim() : '')
  rmSync(said, {force: true})
  if (answer['outcome'] === 'review-refused')
    throw new Undecided(`review-refused:${text(answer['reason'])}`, text(answer['detail']))
  if (!Array.isArray(answer['decisions'])) throw new Undecided('person-failed', 'napl review answered no decisions')
}

async function waiting(rig: Rig): Promise<number> {
  const listed = await naplJson(rig.napl, rig.workspace, rig.env, ['proposal', 'list'])
  return list(listed['proposals']).filter((entry) => ['proposed', 'conflict'].includes(text(record(entry)['state'])))
    .length
}

export async function approveWaiting(rig: Rig): Promise<void> {
  if ((await waiting(rig)) > 0) await approve(rig)
}

function copyTemplates(from: string, to: string): void {
  cpSync(from, to, {recursive: true})
  for (const entry of readdirSync(to, {recursive: true, encoding: 'utf8'}).toSorted((a, b) => b.length - a.length)) {
    const name = entry.split('/').at(-1) ?? ''
    const renamed = name.replace('dot-', '.').replace(/\.tmpl$/, '')
    if (renamed !== name) renameSync(join(to, entry), join(to, dirname(entry), renamed))
  }
}

export async function prepare(
  rig: Rig,
  options: {workspace: string; harness: string; auto: boolean; hooks: boolean},
): Promise<void> {
  const {napl, workspace, env} = rig
  const spec = readJson(join(ROOT, 'scripts/accept/workspaces', `${options.workspace}.json`))
  const git = (args: string[]) => must('git', args, {cwd: workspace, env})
  const call = (args: string[]) => must(napl, args, {cwd: workspace, env})
  mkdirSync(workspace, {recursive: true})
  await git(['init', '--quiet', '-b', 'main'])
  await git(['config', 'user.email', 'dev@example.org'])
  await git(['config', 'user.name', 'dev'])
  for (const [path, content] of Object.entries(record(spec['files']))) put(join(workspace, path), text(content))
  await commitAll(workspace, env, 'seed')
  await call(['init'])
  if (spec['templates']) copyTemplates(join(ROOT, text(spec['templates'])), workspace)
  if (spec['seed']) await call(['init', '--seed', text(spec['seed'])])
  const modules = list(spec['modules']).map(text)
  for (const module of modules) await call(['add', '--module', module])
  if (modules.length > 0) await call(['commit'])
  await call(['init', '--agent', options.harness])
  if (!options.hooks) {
    rmSync(join(workspace, options.harness === 'codex' ? '.codex/hooks.json' : '.claude/settings.json'))
  }
  if (options.auto) {
    put(join(workspace, '.napl/policy.json'), '{"v":1,"mode":"auto"}\n')
    await approve(rig)
  }
  await commitAll(workspace, env, 'napl')
}

function words(sentence: string): string[] {
  return sentence
    .toLowerCase()
    .replace(/(\d),(?=\d)/g, '$1')
    .split(/[^\p{L}\p{N}]+/u)
    .filter(Boolean)
}

export async function judgeWorkspace(
  rig: Rig,
  expected: {require: string[][]; forbid: string[][]; land: string | null; hooks: boolean},
): Promise<string[]> {
  const server = await mcp(rig.napl, rig.workspace, rig.env)
  const state = await server.call('napl_state', {depth: 'full'})
  await server.close()
  const sentences = list(state['modules']).flatMap((module) =>
    list(record(module)['sections']).flatMap((section) =>
      list(record(section)['sentences']).map((sentence) => plain(record(sentence)['text'])),
    ),
  )
  const wrong: string[] = []
  const negated = (held: string[]) => ['no', 'not', 'never', 'nor'].some((word) => held.includes(word))
  for (const group of expected.forbid) {
    const hit = sentences.map(words).find((held) => group.every((word) => held.includes(word)) && !negated(held))
    if (hit) wrong.push(`a sentence still states ${group.join(' ')}`)
  }
  for (const group of expected.require) {
    if (!sentences.map(words).some((held) => group.every((word) => held.includes(word))))
      wrong.push(`no sentence states ${group.join(' ')}`)
  }
  const status = await naplJson(rig.napl, rig.workspace, rig.env, ['status'])
  const open = list(status['undispositioned']).length
  if (open > 0) wrong.push(`${open} prompts have no disposition`)
  const gaps = list(status['captureGaps']).filter(
    (gap) => expected.hooks || text(record(gap)['reason']) !== 'no-hook-events',
  )
  if (gaps.length > 0) wrong.push(`capture gaps: ${JSON.stringify(gaps)}`)
  if ((await waiting(rig)) > 0) wrong.push('proposals still wait')
  const unlanded = list(status['pending']).filter((entry) => record(entry)['module'] === expected.land)
  if (unlanded.length > 0) wrong.push(`code was not landed: ${JSON.stringify(unlanded)}`)
  return wrong.map((line) => `${line}; the spec is ${JSON.stringify(sentences)}`)
}
