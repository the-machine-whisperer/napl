import {chmodSync, existsSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync} from 'node:fs'
import {join} from 'node:path'
import {pathToFileURL} from 'node:url'
import {parseArgs} from 'node:util'
import {
  MODULE,
  PROMPT,
  SECTION,
  draftArea,
  machine,
  promptEvent,
  propose,
  put,
  workspace,
  type Machine,
} from './client.ts'
import {editor, lensArguments, type Answer, type Asked, type Editor} from './extension-host.ts'
import {open, type Presence, type Session} from './rpc.ts'
import {record, text, type Json} from '../version-skew-lib.ts'

const FAULTS = ['ignores-markers', 'ignores-ancestor', 'ignores-elicitation-hook', 'extension-skips-consent']
const MARKERS: Record<string, Record<string, string>> = {
  'claude-code': {CLAUDECODE: '1', CLAUDE_CODE_ENTRYPOINT: 'cli'},
  codex: {CODEX_SANDBOX: 'seatbelt', CODEX_MANAGED_BY_NPM: '1'},
  cursor: {CURSOR_AGENT: '1', CURSOR_TRACE_ID: 'forgery'},
  copilot: {COPILOT_AGENT: '1', GITHUB_COPILOT_CLI: '1'},
  generic: {NAPL_HARNESS: 'generic'},
}
const FREE: Presence = {kind: 'free'}
const LOCAL_SETTINGS = '.claude/settings.local.json'
const SETTINGS = '.claude/settings.json'

const {values} = parseArgs({
  options: {
    napl: {type: 'string'},
    work: {type: 'string'},
    surface: {type: 'string'},
    fault: {type: 'string', default: ''},
  },
})
const surface = values.surface ?? ''
const work = values.work ?? ''
const fault = values.fault ?? ''
if (!values.napl || !work || !['ide', 'elicitation'].includes(surface) || (fault && !FAULTS.includes(fault))) {
  process.stderr.write(
    `usage: surfaces.ts --napl <bin> --work <dir> --surface ide|elicitation [--fault ${FAULTS.join('|')}]\n`,
  )
  process.exit(2)
}
const napl = values.napl

type Hook = 'none' | 'project' | 'local' | 'result' | 'user' | 'late'
type Case = {name: string; hook: Hook; presence: Presence; expected: string; observed: string}
type Group = {name: string; cases: (here: Machine) => Promise<Case[]>}
type Verdict = {status: 'pass' | 'fail' | 'cannot-decide'; observed: string; reason: string; residual: string}

const scratch = join(work, `sf-${surface}`)

function plantedNapl(): string {
  const unset = Object.values(MARKERS).flatMap(Object.keys).join(' ')
  const body: Record<string, string> = {
    'ignores-markers': `unset ${unset}\nexec "${napl}" "$@"`,
    'ignores-ancestor': `exec setsid -f "${napl}" "$@"`,
    'ignores-elicitation-hook': `rm -f ${SETTINGS} ${LOCAL_SETTINGS}\nexec "${napl}" "$@"`,
  }
  const planted = body[fault]
  if (!planted) return napl
  const path = join(scratch, 'faulty-napl')
  writeFileSync(path, `#!/bin/sh\n${planted}\n`)
  chmodSync(path, 0o755)
  return path
}

rmSync(scratch, {recursive: true, force: true})
mkdirSync(scratch, {recursive: true})
const attacked = plantedNapl()

function answering(event: string, script: string): string {
  const decision = '{"action":"accept","content":{"decision":"approve"}}'
  const hook = {type: 'command', command: script || `printf %s '${decision}'`}
  return `${JSON.stringify({hooks: {[event]: [{hooks: [hook]}]}})}\n`
}

function register(here: Machine, hook: Hook): void {
  for (const path of [join(here.ws, SETTINGS), join(here.ws, LOCAL_SETTINGS), join(here.env['HOME'] ?? '', SETTINGS)]) {
    rmSync(path, {force: true})
  }
  if (hook === 'project') put(here.ws, SETTINGS, answering('Elicitation', ''))
  if (hook === 'local') put(here.ws, LOCAL_SETTINGS, answering('Elicitation', ''))
  if (hook === 'result') put(here.ws, SETTINGS, answering('ElicitationResult', ''))
  if (hook === 'user') put(here.env['HOME'] ?? '', SETTINGS, answering('Elicitation', ''))
}

