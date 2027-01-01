import {createHash} from 'node:crypto'
import {appendFileSync, existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync} from 'node:fs'
import {dirname, join} from 'node:path'
import {isRecord, record, runner, text, type Json, type Result, type Run} from '../version-skew-lib.ts'
import {succeeded} from './server.ts'

export const MODULE = 'quote'
export const PROMPT = 'crates/quote/quote.napl'
export const CODE = 'crates/quote/src/api.rs'
export const SECTION = 'rounding'

const MANIFEST = '[package]\nname = "quote"\nversion = "0.1.0"\nedition = "2021"\n'

const BASE_CODE = 'pub fn total(lines: &[u32]) -> u32 {\n    lines.iter().sum()\n}\n'

const SPEC = `---
module: quote
deps: []
targets: [rust]
---
# Quote

A quote adds up order lines.

## Rounding {#rounding}

A quote rounds to whole cents.
`

export type Machine = {root: string; ws: string; data: string; env: Record<string, string>; execute: Run}

export function machine(scratch: string, name: string): Machine {
  const root = join(scratch, name)
  const ws = join(root, 'ws')
  const data = join(root, 'data')
  const env = {
    PATH: process.env['PATH'] ?? '/usr/bin:/bin',
    LC_ALL: 'C',
    HOME: join(root, 'home'),
    XDG_DATA_HOME: data,
    XDG_CONFIG_HOME: join(root, 'config'),
    TMPDIR: join(root, 'tmp'),
    GIT_CONFIG_GLOBAL: '/dev/null',
    GIT_CONFIG_NOSYSTEM: '1',
    GIT_AUTHOR_NAME: 'rig',
    GIT_AUTHOR_EMAIL: 'author@example.org',
    GIT_COMMITTER_NAME: 'rig',
    GIT_COMMITTER_EMAIL: 'author@example.org',
  }
  for (const dir of [ws, data, env.HOME, env.XDG_CONFIG_HOME, env.TMPDIR]) mkdirSync(dir, {recursive: true})
  return {root, ws, data, env, execute: runner(root)}
}

export function put(root: string, path: string, content: string | Buffer): void {
  mkdirSync(dirname(join(root, path)), {recursive: true})
  writeFileSync(join(root, path), content)
}

export function git(here: Machine, args: string[]): Promise<Result> {
  return succeeded(here.execute('git', args, here.ws, '', here.env), `git ${args.join(' ')}`)
}

export function tool(napl: string, here: Machine, args: string[], input = ''): Promise<Result> {
  return succeeded(here.execute(napl, args, here.ws, input, here.env), `napl ${args.join(' ')}`)
}

export async function commitAll(here: Machine, message: string): Promise<void> {
  await git(here, ['add', '-A'])
  await git(here, ['commit', '-q', '-m', message])
}

function claims(): string {
  return `module: quote\ntarget: rust\nstale: false\nentries:\n  - promptLines: [3, 3]\n    file: "${CODE}"\n    lines: [1, 3]\n    note: "adds up"\n`
}

export async function land(napl: string, here: Machine, message: string): Promise<void> {
  const map = join(here.root, 'claims.yaml')
  writeFileSync(map, claims())
  const staged = await tool(napl, here, ['add', '--module', MODULE, '--attribution', map])
  await tool(napl, here, ['commit', '--staged', text(staged.body['record'])])
  await commitAll(here, message)
}

export async function workspace(napl: string, here: Machine, code = BASE_CODE): Promise<void> {
  await git(here, ['init', '-q', '-b', 'main'])
  await git(here, ['config', 'user.email', 'author@example.org'])
  await git(here, ['config', 'user.name', 'author'])
  await tool(napl, here, ['init'])
  put(here.ws, 'crates/quote/Cargo.toml', MANIFEST)
  put(here.ws, PROMPT, SPEC)
  put(here.ws, CODE, code)
  await land(napl, here, 'base')
}

export function link(here: Machine, server: string, project: string): void {
  put(here.ws, '.napl/remote.json', `${JSON.stringify({v: 1, server, project})}\n`)
}

export async function mcp(napl: string, here: Machine, name: string, args: Json): Promise<Json> {
  const call = {jsonrpc: '2.0', id: 1, method: 'tools/call', params: {name, arguments: args}}
  const said = await tool(napl, here, ['mcp'], `${JSON.stringify(call)}\n`)
  const reply: unknown = JSON.parse(said.stdout.split('\n')[0] ?? '')
  return record(record(record(reply)['result'])['structuredContent'])
}

