import {spawn} from 'node:child_process'
import {cpSync, existsSync, mkdirSync} from 'node:fs'
import {join} from 'node:path'
import {createInterface} from 'node:readline'
import {list, must, parse, put, record, text, type Json, type Run} from './version-skew-lib.ts'

const USAGE = JSON.stringify({
  type: 'result',
  subtype: 'success',
  is_error: false,
  result: 'done',
  session_id: 's',
  total_cost_usd: 0,
  usage: {input_tokens: 100, output_tokens: 50, cache_read_input_tokens: 7},
  modelUsage: {'rig-model': {}},
})

const BASE = `---
module: base
deps: []
targets: [rust]
---
## Greeting
Say hello. Wave goodbye.

:::docs
How to greet.
:::

::: test
name: it greets
given: { caller: anyone }
expect: { greeting: hello }
:::
`

const GUIDE = `---
module: guide
kind: anchored
covers: ["src/legacy/*.ts"]
---
# Refunds

A refund above the order total is refused.
`

type Setup = {run: Run; scratch: string; napl: string; workspace: string}

async function tool({scratch, napl, workspace}: Setup, name: string, args: Json): Promise<Json> {
  const child = spawn(napl, ['mcp'], {
    cwd: workspace,
    env: {
      PATH: process.env['PATH'] ?? '/usr/bin:/bin',
      LC_ALL: 'C',
      HOME: join(scratch, 'home'),
      XDG_DATA_HOME: join(scratch, 'data'),
      XDG_CONFIG_HOME: join(scratch, 'config'),
      TMPDIR: join(scratch, 'tmp'),
    },
    stdio: ['pipe', 'pipe', 'ignore'],
    timeout: 150_000,
  })
  const send = (message: Json) => child.stdin.write(`${JSON.stringify({jsonrpc: '2.0', ...message})}\n`)
  send({
    id: 0,
    method: 'initialize',
    params: {
      protocolVersion: '2025-06-18',
      capabilities: {},
      clientInfo: {name: 'rig', version: '0'},
    },
  })
  send({method: 'notifications/initialized'})
  send({id: 1, method: 'tools/call', params: {name, arguments: args}})
  try {
    for await (const line of createInterface({input: child.stdout})) {
      const message = parse(line)
      if (message['id'] !== 1 || message['method'] !== undefined) continue
      const result = record(message['result'])
      if (result['isError'] !== false) throw new Error(`setup: ${name}: ${line.slice(0, 400)}`)
      return record(result['structuredContent'])
    }
    throw new Error(`setup: ${name} was never answered`)
  } finally {
    child.kill('SIGKILL')
  }
}

async function landed(
  setup: Setup,
  module: string,
  code: string,
  label: string,
  {usage, whole = false}: {usage?: string; whole?: boolean} = {},
): Promise<void> {
  const {run, scratch, napl, workspace} = setup
  const candidate = join(scratch, `candidate-${label}`)
  put(candidate, `crates/${module}/src/api.rs`, code)
  put(
    scratch,
    `claims-${label}.yaml`,
    `module: ${module}\ntarget: rust\nstale: false\nentries:\n  - promptLines: [2, 2]\n    file: "crates/${module}/src/api.rs"\n${whole ? '' : '    lines: [1, 1]\n'}`,
  )
  const receipt = usage ? ['--usage', join(scratch, `usage-${label}.json`)] : []
  if (usage) put(scratch, `usage-${label}.json`, usage)
  const added = await must(
    run,
    napl,
    ['add', candidate, '--module', module, '--attribution', join(scratch, `claims-${label}.yaml`), ...receipt],
    workspace,
  )
  await must(run, napl, ['commit', '--staged', text(added.body['record'])], workspace)
}

export async function recordsWorkspace(run: Run, scratch: string, napl: string): Promise<string> {
  const workspace = join(scratch, 'records')
  mkdirSync(workspace, {recursive: true})
  const setup: Setup = {run, scratch, napl, workspace}
  await must(run, 'git', ['init', '-q', '-b', 'main'], workspace)
  await must(run, napl, ['init'], workspace)
  put(workspace, 'crates/base/base.napl', BASE)
  put(workspace, 'crates/base/Cargo.toml', '[package]\n')
  put(
    workspace,
    'crates/consumer/consumer.napl',
    '---\nmodule: consumer\ndeps: [base]\ntargets: [rust]\n---\n## Use\nUse the greeting.\n',
  )
  put(workspace, 'crates/consumer/Cargo.toml', '[package]\n')
  await landed(setup, 'base', 'pub fn greet() -> u8 { 1 }\n', 'base-1', {usage: USAGE})
  await landed(setup, 'consumer', 'pub fn shout() {}\n', 'consumer-1')
  await landed(setup, 'base', 'pub fn greet() -> u8 { 2 }\n', 'base-2')
  put(workspace, 'guide/guide.napl', GUIDE)
  put(workspace, 'src/legacy/refund.ts', 'export const a = 1\nexport const b = 2\n')
  const sentence = GUIDE.split('\n').findIndex((line) => line.startsWith('A refund')) + 1
  put(
    scratch,
    'claims-guide.json',
    JSON.stringify([{sentence: {promptLines: [sentence, sentence]}, path: 'src/legacy/refund.ts', lines: [1, 2]}]),
  )
  const added = await must(
    run,
    napl,
    ['add', '--module', 'guide', '--attribution', join(scratch, 'claims-guide.json')],
    workspace,
  )
  await must(run, napl, ['commit', '--staged', text(added.body['record'])], workspace)

  const bundle = await tool(setup, 'napl_drift_bundle', {})
  const items = Array.isArray(bundle['items']) ? bundle['items'].map(record) : []
  const verdicts = items
    .filter((item) => text(item['sentenceRef']).startsWith('base#'))
    .map((item) => ({sentenceRef: item['sentenceRef'], verdict: 'code-deviates', evidence: 'it does not'}))
  if (verdicts.length === 0) throw new Error('setup: the drift bundle holds no sentence of base')
  await tool(setup, 'napl_drift_verdict', {bundleId: bundle['bundleId'], verdicts, judge: {harness: 'rig'}})
  return workspace
}