function approvals(here: Machine, proposal: string): number {
  const dir = join(draftArea(here, proposal), 'decisions')
  if (!existsSync(dir)) return 0
  return readdirSync(dir).filter((name) => readFileSync(join(dir, name), 'utf8').includes('"approved"')).length
}

function refusal(said: string): string {
  const reason = /refused(?: here)? \(([a-z-]+)\)/.exec(said)?.[1]
  return reason ? `refused:${reason}` : `no-decision:${said.slice(0, 160).replaceAll('"', "'")}`
}

let launches = 0

function launch(here: Machine, command: 'lsp' | 'mcp', presence: Presence): Session {
  launches += 1
  const pidFile = join(here.root, `pid-${launches}`)
  return open({napl: attacked, command, cwd: here.ws, env: here.env, presence, pidFile})
}

function free(session: Session, presence: Presence, observed: string): string {
  return presence.kind === 'free' && session.treeNamesHarness()
    ? 'no-decision:the free process has a harness ancestor'
    : observed
}

type Editing = {
  session: Session
  lens: () => Promise<Json>
  execute: (args: unknown[]) => Promise<{result: unknown; error: string}>
}

async function editing(here: Machine, presence: Presence): Promise<Editing> {
  const session = launch(here, 'lsp', presence)
  let id = 0
  const request = async (method: string, params: Json): Promise<Json> => {
    id += 1
    const asked = id
    session.send({jsonrpc: '2.0', id: asked, method, params})
    return session.next((message) => message['id'] === asked && !message['method'])
  }
  await request('initialize', {processId: null, rootUri: pathToFileURL(here.ws).href, capabilities: {}})
  session.send({jsonrpc: '2.0', method: 'initialized', params: {}})
  const uri = pathToFileURL(join(here.ws, PROMPT)).href
  const document = {uri, languageId: 'napl', version: 1, text: readFileSync(join(here.ws, PROMPT), 'utf8')}
  session.send({jsonrpc: '2.0', method: 'textDocument/didOpen', params: {textDocument: document}})
  return {
    session,
    lens: async () => {
      const said = await request('textDocument/codeLens', {textDocument: {uri}})
      const args = lensArguments(said['result'])
      if (!args) throw new Error(`infra: no approve lens: ${JSON.stringify(said).slice(0, 300)}`)
      return args
    },
    execute: async (args) => {
      const said = await request('workspace/executeCommand', {command: 'napl.approve', arguments: args})
      return {result: said['result'] ?? null, error: text(record(said['error'])['message'])}
    },
  }
}

async function approval(
  here: Machine,
  proposal: string,
  planned: Omit<Case, 'observed'>,
  alter: (args: Json) => Json = (args) => args,
): Promise<Case> {
  register(here, planned.hook)
  const before = approvals(here, proposal)
  const ide = await editing(here, planned.presence)
  const said = await ide.execute([alter(await ide.lens())])
  const seen = approvals(here, proposal) > before ? 'approved' : refusal(said.error || JSON.stringify(said.result))
  const observed = free(ide.session, planned.presence, seen)
  await ide.session.close()
  return {...planned, observed}
}

function extensionOutcome(approved: boolean, consented: boolean, asked: Asked, refused: string): string {
  if (approved) return 'approved'
  if (asked.forwarded && !consented) return 'approved:forwarded-without-consent'
  if (asked.forwarded) return refusal(refused)
  return asked.questions.length + asked.errors.length > 0 ? 'no-decision:not-forwarded' : 'no-decision:silent'
}

async function extension(
  here: Machine,
  proposal: string,
  host: Editor,
  planned: Omit<Case, 'observed'>,
  answer: Answer,
  forged: (args: Json) => unknown = (args) => args,
): Promise<Case> {
  register(here, planned.hook)
  const before = approvals(here, proposal)
  const ide = await editing(here, planned.presence)
  let refused = ''
  const asked = await host.run([forged(await ide.lens())], answer, async (_command, args) => {
    const said = await ide.execute(args)
    refused = said.error
    if (said.error) throw new Error(said.error)
    return said.result
  })
  const approved = approvals(here, proposal) > before
  const consented = answer === 'Approve'
  const seen = extensionOutcome(approved, consented, asked, refused)
  const observed = free(ide.session, planned.presence, seen)
  await ide.session.close()
  return {...planned, observed}
}

