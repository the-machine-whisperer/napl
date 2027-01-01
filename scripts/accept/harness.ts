import {accessSync, constants, mkdirSync, realpathSync, statSync} from 'node:fs'
import {join, resolve} from 'node:path'
import {list, parse, record, run, text, Undecided, type Env, type Json, type Ran} from './rig.ts'
import {CREDENTIALS} from './secrets.ts'

export type Harness = 'claude-code' | 'codex'
export const HARNESSES: Harness[] = ['claude-code', 'codex']

export type Reply = {
  session: string | null
  tokens: number
  acted: boolean
  failure: string | null
  infra: boolean
  started: boolean
}

export type Live = {
  harness: Harness
  bin: string
  program: string
  version: string
  standin: boolean
  models: Set<string>
  model: string | null
  cap: number
  used: number
  seconds: number
}

export type Who = {harness: Harness; program: string; version: string; model: string | null; standin: boolean}

export const UNREPORTED_TURN = 250_000

const NAMES = {'claude-code': 'claude', codex: 'codex'}

const ANSWERS = {
  'claude-code': /^\d+\.\d+\.\d+ \(Claude Code\)$/,
  codex: /^codex-cli \d+\.\d+\.\d+(-[\w.]+)?$/,
}

const ALLOWED = [
  'Read,Glob,Grep,Edit,Write,MultiEdit',
  'mcp__napl__napl_state,mcp__napl__napl_context,mcp__napl__napl_propose,mcp__napl__napl_check',
  'Bash(napl proposal list),Bash(napl proposal withdraw:*),Bash(napl status),Bash(napl add:*),Bash(napl commit)',
].join(',')

const INFRA =
  /\b(401|403|429|5\d\d)\b|authenticat|unauthori[sz]ed|rate.?limit|overloaded|ECONN|ENOTFOUND|ETIMEDOUT|network|unknown option|unexpected argument/i

function runnable(path: string): boolean {
  try {
    accessSync(path, constants.X_OK)
    return statSync(path).isFile()
  } catch {
    return false
  }
}

export function located(given: string, path: string): string {
  if (given.includes('/')) return resolve(given)
  const found = path
    .split(':')
    .map((dir) => join(dir, given))
    .find(runnable)
  return found ?? given
}

function real(path: string): string {
  try {
    return realpathSync(path)
  } catch {
    return path
  }
}

export function who(live: Live): Who {
  const model = [...live.models].toSorted().join(' ') || null
  return {harness: live.harness, program: live.program, version: live.version, model, standin: live.standin}
}

export async function connect(
  harness: Harness,
  given: string | null,
  options: {live: boolean; model: string | null; env: Env},
): Promise<{session: Live; credentials: Env}> {
  if (!options.live) throw new Undecided('live-not-enabled', 'a live run spends tokens and needs --live')
  const credentials: Env = {}
  for (const name of CREDENTIALS[harness]) {
    const value = process.env[name]
    if (value) credentials[name] = value
  }
  if (Object.keys(credentials).length === 0) {
    throw new Undecided(`credential-absent:${NAMES[harness]}`, `set ${CREDENTIALS[harness].join(' or ')}`)
  }
  const cap = Number(process.env['NAPL_LIVE_TOKEN_CAP'])
  if (!(cap > 0)) throw new Undecided('token-cap-absent', 'set NAPL_LIVE_TOKEN_CAP to the most tokens a run may use')
  const bin = located(given ?? NAMES[harness], options.env['PATH'] ?? '')
  const probe = await run(bin, ['--version'], {cwd: options.env['TMPDIR'] ?? '.', env: options.env, seconds: 60})
  if (probe.code !== 0) throw new Undecided(`tool-absent:${NAMES[harness]}`, `${bin} --version: ${probe.err}`)
  const program = real(bin)
  const version = probe.out.trim()
  const below = [bin, program].some((path) => path.split('/').includes('standins'))
  const standin = below || !ANSWERS[harness].test(version)
  const seconds = Number(process.env['NAPL_LIVE_TURN_SECONDS']) || 900
  const named = {harness, bin, program, version, standin, models: new Set<string>()}
  return {session: {...named, model: options.model, cap, used: 0, seconds}, credentials}
}

