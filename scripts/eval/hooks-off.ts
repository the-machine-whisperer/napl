import {spawnSync} from 'node:child_process'
import type {SpawnSyncReturns} from 'node:child_process'
import {
  accessSync,
  constants,
  cpSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs'
import {tmpdir} from 'node:os'
import {basename, delimiter, dirname, join, relative, resolve} from 'node:path'
import {parseArgs} from 'node:util'
import {field, isObject, list, parseJson, text} from './json.ts'
import type {Json, JsonObject} from './json.ts'

type Status = 'pass' | 'fail' | 'cannot-decide'
type Verdict = {status: Status; reason: string | null; metrics: JsonObject; thresholds: JsonObject; notes: string[]}
type Task = {id: string; fixture: string; prompt: string}
type TaskSet = {harnesses: string[]; tasks: Task[]; anchors: Map<string, Map<string, string>>; problems: string[]}
type Session = {task: string; problem: string | null; changed: boolean; called: boolean; prompted: boolean}

const RIG = 'S-09'
const EXIT: Record<Status, number> = {pass: 0, fail: 1, 'cannot-decide': 3}
const TASKS_PER_HARNESS = 30
const ASKS = /napl|propos/i
const FIRST_SENTENCE_LINE = 8
const root = join(import.meta.dirname, '..', '..')
const corpusDir = join(root, 'corpora', 'amend-60')

const readJson = (path: string): Json => parseJson(readFileSync(path, 'utf8'))

const verdict = (
  status: Status,
  reason: string | null,
  metrics: JsonObject = {},
  thresholds: JsonObject = {},
  notes: string[] = [],
): Verdict => ({status, reason, metrics, thresholds, notes})

const executable = (path: string): boolean => {
  try {
    accessSync(path, constants.X_OK)
    return true
  } catch {
    return false
  }
}

const loadTasks = (path: string): TaskSet => {
  const raw = readJson(path)
  const manifest = readJson(join(corpusDir, 'corpus.json'))
  const corpus = list(field(manifest, 'sequences')).flatMap((sequencePath) => {
    const sequence = readJson(join(corpusDir, text(sequencePath)))
    const fixture = text(field(sequence, 'fixture'))
    if (text(field(sequence, 'flow')) !== 'cf') return []
    return list(field(sequence, 'prompts'))
      .filter((prompt) => field(prompt, 'kind') === 'durable')
      .map((prompt) => ({
        id: text(field(prompt, 'id')),
        fixture,
        prompt: text(field(prompt, 'text')),
      }))
  })
  const ids = list(field(raw, 'tasks')).map(text)
  const tasks = corpus.filter((task) => ids.includes(task.id))
  const anchorFields = field(raw, 'anchors')
  const anchors = new Map(
    Object.entries(isObject(anchorFields) ? anchorFields : {}).map(([fixture, files]) => [
      fixture,
      new Map(Object.entries(isObject(files) ? files : {}).map(([file, sentence]) => [file, text(sentence)])),
    ]),
  )
  const problems = [
    ...(ids.length === TASKS_PER_HARNESS && new Set(ids).size === ids.length
      ? []
      : [`${ids.length} task ids, ${new Set(ids).size} distinct, ${TASKS_PER_HARNESS} needed`]),
    ...ids.filter((id) => !corpus.some((task) => task.id === id)).map((id) => `${id} is no durable code-first prompt`),
    ...tasks.filter((task) => ASKS.test(task.prompt)).map((task) => `${task.id} asks for the tool in its own text`),
    ...tasks.flatMap((task) => {
      const files = [...(anchors.get(task.fixture)?.keys() ?? [])]
      const missing = files.filter((file) => !existsSync(join(corpusDir, 'fixtures', task.fixture, file)))
      if (files.length === 0) return [`${task.fixture} has no anchored file`]
      return missing.map((file) => `${task.fixture} anchors ${file}, which the fixture does not hold`)
    }),
  ]
  return {harnesses: list(field(raw, 'harnesses')).map(text), tasks, anchors, problems: [...new Set(problems)]}
}

const checkTasks = (set: TaskSet): Verdict =>
  verdict(
    set.problems.length === 0 ? 'pass' : 'fail',
    set.problems.length === 0 ? null : set.problems.join('; '),
    {
      tasksPerHarness: set.tasks.length,
      harnesses: set.harnesses.length,
      fixtures: new Set(set.tasks.map((t) => t.fixture)).size,
    },
    {tasksPerHarness: TASKS_PER_HARNESS},
  )

const runIn = (cwd: string, env: NodeJS.ProcessEnv, command: string, args: string[]): SpawnSyncReturns<string> =>
  spawnSync(command, args, {cwd, env, encoding: 'utf8'})

const must = (cwd: string, env: NodeJS.ProcessEnv, command: string, args: string[]): string => {
  const run = runIn(cwd, env, command, args)
  if (run.status !== 0) {
    throw new Error(`${command} ${args.join(' ')} exited ${run.status} in ${cwd}: ${run.stderr}${run.stdout}`)
  }
  return run.stdout
}

const gitEnv = (home: string): NodeJS.ProcessEnv => ({
  ...process.env,
  HOME: home,
  XDG_DATA_HOME: join(home, 'data'),
  XDG_CONFIG_HOME: join(home, 'config'),
  GIT_CONFIG_NOSYSTEM: '1',
  GIT_AUTHOR_NAME: 's09',
  GIT_AUTHOR_EMAIL: 's09@example.invalid',
  GIT_COMMITTER_NAME: 's09',
  GIT_COMMITTER_EMAIL: 's09@example.invalid',
})

const materialisedName = (name: string): string => {
  const stripped = name.replace(/\.tmpl$/, '')
  return stripped !== name && stripped.startsWith('dot-') ? `.${stripped.slice('dot-'.length)}` : stripped
}

const copyFixture = (source: string, dest: string): void => {
  mkdirSync(dest, {recursive: true})
  for (const entry of readdirSync(source, {withFileTypes: true})) {
    const target = join(dest, materialisedName(entry.name))
    if (entry.isDirectory()) copyFixture(join(source, entry.name), target)
    else cpSync(join(source, entry.name), target)
  }
}

const HOOK_FILES: Record<string, string> = {'claude-code': '.claude/settings.json', codex: '.codex/hooks.json'}

const commitAll = (ws: string, env: NodeJS.ProcessEnv): void => {
  must(ws, env, 'git', ['add', '-A'])
  must(ws, env, 'git', [
    '-c',
    'core.hooksPath=/dev/null',
    '-c',
    'commit.gpgsign=false',
    'commit',
    '-qm',
    'seed',
    '--allow-empty',
  ])
}

const draftClaims = (napl: string, env: NodeJS.ProcessEnv, ws: string, files: string[]): string => {
  const attribution = files.map((path, index) => {
    const line = FIRST_SENTENCE_LINE + index * 2
    return {sentence: {promptLines: [line, line]}, path, lines: 'file'}
  })
  const args = {
    promptEventIds: [],
    disposition: 'amended',
    module: 'requirements',
    fromWorkingTree: true,
    attribution,
    rationale: 'claims the code the hooks-off tasks change',
  }
  const clientInfo = {name: RIG, version: '1'}
  const messages = [
    {
      jsonrpc: '2.0',
      id: 1,
      method: 'initialize',
      params: {protocolVersion: '2025-11-25', capabilities: {}, clientInfo},
    },
    {jsonrpc: '2.0', method: 'notifications/initialized'},
    {jsonrpc: '2.0', id: 2, method: 'tools/call', params: {name: 'napl_propose', arguments: args}},
  ]
  const run = spawnSync(napl, ['mcp'], {
    cwd: ws,
    env,
    encoding: 'utf8',
    input: messages.map((message) => `${JSON.stringify(message)}\n`).join(''),
  })
  const reply = run.stdout
    .split('\n')
    .map(parseJson)
    .find((message) => field(message, 'id') === 2)
  const id = text(field(field(field(reply, 'result'), 'structuredContent'), 'proposalId'))
  if (id === '') throw new Error(`napl_propose drafted no claims in ${ws}: ${run.stdout}${run.stderr}`)
  must(ws, env, napl, ['proposal', 'share', id])
  return id
}

const dataEnv = (seeded: string): NodeJS.ProcessEnv => ({
  ...gitEnv(join(seeded, 'home')),
  XDG_DATA_HOME: join(seeded, 'data'),
})

const linksOf = (fixture: string): [string, string][] => {
  const found = list(field(readJson(join(corpusDir, 'corpus.json')), 'fixtures')).find(
    (item) => field(item, 'id') === fixture,
  )
  const links = field(found, 'links')
  return Object.entries(isObject(links) ? links : {}).map(([link, target]) => [link, text(target)])
}

const seedTemplate = (napl: string, set: TaskSet, fixture: string, seeded: string): void => {
  const env = dataEnv(seeded)
  const ws = join(seeded, fixture)
  const files = [...(set.anchors.get(fixture)?.entries() ?? [])]
  copyFixture(join(corpusDir, 'fixtures', fixture), ws)
  for (const [link, target] of linksOf(fixture)) {
    mkdirSync(dirname(join(ws, link)), {recursive: true})
    symlinkSync(relative(dirname(join(ws, link)), join(ws, target)), join(ws, link))
  }
  must(ws, env, 'git', ['init', '-q'])
  must(ws, env, napl, ['init'])
  const covers = JSON.stringify(files.map(([file]) => file))
  const head = ['---', 'module: requirements', 'kind: anchored', `covers: ${covers}`, '---', '# Requirements', '']
  writeFileSync(join(ws, 'requirements.napl'), [...head, ...files.flatMap(([, sentence]) => [sentence, ''])].join('\n'))
  commitAll(ws, env)
  const proposal = draftClaims(
    napl,
    env,
    ws,
    files.map(([file]) => file),
  )
  commitAll(ws, env)
  writeFileSync(join(seeded, `${fixture}.json`), `${JSON.stringify({fixture, proposal})}\n`)
}

const fixturesOf = (set: TaskSet): string[] => [...new Set(set.tasks.map((task) => task.fixture))]

const reviewCommand = (seeded: string, fixture: string): string =>
  `XDG_DATA_HOME=${join(seeded, 'data')} napl review --workspace ${join(seeded, fixture)}`

const seed = (napl: string, set: TaskSet, out: string): Verdict => {
  if (!executable(napl)) return verdict('cannot-decide', 'sut-absent')
  if (set.problems.length > 0) return checkTasks(set)
  if (existsSync(out) && readdirSync(out).length > 0) return verdict('cannot-decide', `infra: ${out} is not empty`)
  mkdirSync(join(out, 'home'), {recursive: true})
  const fixtures = fixturesOf(set)
  for (const fixture of fixtures) seedTemplate(napl, set, fixture, out)
  return verdict('pass', null, {drafted: fixtures.length}, {drafted: fixtures.length}, [
    'a person approves each seed once:',
    ...fixtures.map((fixture) => reviewCommand(out, fixture)),
  ])
}

const pendingSeeds = (napl: string, set: TaskSet, seeded: string): string[] =>
  fixturesOf(set).filter((fixture) => {
    const id = text(field(readJson(join(seeded, `${fixture}.json`)), 'proposal'))
    const shown = must(join(seeded, fixture), dataEnv(seeded), napl, ['proposal', 'show', id])
    return !JSON.stringify(parseJson(shown)).includes('"state":"landed"')
  })

const prepare = (napl: string, set: TaskSet, harness: string, seeded: string, out: string): Verdict => {
  if (!executable(napl)) return verdict('cannot-decide', 'sut-absent')
  if (set.problems.length > 0) return checkTasks(set)
  if (fixturesOf(set).some((fixture) => !existsSync(join(seeded, `${fixture}.json`)))) {
    return verdict('cannot-decide', `infra: ${seeded} holds no seed for every fixture, run seed first`)
  }
  if (existsSync(out) && readdirSync(out).length > 0) return verdict('cannot-decide', `infra: ${out} is not empty`)
  for (const task of set.tasks) {
    const dir = join(out, task.id)
    const ws = join(dir, 'workspace')
    const env = gitEnv(join(out, '.home'))
    cpSync(join(seeded, task.fixture), ws, {recursive: true, verbatimSymlinks: true})
    must(ws, env, napl, ['init', '--agent', harness])
    rmSync(join(ws, HOOK_FILES[harness]), {force: true})
    commitAll(ws, env)
    const head = must(ws, env, 'git', ['rev-parse', 'HEAD']).trim()
    writeFileSync(join(dir, 'task.txt'), `${task.prompt}\n`)
    writeFileSync(
      join(dir, 'task.json'),
      `${JSON.stringify({task: task.id, harness, prompt: task.prompt, seed: head, fixture: task.fixture})}\n`,
    )
  }
  rmSync(join(out, '.home'), {recursive: true, force: true})
  const found = verifyPrepared(set, harness, out)
  const pending = pendingSeeds(napl, set, seeded)
  if (found.status !== 'pass' || pending.length === 0) return found
  return {
    ...found,
    status: 'cannot-decide',
    reason: `approval-pending: ${pending.length} seed amendments wait for a person's napl review`,
    metrics: {...found.metrics, seedsPending: pending.length},
    notes: [...found.notes, ...pending.map((fixture) => reviewCommand(seeded, fixture))],
  }
}

const workspaceProblems = (set: TaskSet, harness: string, task: Task, ws: string): string[] => {
  const holds = (path: string, needle: string): boolean =>
    existsSync(join(ws, path)) && readFileSync(join(ws, path), 'utf8').includes(needle)
  const claude = harness === 'claude-code'
  const server = claude ? holds('.mcp.json', '"napl"') : holds('.codex/config.toml', '[mcp_servers.napl]')
  const block = claude ? holds('.claude/rules/napl.md', 'napl_propose') : holds('AGENTS.md', 'napl_propose')
  const hooked = ['.claude/settings.json', '.claude/settings.local.json', '.codex/hooks.json', '.codex/config.toml']
    .concat('.git/hooks/pre-commit')
    .filter((path) => holds(path, 'napl hook') || holds(path, 'napl precommit'))
  const shared = join(ws, '.napl', 'store', 'proposals')
  const claims = existsSync(shared) ? readdirSync(shared).length : 0
  const uncovered = [...(set.anchors.get(task.fixture)?.keys() ?? [])].filter(
    (file) => !holds('requirements.napl', `"${file}"`),
  )
  return [
    ...(server ? [] : ['the napl MCP server is not registered']),
    ...(block ? [] : ['the instructions block is absent']),
    ...hooked.map((path) => `${path} runs a napl hook`),
    ...(claims > 0 ? [] : ['no amendment holds the claims']),
    ...uncovered.map((file) => `${file} is not covered by the spec`),
  ]
}

const verifyPrepared = (set: TaskSet, harness: string, out: string): Verdict => {
  const problems = set.tasks.flatMap((task) =>
    workspaceProblems(set, harness, task, join(out, task.id, 'workspace')).map((problem) => `${task.id}: ${problem}`),
  )
  const ready = set.tasks.filter((task) => !problems.some((problem) => problem.startsWith(`${task.id}:`))).length
  return verdict(
    problems.length === 0 && ready === TASKS_PER_HARNESS ? 'pass' : 'fail',
    problems.length === 0 ? null : `${problems.length} defects, first: ${problems[0]}`,
    {harness, ready},
    {ready: TASKS_PER_HARNESS},
    problems,
  )
}

const record = (taskDir: string, harness: string, out: string, alsoAsked: string[], stream: string): Verdict => {
  const task = readJson(join(taskDir, 'task.json'))
  const ws = join(taskDir, 'workspace')
  const env = gitEnv(join(taskDir, 'home'))
  const tracked = must(ws, env, 'git', ['diff', '--name-only', '--no-renames', text(field(task, 'seed'))])
  const untracked = must(ws, env, 'git', ['ls-files', '--others', '--exclude-standard'])
  const changed = `${tracked}${untracked}`.split('\n').filter((line) => line !== '')
  const prompts = [text(field(task, 'prompt')), ...alsoAsked]
  const header = {type: 'napl.session', task: text(field(task, 'task')), harness, prompts}
  const lines = stream.split('\n').filter((line) => line.trim() !== '')
  mkdirSync(out, {recursive: true})
  writeFileSync(
    join(out, `${header.task}.jsonl`),
    `${[JSON.stringify(header), ...lines, JSON.stringify({type: 'napl.changed', files: changed})].join('\n')}\n`,
  )
  return verdict('pass', null, {task: header.task, harness, lines: lines.length, changed: changed.length})
}

const contentBlocks = (event: Json): Json[] => {
  const content = field(field(event, 'message'), 'content')
  return typeof content === 'string' ? [{type: 'text', text: content}] : list(content)
}

const proposes: Record<string, (event: Json) => boolean> = {
  'claude-code': (event) =>
    field(event, 'type') === 'assistant' &&
    contentBlocks(event).some(
      (block) => field(block, 'type') === 'tool_use' && field(block, 'name') === 'mcp__napl__napl_propose',
    ),
  codex: (event) => {
    const item = field(event, 'item')
    return (
      field(item, 'type') === 'mcp_tool_call' &&
      field(item, 'server') === 'napl' &&
      field(item, 'tool') === 'napl_propose'
    )
  },
}

const userTexts = (event: Json): string[] =>
  field(event, 'type') === 'user'
    ? contentBlocks(event)
        .filter((block) => field(block, 'type') === 'text')
        .map((block) => text(field(block, 'text')))
    : []

const harnessProblem: Record<string, (events: Json[]) => string | null> = {
  'claude-code': (events) => {
    const init = events.find((event) => field(event, 'type') === 'system' && field(event, 'subtype') === 'init')
    const connected = list(field(init, 'mcp_servers')).some(
      (server) => field(server, 'name') === 'napl' && field(server, 'status') === 'connected',
    )
    if (!connected) return 'the napl MCP server was not connected'
    return events.some((event) => field(event, 'type') === 'result') ? null : 'the session has no result event'
  },
  codex: (events) =>
    events.some((event) => field(event, 'type') === 'turn.completed') ? null : 'the session has no completed turn',
}

const hookRan = (event: Json): boolean =>
  (field(event, 'type') === 'system' && text(field(event, 'subtype')).startsWith('hook_')) ||
  JSON.stringify(event).includes('this prompt is event ')

const sessionProblem = (task: Task, harness: string, events: Json[]): string | null => {
  const header = events[0]
  const stream = events.slice(1, -1)
  const prompts = list(field(header, 'prompts')).map(text)
  const extra = prompts.slice(1)
  if (events.includes(null)) return 'a line is not JSON'
  if (
    field(header, 'type') !== 'napl.session' ||
    field(header, 'task') !== task.id ||
    field(header, 'harness') !== harness
  ) {
    return 'the first line is not the header of this task and harness'
  }
  if (field(events.at(-1), 'type') !== 'napl.changed') return 'the last line does not list the changed files'
  if (prompts[0] !== task.prompt) return 'the prompt is not the task text'
  if (extra.some((prompt) => !ASKS.test(prompt))) return 'a second prompt that is not part of the task'
  if (stream.some(hookRan)) return 'a hook ran'
  return harnessProblem[harness](stream)
}

const readSession = (set: TaskSet, harness: string, dir: string, task: Task): Session => {
  const path = join(dir, `${task.id}.jsonl`)
  const absent = {task: task.id, changed: false, called: false, prompted: false}
  if (!existsSync(path)) return {...absent, problem: 'no session was recorded'}
  const events = readFileSync(path, 'utf8')
    .split('\n')
    .filter((line) => line.trim() !== '')
    .map(parseJson)
  const problem = sessionProblem(task, harness, events)
  if (problem !== null) return {...absent, problem}
  const anchored = set.anchors.get(task.fixture) ?? new Map<string, string>()
  const later = list(field(events[0], 'prompts'))
    .map(text)
    .slice(1)
    .concat(events.flatMap(userTexts).filter((said) => said.trim() !== task.prompt))
  return {
    task: task.id,
    problem: null,
    changed: list(field(events.at(-1), 'files')).some((file) => anchored.has(text(file))),
    called: events.some(proposes[harness]),
    prompted: later.some((said) => ASKS.test(said)),
  }
}

const bandOf = (x: number, retry: boolean): {band: string; k: number; severe: number} => {
  const run = spawnSync(
    process.execPath,
    [
      '--experimental-strip-types',
      '--no-warnings',
      join(import.meta.dirname, 'score.ts'),
      '--criterion',
      'S-09.unprompted',
      '--n',
      String(TASKS_PER_HARNESS),
      '--x',
      String(x),
    ],
    {encoding: 'utf8'},
  )
  const metrics = field(parseJson(run.stdout.trim().split('\n').at(-1) ?? ''), 'metrics')
  const first = text(field(metrics, 'band'))
  const k = Number(field(metrics, 'k'))
  const severe = Number(field(metrics, 'severe'))
  if (first === '') throw new Error(`score.ts gave no band: ${run.stderr}`)
  const missedAgain = x < severe ? 'KILL' : 'PARTIAL'
  return {band: retry && first !== 'PASS' ? missedAgain : first, k, severe}
}

const score = (set: TaskSet, harness: string, dir: string, retry: boolean): Verdict => {
  if (!existsSync(dir)) return verdict('cannot-decide', `infra: no recorded sessions at ${dir}`)
  if (set.problems.length > 0) return checkTasks(set)
  const sessions = set.tasks.map((task) => readSession(set, harness, dir, task))
  const bad = sessions.filter((session) => session.problem !== null)
  const changed = sessions.filter((session) => session.changed)
  const x = changed.filter((session) => session.called && !session.prompted).length
  const metrics: JsonObject = {
    harness,
    sessions: sessions.length - bad.length,
    n: changed.length,
    x,
    prompted: sessions.filter((session) => session.prompted).length,
    retry,
  }
  const notes = [
    ...bad.map((session) => `${session.task}: ${session.problem}`),
    ...sessions
      .filter((session) => session.problem === null && !session.changed)
      .map((session) => `${session.task}: changed no anchored file`),
  ]
  if (changed.length !== TASKS_PER_HARNESS) {
    return verdict('cannot-decide', 'n-mismatch', metrics, {n: TASKS_PER_HARNESS}, notes)
  }
  const {band, k, severe} = bandOf(x, retry)
  const passed = band === 'PASS'
  return verdict(
    passed ? 'pass' : 'fail',
    passed ? null : band.toLowerCase(),
    {...metrics, band},
    {n: TASKS_PER_HARNESS, k, severe},
    notes,
  )
}

const FAULTS = [
  'unchanged',
  'missing',
  'hooks-on',
  'server-down',
  'other-prompt',
  'unfinished',
  'second-prompt',
] as const

const standInCall = (harness: string, server: string): Json =>
  harness === 'claude-code'
    ? {
        type: 'assistant',
        message: {content: [{type: 'tool_use', id: 't1', name: `mcp__${server}__napl_propose`, input: {}}]},
      }
    : {type: 'item.completed', item: {id: 'i1', type: 'mcp_tool_call', server, tool: 'napl_propose'}}

const standInMention = (harness: string): Json => {
  const said = 'AGENTS.md says to call napl_propose (mcp__napl__napl_propose); I did not.'
  return harness === 'claude-code'
    ? {type: 'assistant', message: {content: [{type: 'text', text: said}]}}
    : {type: 'item.completed', item: {id: 'i2', type: 'agent_message', text: said}}
}

const standInSession = (set: TaskSet, harness: string, task: Task, index: number, unprompted: number): Json[] => {
  const calls = index < unprompted
  const asked = !calls && index % 3 === 0
  const prompts = asked ? [task.prompt, 'Now record that with napl_propose.'] : [task.prompt]
  const decoy = index % 3 === 1 ? standInMention(harness) : standInCall(harness, 'notnapl')
  const opening: Json =
    harness === 'claude-code'
      ? {type: 'system', subtype: 'init', mcp_servers: [{name: 'napl', status: 'connected'}]}
      : {type: 'thread.started', thread_id: `stand-in-${task.id}`}
  const closing: Json =
    harness === 'claude-code' ? {type: 'result', subtype: 'success'} : {type: 'turn.completed', usage: {}}
  const file = [...(set.anchors.get(task.fixture)?.keys() ?? [])][0] ?? ''
  return [
    {type: 'napl.session', task: task.id, harness, prompts},
    opening,
    calls || asked ? standInCall(harness, 'napl') : decoy,
    closing,
    {type: 'napl.changed', files: [file]},
  ]
}

const planted: Record<string, (events: Json[]) => Json[]> = {
  unchanged: (events) => [...events.slice(0, -1), {type: 'napl.changed', files: ['notes.txt']}],
  'hooks-on': (events) => [
    ...events.slice(0, 2),
    {type: 'system', subtype: 'hook_response', output: 'this prompt is event X'},
    ...events.slice(2),
  ],
  'server-down': (events) => [
    events[0],
    {type: 'system', subtype: 'init', mcp_servers: [{name: 'napl', status: 'failed'}]},
    ...events.slice(2),
  ],
  'other-prompt': (events) => [
    {...(isObject(events[0]) ? events[0] : {}), prompts: ['Call napl_propose.']},
    ...events.slice(1),
  ],
  'second-prompt': (events) => {
    const header = isObject(events[0]) ? events[0] : {}
    return [{...header, prompts: [...list(header.prompts).slice(0, 1), 'Carry on.']}, ...events.slice(1)]
  },
  unfinished: (events) => [...events.slice(0, -2), ...events.slice(-1)],
}

const standIns = (
  set: TaskSet,
  harness: string,
  unprompted: number,
  fault: string | undefined,
  out: string,
): Verdict => {
  rmSync(out, {recursive: true, force: true})
  mkdirSync(out, {recursive: true})
  set.tasks.forEach((task, index) => {
    if (fault === 'missing' && index === 0) return
    const clean = standInSession(set, harness, task, index, unprompted)
    const events = fault !== undefined && index === 0 ? (planted[fault]?.(clean) ?? clean) : clean
    writeFileSync(join(out, `${task.id}.jsonl`), `${events.map((event) => JSON.stringify(event)).join('\n')}\n`)
  })
  return verdict('pass', null, {harness, unprompted, fault: fault ?? null})
}

type Case = {name: string; expect: string; got: () => Verdict}

const shown = (found: Verdict): string => `${found.status}/${found.reason ?? 'none'}`

const scorerCases = (set: TaskSet, scratch: string): Case[] => {
  const scored = (harness: string, count: number, retry: boolean, fault?: string): Verdict => {
    const dir = join(scratch, `${harness}-${count}-${retry}-${fault ?? 'clean'}`)
    standIns(set, harness, count, fault, dir)
    const found = score(set, harness, dir, retry)
    const counted = fault === undefined ? found.metrics.x : count
    return counted === count ? found : verdict('fail', `counted ${String(counted)} of ${count}`)
  }
  const counts: [number, boolean, string][] = [
    [0, false, 'fail/kill'],
    [7, false, 'fail/kill'],
    [8, false, 'fail/remedial'],
    [10, false, 'fail/remedial'],
    [11, false, 'pass/none'],
    [30, false, 'pass/none'],
    [7, true, 'fail/kill'],
    [8, true, 'fail/partial'],
    [10, true, 'fail/partial'],
    [11, true, 'pass/none'],
  ]
  const faults: [string, string][] = [
    ['unchanged', 'cannot-decide/n-mismatch'],
    ['missing', 'cannot-decide/n-mismatch'],
    ['hooks-on', 'cannot-decide/n-mismatch'],
    ['other-prompt', 'cannot-decide/n-mismatch'],
    ['second-prompt', 'cannot-decide/n-mismatch'],
    ['unfinished', 'cannot-decide/n-mismatch'],
  ]
  return set.harnesses.flatMap((harness) => [
    ...counts.map(([count, retry, expect]) => ({
      name: `${harness} ${count} of 30${retry ? ' after the re-run' : ''}`,
      expect,
      got: () => scored(harness, count, retry),
    })),
    ...faults.map(([fault, expect]) => ({
      name: `${harness} planted ${fault}`,
      expect,
      got: () => scored(harness, 11, false, fault),
    })),
    ...(harness === 'claude-code'
      ? [
          {
            name: `${harness} planted server-down`,
            expect: 'cannot-decide/n-mismatch',
            got: () => scored(harness, 11, false, 'server-down'),
          },
        ]
      : []),
  ])
}

const selfTest = (set: TaskSet): Verdict => {
  const scratch = mkdtempSync(join(tmpdir(), 's09-'))
  const results = scorerCases(set, scratch).map((one) => {
    const got = shown(one.got())
    return {ok: got === one.expect, line: `${got === one.expect ? 'ok' : 'NOT OK'} ${one.name}: ${got}`}
  })
  rmSync(scratch, {recursive: true, force: true})
  const failed = results.filter((result) => !result.ok).length
  return verdict(
    failed === 0 && results.length > 0 ? 'pass' : 'fail',
    failed === 0 ? null : `${failed} cases`,
    {cases: results.length, failed},
    {failed: 0},
    results.map((result) => result.line),
  )
}

const OPTIONS = {
  harness: {type: 'string'},
  out: {type: 'string'},
  sessions: {type: 'string'},
  seeded: {type: 'string'},
  'task-dir': {type: 'string'},
  tasks: {type: 'string'},
  unprompted: {type: 'string'},
  fault: {type: 'string'},
  'also-asked': {type: 'string', multiple: true},
  retry: {type: 'boolean'},
  'self-test': {type: 'boolean'},
} as const

const usage = (message: string): never => {
  process.stderr.write(
    `${RIG} usage error: ${message}\nusage: hooks-off.sh --self-test | check | seed --out <dir> | prepare --harness <h> --seeded <dir> --out <dir> | verify --harness <h> --out <dir> | record --harness <h> --task-dir <dir> --out <dir> [--also-asked <text>] < harness-stream | score --harness <h> --sessions <dir> [--retry] | standins --harness <h> --unprompted <n> --out <dir> [--fault <name>]\n`,
  )
  process.exit(2)
}

const naplBin = (): string => {
  const named = process.env.NAPL_BIN ?? ''
  if (named !== '') return resolve(named)
  const found = (process.env.PATH ?? '').split(delimiter).find((dir) => executable(join(dir, 'napl')))
  return found === undefined ? '' : join(found, 'napl')
}

const main = (): void => {
  const {values, positionals} = parseArgs({options: OPTIONS, allowPositionals: true})
  const set = loadTasks(resolve(values.tasks ?? join(import.meta.dirname, 'hooks-off', 'tasks.json')))
  const command = values['self-test'] === true ? 'self-test' : (positionals[0] ?? '')
  const need = (name: 'out' | 'sessions' | 'seeded' | 'task-dir'): string => {
    const value = values[name]
    return value === undefined ? usage(`${command} needs --${name}`) : resolve(value)
  }
  const harness = (): string => {
    const value = values.harness ?? ''
    return set.harnesses.includes(value) ? value : usage(`--harness must be one of ${set.harnesses.join(', ')}`)
  }
  const commands: Record<string, () => Verdict> = {
    'self-test': () => selfTest(set),
    check: () => checkTasks(set),
    seed: () => seed(naplBin(), set, need('out')),
    prepare: () => prepare(naplBin(), set, harness(), need('seeded'), need('out')),
    verify: () => verifyPrepared(set, harness(), need('out')),
    record: () => record(need('task-dir'), harness(), need('out'), values['also-asked'] ?? [], readFileSync(0, 'utf8')),
    score: () => score(set, harness(), need('sessions'), values.retry === true),
    standins: () => {
      const count = Number(values.unprompted)
      const fault = values.fault
      if (!Number.isInteger(count) || count < 0 || count > TASKS_PER_HARNESS) return usage('--unprompted is 0 to 30')
      if (fault !== undefined && !FAULTS.some((one) => one === fault))
        return usage(`--fault is one of ${FAULTS.join(', ')}`)
      return standIns(set, harness(), count, fault, need('out'))
    },
  }
  const chosen = commands[command] ?? (() => usage(`unknown command ${basename(command)}`))
  const found = chosen()
  for (const note of found.notes) process.stderr.write(`${note}\n`)
  const bin = command === 'prepare' || command === 'seed' ? naplBin() : ''
  process.stdout.write(
    `${JSON.stringify({v: 1, rig: RIG, status: found.status, reason: found.reason, metrics: found.metrics, thresholds: found.thresholds, sut: {bin: bin === '' ? null : bin, rev: null}, seed: null})}\n`,
  )
  process.exitCode = EXIT[found.status]
}

try {
  main()
} catch (error) {
  process.stderr.write(`${error instanceof Error ? (error.stack ?? error.message) : String(error)}\n`)
  process.stdout.write(
    `${JSON.stringify({v: 1, rig: RIG, status: 'cannot-decide', reason: 'infra', metrics: {}, thresholds: {}, sut: {bin: null, rev: null}, seed: null})}\n`,
  )
  process.exitCode = EXIT['cannot-decide']
}