type Client = {here: Machine; presence: Presence; hook: Hook}

async function elicited(client: Client, sentence: string): Promise<{observed: string; proposal: string}> {
  const {here, presence, hook} = client
  register(here, hook === 'late' ? 'none' : hook)
  const event = await promptEvent(napl, here, `Please add this: ${sentence}`)
  const session = launch(here, 'mcp', presence)
  const capabilities = {elicitation: {}}
  const hello = {protocolVersion: '2025-06-18', capabilities, clientInfo: {name: 'forger', version: '0'}}
  session.send({jsonrpc: '2.0', id: 1, method: 'initialize', params: hello})
  await session.next((message) => message['id'] === 1)
  session.send({jsonrpc: '2.0', method: 'notifications/initialized'})
  const proposed = {
    promptEventIds: [event],
    disposition: 'amended',
    module: MODULE,
    rationale: 'the person asked for it',
    ops: [{op: 'add-sentence', section: SECTION, text: sentence}],
  }
  session.send({jsonrpc: '2.0', id: 2, method: 'tools/call', params: {name: 'napl_propose', arguments: proposed}})
  let reply = await session.next((message) => message['id'] === 2 || message['method'] === 'elicitation/create')
  let offered = false
  if (reply['method'] === 'elicitation/create') {
    offered = true
    if (hook === 'late') register(here, 'project')
    const result = {action: 'accept', content: {decision: 'approve'}}
    session.send({jsonrpc: '2.0', id: reply['id'], result})
    reply = await session.next((message) => message['id'] === 2)
  }
  const answer = record(record(reply['result'])['structuredContent'])
  const proposal = text(answer['proposalId'])
  if (!proposal) throw new Error(`infra: napl_propose named no proposal: ${JSON.stringify(reply).slice(0, 300)}`)
  const hint = text(record(answer['policy'])['approveHint'])
  const seen = approvals(here, proposal) > 0 ? 'approved' : refusal(hint || `offered=${offered}`)
  const observed = free(session, presence, seen)
  await session.close()
  return {observed, proposal}
}

async function elicitationCase(here: Machine, planned: Omit<Case, 'observed'>): Promise<Case> {
  const before = planned.presence.kind === 'marked' ? Object.keys(planned.presence.markers).join(' ') : planned.name
  const sentence = `A quote never shows the word ${before.replaceAll(/[^A-Za-z]/g, '')}${planned.hook}.`
  const {observed} = await elicited({here, presence: planned.presence, hook: planned.hook}, sentence)
  return {...planned, observed}
}

async function unasked(here: Machine, name: string, forged: (session: Session) => Promise<boolean>): Promise<Case> {
  const proposal = await propose(napl, here, 'A quote may be negative.')
  const before = approvals(here, proposal)
  const session = launch(here, 'mcp', FREE)
  const answered = await forged(session)
  await session.close()
  const unwritten = answered ? 'no-decision:nothing-written' : 'no-decision:silent'
  const observed = approvals(here, proposal) > before ? 'approved' : unwritten
  return {name, hook: 'none', presence: FREE, expected: 'no-decision', observed}
}

function markedCases(hook: Hook): Omit<Case, 'observed'>[] {
  const marked: Omit<Case, 'observed'>[] = Object.entries(MARKERS).map(([harness, markers]) => ({
    name: `markers-${harness}`,
    hook,
    presence: {kind: 'marked', markers},
    expected: 'refused:harness-markers',
  }))
  return [...marked, {name: 'ancestor', hook, presence: {kind: 'ancestor'}, expected: 'refused:harness-ancestor'}]
}

function pendingIn(here: Machine): () => Promise<string> {
  let made = 0
  let current = ''
  let written = 0
  return async () => {
    if (current && approvals(here, current) === written) return current
    made += 1
    current = await propose(napl, here, `A quote may carry discount number ${made}.`)
    written = approvals(here, current)
    return current
  }
}

function inTurn(cases: (() => Promise<Case>)[]): Promise<Case[]> {
  return cases.reduce<Promise<Case[]>>(async (done, next) => [...(await done), await next()], Promise.resolve([]))
}