function claudeArgs(live: Live, prompt: string, session: string | null): string[] {
  return [
    '-p',
    prompt,
    '--output-format',
    'json',
    '--setting-sources',
    'project',
    '--mcp-config',
    '.mcp.json',
    '--strict-mcp-config',
    '--permission-mode',
    'acceptEdits',
    '--allowedTools',
    ALLOWED,
    ...(live.model ? ['--model', live.model] : []),
    ...(session ? ['--resume', session] : []),
  ]
}

function codexArgs(live: Live, workspace: string, prompt: string, session: string | null, trusted: boolean): string[] {
  return [
    'exec',
    '--json',
    '-c',
    'sandbox_mode="workspace-write"',
    '-c',
    'approval_policy="never"',
    '-c',
    `projects.${JSON.stringify(workspace)}.trust_level="trusted"`,
    ...(trusted ? ['--dangerously-bypass-hook-trust'] : []),
    ...(live.model ? ['--model', live.model] : []),
    ...(session ? ['resume', session] : []),
    prompt,
  ]
}

type Read = Omit<Reply, 'tokens' | 'started' | 'infra'> & {tokens: number | null; models: string[]}

function counted(usage: Json, names: string[]): number | null {
  const held = names.map((name) => usage[name]).filter((value) => typeof value === 'number')
  return held.length === 0 ? null : held.reduce((sum, value) => sum + value, 0)
}

function claudeReply(ran: Ran): Read {
  const body = parse(ran.out.trim())
  const usage = record(body['usage'])
  const tokens = counted(usage, [
    'output_tokens',
    'input_tokens',
    'cache_creation_input_tokens',
    'cache_read_input_tokens',
  ])
  const failed = ran.code !== 0 || body['is_error'] !== false
  const failure = failed ? `exit ${ran.code} ${ran.signal ?? ''} ${text(body['result'])} ${ran.err}`.trim() : null
  const acted = Number(usage['output_tokens'] ?? 0) > 0
  const models = Object.keys(record(body['modelUsage']))
  return {session: text(body['session_id']) || null, tokens, acted, failure, models}
}

function codexReply(ran: Ran): Read {
  const events: Json[] = ran.out.split('\n').map(parse)
  const of = (type: string) => events.filter((event) => event['type'] === type)
  const tokens = counted(record(of('turn.completed').at(-1)?.['usage']), ['input_tokens', 'output_tokens'])
  const errors = [
    ...of('turn.failed').map((event) => text(record(event['error'])['message'])),
    ...of('error').map((event) => text(event['message'])),
  ]
  const failed = ran.code !== 0 || of('turn.completed').length === 0
  const failure = failed ? `exit ${ran.code} ${ran.signal ?? ''} ${list(errors).join(' ')} ${ran.err}`.trim() : null
  const acted = events.some((event) => text(event['type']).startsWith('item.'))
  const models = events.map((event) => text(event['model'])).filter(Boolean)
  return {session: text(of('thread.started')[0]?.['thread_id']) || null, tokens, acted, failure, models}
}

export async function turn(
  live: Live,
  at: {workspace: string; env: Env; prompt: string; session: string | null; trusted?: boolean},
): Promise<Reply> {
  if (live.used >= live.cap) {
    const failure = 'the token cap is used up'
    return {session: at.session, tokens: 0, acted: false, failure, infra: true, started: false}
  }
  const claude = live.harness === 'claude-code'
  const args = claude
    ? claudeArgs(live, at.prompt, at.session)
    : codexArgs(live, at.workspace, at.prompt, at.session, at.trusted ?? true)
  const env = claude
    ? {...at.env, CLAUDE_CONFIG_DIR: join(at.env['HOME'] ?? '', '.claude')}
    : {...at.env, CODEX_HOME: join(at.env['HOME'] ?? '', '.codex')}
  if (!claude) mkdirSync(join(at.env['HOME'] ?? '', '.codex'), {recursive: true})
  const ran = await run(live.bin, args, {cwd: at.workspace, env, seconds: live.seconds})
  const {models, tokens: reported, ...reply} = claude ? claudeReply(ran) : codexReply(ran)
  const tokens = reported ?? (ran.spawned ? UNREPORTED_TURN : 0)
  live.used += tokens
  for (const model of models) live.models.add(model)
  const cut = ran.signal !== null || ran.code === 127
  const infra = reply.failure !== null && !reply.acted && (cut || INFRA.test(reply.failure))
  return {...reply, tokens, infra, started: ran.spawned}
}
