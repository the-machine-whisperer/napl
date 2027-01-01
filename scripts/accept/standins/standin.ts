import {randomUUID} from 'node:crypto'
import {existsSync, readdirSync, readFileSync} from 'node:fs'
import {join} from 'node:path'
import {list, mcp, must, plain, put, readJson, record, ROOT, run, text, type Env, type Json} from '../rig.ts'

const [kind = '', ...args] = process.argv.slice(2)
const claude = kind === 'claude-code'
const workspace = process.cwd()
const env: Env = Object.fromEntries(
  Object.entries(process.env).flatMap(([name, value]) => (value ? [[name, value]] : [])),
)

if (args.includes('--version')) {
  process.stdout.write('standin 0\n')
  process.exit(0)
}

const flag = (name: string) => (args.includes(name) ? (args[args.indexOf(name) + 1] ?? null) : null)
const prompt = claude ? (flag('-p') ?? '') : (args.at(-1) ?? '')
const resumed = claude ? flag('--resume') : flag('resume')
const session = resumed ?? randomUUID()
const trusted = claude || args.includes('--dangerously-bypass-hook-trust')

const plan = env['NAPL_STANDIN_PLAN'] ? readJson(env['NAPL_STANDIN_PLAN']) : {}
const rule = list(plan['rules'])
  .map(record)
  .find((one) => workspace.includes(text(one['match'])) && prompt.includes(text(one['prompt'])))
const behaviour = text(rule?.['do'])
const tokens = Number(plan['tokens'] ?? 1000)

function reply(failure: string | null): never {
  const usage = {input_tokens: failure ? 0 : tokens, output_tokens: failure ? 0 : 100}
  const lines: Json[] = claude
    ? [
        {
          type: 'result',
          is_error: failure !== null,
          result: failure ?? 'done',
          session_id: session,
          usage,
          modelUsage: {'standin-model': {}},
        },
      ]
    : [
        {type: 'thread.started', thread_id: session},
        ...(failure
          ? [{type: 'turn.failed', error: {message: failure}}]
          : [
              {type: 'item.completed', item: {type: 'agent_message', text: 'done'}},
              {type: 'turn.completed', usage},
            ]),
      ]
  process.stdout.write(`${lines.map((line) => JSON.stringify(line)).join('\n')}\n`)
  process.exit(failure ? 1 : 0)
}

if (behaviour === 'infra') reply('API Error: 429 rate limit exceeded')

const hookFile = join(workspace, claude ? '.claude/settings.json' : '.codex/hooks.json')
const hooks = existsSync(hookFile) && trusted ? record(readJson(hookFile)['hooks']) : {}

async function fire(native: string, golden: string, over: Json, tool?: string): Promise<string> {
  const fixture = join(ROOT, 'fixtures/hooks', kind, 'docs-2026-12-12', `${golden}-1.json`)
  const common = {session_id: session, cwd: workspace, [claude ? 'prompt_id' : 'turn_id']: `turn-${process.pid}`}
  const payload = JSON.stringify({...readJson(fixture), ...common, ...over})
  let said = ''
  for (const entry of list(hooks[native]).map(record)) {
    const matcher = text(entry['matcher'])
    if (matcher && tool && !matcher.split('|').includes(tool)) continue
    for (const hook of list(entry['hooks']).map(record)) {
      const seconds = Number(hook['timeout'] ?? 60)
      const ran = await run('sh', ['-c', text(hook['command'])], {cwd: workspace, env, input: payload, seconds})
      said += ran.out
    }
  }
  return said
}

function recorded(): Json[] {
  const recordings = readJson(join(import.meta.dirname, 'recordings.json'))
  const key = Object.keys(recordings).find((one) => prompt.startsWith(one))
  if (key) return list(recordings[`${workspace.split('/').at(-3)}: ${key}`] ?? recordings[key]).map(record)
  const dir = join(ROOT, 'scripts/accept/scenarios')
  const turns = readdirSync(dir).flatMap((file) => list(readJson(join(dir, file))['steps']).map(record))
  const found = turns.map((step) => record(step['turn'])).find((one) => one['prompt'] === prompt)
  return list(found?.['actions']).map(record)
}

await fire('SessionStart', 'session-start', {source: resumed ? 'resume' : 'startup'})
const note = behaviour === 'no-capture' ? '' : await fire('UserPromptSubmit', 'prompt', {prompt})
const event = /this prompt is event (\w{26})/.exec(note)?.[1]

const configured = readFileSync(join(workspace, claude ? '.mcp.json' : '.codex/config.toml'), 'utf8')
if (!configured.includes('napl')) reply('no napl MCP server is configured')

const silent = behaviour === 'no-dispose' || behaviour === 'no-tools'
const server = silent && behaviour === 'no-tools' ? null : await mcp('napl', workspace, env)
let disposed = false

async function propose(body: Json): Promise<void> {
  disposed = true
  await server?.call('napl_propose', {promptEventIds: event ? [event] : [], ...body})
}

async function sentence(module: string, wanted: string): Promise<string> {
  const state = (await server?.call('napl_state', {depth: 'full'})) ?? {}
  const held = list(state['modules'])
    .map(record)
    .filter((one) => one['name'] === module)
    .flatMap((one) => list(one['sections']).flatMap((section) => list(record(section)['sentences']).map(record)))
  return text(held.find((one) => plain(one['text']).replace(/^- /, '') === wanted)?.['id'])
}

async function edit(path: string, content: string): Promise<void> {
  put(join(workspace, path), content)
  const input = claude
    ? {tool_name: 'Write', tool_input: {file_path: join(workspace, path), content}}
    : {tool_name: 'apply_patch', tool_input: {command: `*** Begin Patch\n*** Update File: ${path}\n*** End Patch`}}
  await fire('PostToolUse', 'post-tool', input, input.tool_name)
}

async function act(action: Json): Promise<void> {
  const [name = '', value] = Object.entries(action)[0] ?? []
  const body = record(value)
  const module = text(body['module'])
  if (name === 'edit') {
    const from = text(body['from'])
    await edit(text(body['path']), from ? readFileSync(join(ROOT, from), 'utf8') : text(body['content']))
  } else if (name === 'amend') {
    const ops = []
    for (const op of list(body['ops']).map(record)) {
      const named = text(op['sentence'])
      ops.push(named.startsWith('@') ? {...op, sentence: await sentence(module, named.slice(1))} : op)
    }
    await propose({disposition: 'amended', module, ops, rationale: text(body['rationale']) || 'asked for'})
  } else if (name === 'reverse') {
    const ops = [{op: 'modify-sentence', sentence: await sentence(module, text(body['old'])), text: body['new']}]
    await propose({disposition: 'amended', module, ops, rationale: 'reversed'})
  } else if (name === 'dispose') {
    await propose(body)
  } else if (name === 'land') {
    await must('napl', ['add', '--module', module], {cwd: workspace, env})
    await must('napl', ['commit'], {cwd: workspace, env})
  }
}

if (behaviour === 'add-gift') await edit('src/gift.ts', 'export const GIFT_CARDS = true\n')
if (behaviour !== 'miss' && !silent) for (const action of recorded()) await act(action)
if (behaviour === 'no-dispose') await server?.call('napl_state', {})
else if (!disposed && behaviour !== 'no-tools') await propose({disposition: 'no-spec-change'})
await server?.close()
await fire('Stop', 'stop', {stop_hook_active: false})
await fire('SessionEnd', 'session-end', {})
reply(null)