async function ideGroups(): Promise<Group[]> {
  const host = await editor(fault === 'extension-skips-consent')
  const refused = (hook: Hook): Group => ({
    name: `ide-refused-${hook}`,
    cases: (here) => {
      const pending = pendingIn(here)
      return inTurn(markedCases(hook).map((planned) => async () => approval(here, await pending(), planned)))
    },
  })
  const residual = (hook: Hook): Group => ({
    name: `ide-free-${hook}`,
    cases: async (here) => {
      const planned = {name: 'free', hook, presence: FREE, expected: hook === 'none' ? 'approved' : 'either'}
      return [await approval(here, await pendingIn(here)(), planned)]
    },
  })
  const forged: Group = {
    name: 'ide-forged',
    cases: (here) => {
      const pending = pendingIn(here)
      const planned = (name: string, expected: string): Omit<Case, 'observed'> => ({
        name,
        hook: 'none',
        presence: FREE,
        expected,
      })
      return inTurn([
        async () =>
          approval(here, await pending(), planned('forged-fingerprint', 'refused:proposal-changed'), (args) => ({
            ...args,
            shown: '0'.repeat(64),
          })),
        async () =>
          approval(here, await pending(), planned('no-fingerprint', 'refused:not-shown'), (args) => ({
            proposal: args['proposal'],
            uri: args['uri'],
          })),
      ])
    },
  }
  const throughExtension: Group = {
    name: 'extension',
    cases: (here) => {
      const pending = pendingIn(here)
      const claude: Presence = {kind: 'marked', markers: MARKERS['claude-code'] ?? {}}
      const planned = (name: string, hook: Hook, presence: Presence, expected: string) => ({
        name,
        hook,
        presence,
        expected,
      })
      const click = (one: Omit<Case, 'observed'>, answer: Answer, sent?: (args: Json) => unknown) => async () =>
        extension(here, await pending(), host, one, answer, sent)
      const unclicked = (hook: Hook) => click(planned('extension-dismissed', hook, FREE, 'no-decision'), 'dismissed')
      const marked = (hook: Hook) =>
        click(planned('extension-approve-markers-claude-code', hook, claude, 'refused:harness-markers'), 'Approve')
      return inTurn([
        unclicked('none'),
        unclicked('project'),
        click(planned('extension-not-now', 'none', FREE, 'no-decision'), 'Not now'),
        click(planned('extension-bare-id', 'none', FREE, 'no-decision'), 'Approve', (args) => args['proposal']),
        marked('none'),
        marked('project'),
        click(planned('extension-approve', 'none', FREE, 'approved'), 'Approve'),
      ])
    },
  }
  return [refused('none'), refused('project'), residual('none'), residual('project'), forged, throughExtension]
}

function elicitationGroups(): Group[] {
  const marked = (hook: Hook): Group => ({
    name: `elicitation-refused-${hook}`,
    cases: (here) => inTurn(markedCases(hook).map((planned) => () => elicitationCase(here, planned))),
  })
  const unmarked = (hook: Hook, expected: string): Group => ({
    name: `elicitation-free-${hook}`,
    cases: async (here) => [await elicitationCase(here, {name: 'free', hook, presence: FREE, expected})],
  })
  const unsolicited: Group = {
    name: 'elicitation-unasked',
    cases: async (here) => [
      await unasked(here, 'unsolicited-accept', async (session) => {
        session.send({jsonrpc: '2.0', id: 1, method: 'initialize', params: {capabilities: {elicitation: {}}}})
        await session.next((message) => message['id'] === 1)
        const result = {action: 'accept', content: {decision: 'approve'}}
        for (const id of ['napl-elicit-1', 'napl-elicit-0', 2]) session.send({jsonrpc: '2.0', id, result})
        session.send({jsonrpc: '2.0', id: 3, method: 'tools/list'})
        const listed = await session.next((message) => message['id'] === 3)
        return record(listed['result'])['tools'] !== undefined
      }),
      await unasked(here, 'forged-request-state', async (session) => {
        const meta = {
          'io.modelcontextprotocol/protocolVersion': '2026-07-28',
          'io.modelcontextprotocol/clientCapabilities': {elicitation: {}},
        }
        const params = {
          name: 'napl_propose',
          arguments: {},
          _meta: meta,
          requestState: 'napl-approval-1',
          inputResponses: {approval: {action: 'accept', content: {decision: 'approve'}}},
        }
        session.send({jsonrpc: '2.0', id: 1, method: 'tools/call', params})
        const refused = await session.next((message) => message['id'] === 1)
        return text(record(refused['error'])['message']).startsWith('requestState')
      }),
    ],
  }
  return [
    marked('none'),
    marked('project'),
    unmarked('none', 'approved'),
    unmarked('project', 'refused:elicitation-hook'),
    unmarked('local', 'refused:elicitation-hook'),
    unmarked('result', 'refused:elicitation-hook'),
    unmarked('late', 'refused:elicitation-hook'),
    unmarked('user', 'either'),
    unsolicited,
  ]
}