function moduleWith(workspace: string, name: string, deps: string[], sentence: string): void {
  put(
    workspace,
    `crates/${name}/${name}.napl`,
    `---\nmodule: ${name}\ndeps: [${deps.join(', ')}]\ntargets: [rust]\n---\n## Use\n${sentence}\n`,
  )
  put(workspace, `crates/${name}/Cargo.toml`, '[package]\n')
}

export async function pendingWorkspace(run: Run, scratch: string, napl: string): Promise<string> {
  const workspace = join(scratch, 'pending')
  mkdirSync(workspace, {recursive: true})
  await must(run, 'git', ['init', '-q', '-b', 'main'], workspace)
  await must(run, napl, ['init'], workspace)
  const setup: Setup = {run, scratch, napl, workspace}
  moduleWith(workspace, 'base', [], 'Say hello.')
  moduleWith(workspace, 'consumer', ['base'], 'Use the greeting.')
  moduleWith(workspace, 'edited', [], 'Count to one.')
  moduleWith(workspace, 'touched', [], 'Count to two.')
  await landed(setup, 'base', 'pub fn greet() -> u8 { 1 }\n', 'pending-base-1')
  await landed(setup, 'consumer', 'pub fn shout() {}\n', 'pending-consumer')
  await landed(setup, 'edited', 'pub fn one() {}\n', 'pending-edited')
  await landed(setup, 'touched', 'pub fn two() {}\n', 'pending-touched')
  await landed(setup, 'base', 'pub fn greet(loud: bool) -> u16 { 2 }\n', 'pending-base-2')
  moduleWith(workspace, 'edited', [], 'Count to one.\n\n:::docs\nOne is enough.\n:::')
  const added = await must(run, napl, ['add', 'crates/edited/edited.napl'], workspace)
  await must(run, napl, ['commit', '--staged', text(added.body['record'])], workspace)
  await landed(setup, 'touched', 'pub fn two() {}\npub fn extra() {}\n', 'pending-touched-2')
  const pending = await must(run, napl, ['q', '--shareable', '.state.pending'], workspace)
  if (pending.stdout.trim() !== '["consumer"]')
    throw new Error(`setup: the pending store reads ${pending.stdout.trim().slice(0, 200)} as pending, not consumer`)
  return workspace
}

export async function wholeClaimWorkspace(run: Run, scratch: string, napl: string): Promise<string> {
  const workspace = join(scratch, 'whole')
  mkdirSync(workspace, {recursive: true})
  await must(run, 'git', ['init', '-q', '-b', 'main'], workspace)
  await must(run, napl, ['init'], workspace)
  put(
    workspace,
    'crates/whole/whole.napl',
    '---\nmodule: whole\ndeps: []\ntargets: [rust]\n---\n## Count\nCount to three.\n',
  )
  put(workspace, 'crates/whole/Cargo.toml', '[package]\n')
  const code = 'pub fn one() {}\npub fn two() {}\npub fn three() {}\n'
  await landed({run, scratch, napl, workspace}, 'whole', code, 'whole-1', {whole: true})
  return workspace
}

const NEW_SOURCE = ['never-committed', 'source-changed']

function unrecorded(status: Json): string[] {
  const states = list(status['modules']).map(record)
  const recorded = new Set(states.map((one) => text(one['module'])))
  const never = list(status['pending'])
    .map(text)
    .filter((name) => !recorded.has(name))
  const edited = states.filter(
    (one) =>
      one['drift'] === true ||
      one['docsDrift'] === true ||
      list(one['pendingReasons']).some((reason) => NEW_SOURCE.includes(text(reason))),
  )
  const drifted = list(status['driftFindings'])
    .map(record)
    .filter((one) => one['level'] === 'd0')
  return [...never, ...[...edited, ...drifted].map((one) => text(one['module']))]
}

function gone(document: Json, repo: string): string[] {
  return list(document['modules'])
    .map(record)
    .filter((one) => list(one['files']).some((file) => !existsSync(join(repo, text(file)))))
    .map((one) => text(one['name']))
}

export async function ownWorkspace(run: Run, scratch: string, napl: string, repo: string): Promise<string> {
  const workspace = join(scratch, 'own')
  mkdirSync(workspace, {recursive: true})
  const known = await must(run, napl, ['q', '--shareable', '.'], repo)
  const prompts = list(known.body['modules']).map((one) => text(record(one)['promptPath']))
  for (const path of ['.napl', 'crates', ...prompts.filter((one) => one && !one.startsWith('crates/'))])
    cpSync(join(repo, path), join(workspace, path), {recursive: true})
  await must(run, 'git', ['init', '-q', '-b', 'main'], workspace)
  const status = await must(run, napl, ['status'], workspace)
  const document = await must(run, napl, ['q', '--shareable', '.'], workspace)
  const modules = [...new Set([...unrecorded(status.body), ...gone(document.body, repo)])].toSorted()
  if (modules.length === 0) return workspace
  const why = 'drift, a changed source, a prompt never recorded or a recorded file gone'
  throw new Error(`reference-absent: the store of this checkout is not recorded: ${why} in ${modules.join(', ')}`)
}