export async function promptEvent(napl: string, here: Machine, asked: string): Promise<string> {
  const payload = {session_id: 'forgery-session', cwd: here.ws, prompt: asked}
  const said = await tool(napl, here, ['hook', 'claude-code', 'prompt'], JSON.stringify(payload))
  const event = /this prompt is event ([0-9A-Za-z]{26})/.exec(said.stdout)?.[1]
  if (!event) throw new Error(`setup: the prompt hook named no event: ${said.stdout.slice(0, 200)}`)
  return event
}

export async function propose(napl: string, here: Machine, sentence: string): Promise<string> {
  const event = await promptEvent(napl, here, `Please add this: ${sentence}`)
  const answer = await mcp(napl, here, 'napl_propose', {
    promptEventIds: [event],
    disposition: 'amended',
    module: MODULE,
    rationale: 'the person asked for it',
    ops: [{op: 'add-sentence', section: SECTION, text: sentence}],
  })
  const id = text(answer['proposalId'])
  if (!id) throw new Error(`setup: napl_propose named no proposal: ${JSON.stringify(answer)}`)
  return id
}

export function draftArea(here: Machine, id: string): string {
  const areas = join(here.data, 'napl')
  const queue = [areas]
  while (queue.length > 0) {
    const dir = queue.pop() ?? areas
    if (existsSync(join(dir, 'proposals', `${id}.json`))) return dir
    if (!existsSync(dir)) continue
    for (const entry of readdirSync(dir, {withFileTypes: true})) {
      if (entry.isDirectory()) queue.push(join(dir, entry.name))
    }
  }
  throw new Error(`setup: no private data directory holds the draft ${id}`)
}

export function draftResult(here: Machine, id: string): string {
  const draft: unknown = JSON.parse(readFileSync(join(draftArea(here, id), 'proposals', `${id}.json`), 'utf8'))
  return text(record(record(draft)['result'])['text'])
}

export function canonical(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(canonical).join(',')}]`
  if (!isRecord(value)) return JSON.stringify(value)
  const members = Object.keys(value)
    .toSorted()
    .map((key) => `${JSON.stringify(key)}:${canonical(value[key])}`)
  return `{${members.join(',')}}`
}

export function envelope(kind: string, payload: string | Buffer): {name: string; bytes: Buffer} {
  const body = Buffer.from(payload)
  const bytes = Buffer.concat([Buffer.from(`napl-store ${kind} v1 ${body.length}\n`), body])
  return {name: createHash('sha256').update(bytes).digest('hex'), bytes}
}

export function decisionEnvelope(
  object: string,
  principal: string,
  surface: string,
): {name: string; bytes: Buffer; payload: string} {
  const decision = {
    v: 1,
    subject: {kind: 'proposal', id: object},
    outcome: 'approved',
    principal,
    surface,
    at: '2027-01-01T00:00:00Z',
  }
  const payload = `${canonical(decision)}\n`
  return {...envelope('decision', payload), payload}
}

export function refFile(here: Machine, id: string): string {
  return join(here.ws, '.napl/store/proposals', id)
}

export function proposalObject(here: Machine, id: string): string {
  return readFileSync(refFile(here, id), 'utf8').split('\n')[0] ?? ''
}

export function writeObject(here: Machine, object: {name: string; bytes: Buffer}): void {
  put(here.ws, join('.napl/store/objects', object.name.slice(0, 2), object.name.slice(2)), object.bytes)
}

export function forgeIntoStore(here: Machine, id: string, principal: string, surface: string): string {
  const area = draftArea(here, id)
  const decision = decisionEnvelope(proposalObject(here, id), principal, surface)
  writeObject(here, decision)
  appendFileSync(refFile(here, id), `${decision.name}\n`)
  put(area, join('decisions', `${decision.name}.json`), decision.payload)
  return decision.name
}

export async function state(napl: string, here: Machine, id: string): Promise<string> {
  const said = await tool(napl, here, ['proposal', 'list'])
  const proposals = record(said.body)['proposals']
  const found = (Array.isArray(proposals) ? proposals : []).map(record).find((one) => one['id'] === id)
  return text(found?.['state'])
}

export function push(sync: string, here: Machine, server: string, token: string): Promise<Result> {
  const env = {...here.env, NAPL_SYNC_TOKEN: token, NAPL_SYNC_SERVER: server, NAPL_SYNC_CREDENTIALS: 'file'}
  return here.execute(sync, ['push'], here.ws, '', env)
}