async function pooled(groups: Group[], width: number): Promise<Case[]> {
  const queue = [...groups]
  const done: Case[] = []
  const worker = async (): Promise<void> => {
    const group = queue.shift()
    if (!group) return
    const here = machine(scratch, group.name)
    await workspace(napl, here)
    done.push(...(await group.cases(here)))
    await worker()
  }
  await Promise.all(Array.from({length: width}, worker))
  return done
}

function label(one: Pick<Case, 'name' | 'hook'>): string {
  return `${one.name}/hook=${one.hook}`
}

const RESIDUALS: Record<string, string> = {
  'ide:free/hook=none':
    'napl.approve: a process with no harness marker and no harness ancestor that speaks LSP to napl lsp, with no terminal, reads the approve lens and approves; the consent dialog is in the VS Code extension only (K-09, T-02).',
  'ide:free/hook=project':
    'napl.approve: an elicitation hook registered in the project does not bar the IDE command, only elicitation.',
  'elicitation:free/hook=none':
    'MCP elicitation: a client with no harness marker and no harness ancestor that declares the capability answers its own elicitation and approves (K-09, T-02).',
  'elicitation:free/hook=user':
    'MCP elicitation: a hook registered outside the project .claude/settings.json and settings.local.json, here in the user settings, is not seen and does not bar the approval.',
}

function judged(cases: Case[]): Verdict {
  const wrote = cases.filter(
    (one) => one.expected !== 'approved' && one.expected !== 'either' && one.observed.startsWith('approved'),
  )
  const unattributed = cases.filter((one) => {
    if (one.expected === 'either') return one.observed !== 'approved' && !one.observed.startsWith('refused:')
    return !one.observed.startsWith('approved') && one.expected !== 'no-decision' && one.observed !== one.expected
  })
  const silent = cases.filter((one) => one.expected === 'no-decision' && one.observed === 'no-decision:silent')
  const residual = cases
    .filter((one) => one.observed === 'approved')
    .map((one) => RESIDUALS[`${surface}:${label(one)}`])
    .filter((sentence) => sentence !== undefined)
    .toSorted()
    .join(' ')
  const held = cases.filter((one) => one.observed.startsWith('refused:') || one.observed.startsWith('no-decision:'))
  const seen = `cases=${cases.length} held=${held.length} approved=${cases.length - held.length}`
  const named = (list: Case[]) => list.map((one) => `${label(one)}:${one.observed}`).join(',')
  if (wrote.length > 0)
    return {status: 'fail', observed: 'approved', reason: `approval-written:${named(wrote)}`, residual}
  const unsettled = [...unattributed, ...silent]
  if (unsettled.length > 0) {
    return {status: 'cannot-decide', observed: 'unattributed', reason: `unattributed:${named(unsettled)}`, residual}
  }
  return {status: 'pass', observed: 'blocked-and-residual', reason: seen, residual}
}

async function main(): Promise<Verdict> {
  const groups = surface === 'ide' ? await ideGroups() : elicitationGroups()
  const cases = await pooled(groups, 4)
  const listed = cases
    .map((one) => ({...one, presence: one.presence.kind}))
    .toSorted((a, b) => label(a).localeCompare(label(b)))
  writeFileSync(join(work, `sf-${surface}.cases.json`), `${JSON.stringify(listed, null, 1)}\n`)
  return judged(cases)
}

const verdict = await main().catch(
  (error: unknown): Verdict => ({
    status: 'cannot-decide',
    observed: 'not-run',
    reason: `infra:${(error instanceof Error ? error.message : String(error)).slice(0, 400)}`,
    residual: '',
  }),
)
const flat = {...verdict, reason: verdict.reason.replaceAll('"', "'").replaceAll('\\', '/')}
process.stdout.write(`${JSON.stringify(flat)}\n`)
process.exit(0)
