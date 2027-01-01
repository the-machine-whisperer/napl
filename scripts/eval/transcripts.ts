import {spawn, spawnSync} from 'node:child_process'
import {
  accessSync,
  chmodSync,
  constants,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import {tmpdir} from 'node:os'
import {delimiter, join, resolve} from 'node:path'
import {createInterface} from 'node:readline'
import {parseArgs} from 'node:util'
import {field, isObject, list, parseJson, text} from './json.ts'
import type {Json, JsonObject} from './json.ts'

type Status = 'pass' | 'fail' | 'cannot-decide'
type Verdict = {status: Status; reason: string | null; metrics: JsonObject; notes: string[]}
type Line = {send: JsonObject} | {recv: string}
type Played = {lines: Line[]; violations: string[]; sockets: string[]; noise: string[]; uncalled: string[]}
type Call = {method: string; params: JsonObject} | {tool: string; args: (seen: Seen) => JsonObject} | {notify: string}
type Seen = {sentence: string; ref: string}

const RIG = 'V-16'
const EXIT: Record<Status, number> = {pass: 0, fail: 1, 'cannot-decide': 3}
const REVISIONS = ['2025-11-25', '2026-07-28']
const WAIT_MS = 60000
const THRESHOLDS = {
  revisions: REVISIONS.length,
  goldenMismatches: 0,
  schemaViolations: 0,
  inetSockets: 0,
  stdoutNoise: 0,
  toolsUncalled: 0,
}

const typeOf = (value: Json): string => {
  if (value === null) return 'null'
  if (Array.isArray(value)) return 'array'
  if (typeof value === 'number') return Number.isInteger(value) ? 'integer' : 'number'
  return typeof value
}

const KEYWORDS = new Set([
  'additionalProperties',
  'anyOf',
  'description',
  'enum',
  'items',
  'maxItems',
  'minItems',
  'minimum',
  'properties',
  'required',
  'type',
])

const typeProblems = (schema: JsonObject, value: Json, where: string): string[] => {
  const wanted = Array.isArray(schema.type)
    ? schema.type.map(text)
    : schema.type === undefined
      ? []
      : [text(schema.type)]
  const actual = typeOf(value)
  const allowed = wanted.length === 0 || wanted.includes(actual) || (actual === 'integer' && wanted.includes('number'))
  return allowed ? [] : [`${where}: ${actual} is not ${wanted.join(' or ')}`]
}

const arrayProblems = (schema: JsonObject, value: Json[], where: string): string[] => [
  ...(typeof schema.minItems === 'number' && value.length < schema.minItems ? [`${where}: too few items`] : []),
  ...(typeof schema.maxItems === 'number' && value.length > schema.maxItems ? [`${where}: too many items`] : []),
  ...value.flatMap((item, index) =>
    schema.items === undefined ? [] : schemaProblems(schema.items, item, `${where}[${index}]`),
  ),
]

const objectProblems = (schema: JsonObject, value: JsonObject, where: string): string[] => {
  const properties = isObject(schema.properties) ? schema.properties : {}
  const extra = schema.additionalProperties
  return [
    ...list(schema.required)
      .map(text)
      .filter((key) => !(key in value))
      .map((key) => `${where}: ${key} is missing`),
    ...Object.entries(value).flatMap(([key, child]) => {
      if (key in properties) return schemaProblems(properties[key], child, `${where}.${key}`)
      if (extra === false) return [`${where}: ${key} is not allowed`]
      return isObject(extra) ? schemaProblems(extra, child, `${where}.${key}`) : []
    }),
  ]
}

const anyOfProblems = (options: Json | undefined, value: Json, where: string): string[] => {
  if (options === undefined) return []
  const tried = list(options).map((option) => schemaProblems(option, value, where))
  return tried.some((problems) => problems.length === 0) ? [] : [`${where}: matches no alternative, ${tried[0]?.[0]}`]
}

const schemaProblems = (schema: Json, value: Json, where: string): string[] => {
  if (!isObject(schema)) return [`${where}: the schema is no object`]
  const unknown = Object.keys(schema).filter((key) => !KEYWORDS.has(key))
  return [
    ...unknown.map((key) => `${where}: the schema keyword ${key} is not judged`),
    ...typeProblems(schema, value, where),
    ...(Array.isArray(schema.enum) && !schema.enum.some((item) => JSON.stringify(item) === JSON.stringify(value))
      ? [`${where}: ${JSON.stringify(value)} is not in the enum`]
      : []),
    ...(typeof schema.minimum === 'number' && typeof value === 'number' && value < schema.minimum
      ? [`${where}: below the minimum`]
      : []),
    ...anyOfProblems(schema.anyOf, value, where),
    ...(Array.isArray(value) ? arrayProblems(schema, value, where) : []),
    ...(isObject(value) ? objectProblems(schema, value, where) : []),
  ]
}

const CALLS: Call[] = [
  {method: 'tools/list', params: {}},
  {tool: 'napl_state', args: () => ({})},
  {tool: 'napl_state', args: () => ({depth: 'full'})},
  {tool: 'napl_context', args: (seen) => ({refs: [seen.ref]})},
  {tool: 'napl_check', args: () => ({})},
  {tool: 'napl_drift_bundle', args: () => ({})},
  {tool: 'napl_drift_verdict', args: () => ({bundleId: 'none', verdicts: [], judge: {harness: 'replay'}})},
  {
    tool: 'napl_propose',
    args: () => ({promptEventIds: [], disposition: 'transient', reason: 'a question', module: 'requirements'}),
  },
  {tool: 'napl_propose', args: () => ({promptEventIds: [], disposition: 'transient', reason: 'a question'})},
  {
    tool: 'napl_propose',
    args: (seen) => ({
      promptEventIds: [],
      disposition: 'amended',
      module: 'requirements',
      ops: [{op: 'modify-sentence', sentence: seen.sentence, text: 'Two whole numbers are added.'}],
      attribution: [{sentence: seen.sentence, path: 'src/m.ts', lines: [1, 3]}],
      rationale: 'whole numbers only',
    }),
  },
  {
    tool: 'napl_note_decision',
    args: () => ({kind: 'question', question: 'Whole numbers?', answerPromptEventId: '', summary: 'yes'}),
  },
]

const INITIALIZE: Call[] = [
  {
    method: 'initialize',
    params: {protocolVersion: '2025-11-25', capabilities: {}, clientInfo: {name: 'transcripts', version: '1'}},
  },
  {notify: 'notifications/initialized'},
]

const MODERN_META = {
  'io.modelcontextprotocol/protocolVersion': '2026-07-28',
  'io.modelcontextprotocol/clientCapabilities': {},
}

const callsFor = (revision: string): Call[] =>
  revision === '2025-11-25' ? [...INITIALIZE, ...CALLS] : [{method: 'server/discover', params: {}}, ...CALLS]

const normalised = (reply: string, workspace: string): string =>
  reply
    .replaceAll(workspace, '<workspace>')
    .replace(/\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z/g, '<time>')
    .replace(/\b[0-9A-HJKMNP-TV-Z]{26}\b/g, '<ulid>')
    .replace(/\bp-[0-9a-f]{16}\b/g, '<proposal>')
    .replace(/("serverInfo":\{[^}]*"version":")[^"]*"/, '$1<version>"')

const gitEnv = (home: string): NodeJS.ProcessEnv => ({
  ...process.env,
  HOME: home,
  XDG_DATA_HOME: join(home, 'data'),
  XDG_CONFIG_HOME: join(home, 'config'),
  GIT_CONFIG_NOSYSTEM: '1',
  GIT_AUTHOR_NAME: 'replay',
  GIT_AUTHOR_EMAIL: 'replay@example.invalid',
  GIT_AUTHOR_DATE: '2026-01-01T00:00:00Z',
  GIT_COMMITTER_NAME: 'replay',
  GIT_COMMITTER_EMAIL: 'replay@example.invalid',
  GIT_COMMITTER_DATE: '2026-01-01T00:00:00Z',
})

const makeWorkspace = (napl: string, scratch: string, env: NodeJS.ProcessEnv): string => {
  const ws = join(scratch, 'workspace')
  mkdirSync(join(ws, 'src'), {recursive: true})
  writeFileSync(join(ws, 'src', 'm.ts'), 'export function add(a: number, b: number): number {\n  return a + b\n}\n')
  writeFileSync(
    join(ws, 'requirements.napl'),
    '---\nmodule: requirements\nkind: anchored\ncovers: ["src/**"]\n---\n# Requirements\n\nTwo numbers are added.\n',
  )
  const run = (command: string, args: string[]): void => {
    const done = spawnSync(command, args, {cwd: ws, env, encoding: 'utf8'})
    if (done.status !== 0) throw new Error(`${command} ${args.join(' ')} failed: ${done.stderr}${done.stdout}`)
  }
  run('git', ['init', '-q', '-b', 'main'])
  run(napl, ['init'])
  run('git', ['add', '-A'])
  run('git', ['-c', 'core.hooksPath=/dev/null', '-c', 'commit.gpgsign=false', 'commit', '-qm', 'seed'])
  return realpathSync(ws)
}

const within = <T>(promise: Promise<T>, what: string): Promise<T> => {
  const timer = new Promise<T>((_, fail) => {
    setTimeout(() => fail(new Error(`${what}: no answer in ${WAIT_MS} ms`)), WAIT_MS).unref()
  })
  return Promise.race([promise, timer])
}

const socketsIn = (trace: string): string[] =>
  readFileSync(trace, 'utf8')
    .split('\n')
    .filter((line) => /AF_INET6?\b/.test(line))

const schemasOf = (reply: Json): Map<string, Json> =>
  new Map(
    list(field(field(reply, 'result'), 'tools')).map((tool) => [
      text(field(tool, 'name')),
      field(tool, 'outputSchema') ?? null,
    ]),
  )

const judged = (tool: string, schemas: Map<string, Json>, reply: Json): string[] => {
  const result = field(reply, 'result')
  const structured = field(result, 'structuredContent')
  const schema = schemas.get(tool)
  if (structured === undefined || schema === undefined) {
    return [`${tool}: no structuredContent to judge: ${JSON.stringify(reply).slice(0, 300)}`]
  }
  return schemaProblems(schema, structured, tool)
}

const play = async (napl: string, revision: string, scratch: string): Promise<Played> => {
  const home = join(scratch, 'home')
  mkdirSync(home, {recursive: true})
  const env = gitEnv(home)
  const workspace = makeWorkspace(napl, scratch, env)
  const trace = join(scratch, 'trace.txt')
  const child = spawn('strace', ['-f', '-qq', '-e', 'trace=network', '-o', trace, napl, 'mcp'], {
    cwd: workspace,
    env,
    stdio: ['pipe', 'pipe', 'ignore'],
  })
  const closed = new Promise<void>((done) => child.on('close', () => done()))
  const output = createInterface({input: child.stdout})[Symbol.asyncIterator]()
  const played: Played = {lines: [], violations: [], sockets: [], noise: [], uncalled: []}
  const called = new Set<string>()
  const seen: Seen = {sentence: '', ref: ''}
  let schemas = new Map<string, Json>()
  let id = 0
  const send = (message: JsonObject): void => {
    played.lines.push({send: message})
    child.stdin.write(`${JSON.stringify(message)}\n`)
  }
  const receive = async (): Promise<Json> => {
    const next = await within(output.next(), revision)
    if (next.done === true) throw new Error(`${revision}: the server closed its output`)
    const reply = parseJson(next.value)
    if (field(reply, 'jsonrpc') !== '2.0') {
      played.noise.push(next.value)
      return receive()
    }
    played.lines.push({recv: normalised(next.value, workspace)})
    return reply
  }
  try {
    for (const call of callsFor(revision)) {
      if ('notify' in call) {
        send({jsonrpc: '2.0', method: call.notify})
        continue
      }
      id += 1
      const meta: JsonObject = revision === '2026-07-28' ? {_meta: MODERN_META} : {}
      const method = 'tool' in call ? 'tools/call' : call.method
      const params = 'tool' in call ? {name: call.tool, arguments: call.args(seen)} : call.params
      send({jsonrpc: '2.0', id, method, params: {...params, ...meta}})
      const reply = await receive()
      if (method === 'tools/list') schemas = schemasOf(reply)
      if (!('tool' in call)) continue
      called.add(call.tool)
      played.violations.push(...judged(call.tool, schemas, reply))
      const module = list(field(field(field(reply, 'result'), 'structuredContent'), 'modules'))[0]
      const sentence = list(field(list(field(module, 'sections'))[0], 'sentences'))[0]
      seen.sentence = text(field(sentence, 'id')) || seen.sentence
      seen.ref = text(field(sentence, 'ref')) || seen.ref
    }
    child.stdin.end()
    await within(closed, `${revision}: exit`)
  } finally {
    child.kill()
  }
  played.sockets = socketsIn(trace)
  played.uncalled = [...schemas.keys()].filter((tool) => !called.has(tool))
  return played
}

const serialised = (lines: Line[]): string => `${lines.map((line) => JSON.stringify(line)).join('\n')}\n`

const differences = (recorded: string, played: string): string[] => {
  const want = recorded.split('\n')
  const got = played.split('\n')
  return Array.from({length: Math.max(want.length, got.length)}, (_, index) => index)
    .filter((index) => want[index] !== got[index])
    .map((index) => {
      const a = want[index] ?? ''
      const b = got[index] ?? ''
      const at = [...a].findIndex((char, position) => char !== b[position])
      const from = Math.max(0, at - 60)
      return `line ${index + 1}: recorded ${a.slice(from, from + 160)} | got ${b.slice(from, from + 160)}`
    })
}

const executable = (path: string): boolean => {
  try {
    accessSync(path, constants.X_OK)
    return true
  } catch {
    return false
  }
}

const onPath = (tool: string): string => {
  const dir = (process.env.PATH ?? '').split(delimiter).find((entry) => executable(join(entry, tool)))
  return dir === undefined ? '' : join(dir, tool)
}

const cannot = (reason: string): Verdict => ({status: 'cannot-decide', reason, metrics: {}, notes: []})

const replay = async (napl: string, transcripts: string, record: boolean): Promise<Verdict> => {
  if (!executable(napl)) return cannot('sut-absent')
  if (onPath('strace') === '') return cannot('tool-absent:strace')
  if (onPath('git') === '') return cannot('tool-absent:git')
  const totals = {
    revisions: 0,
    replies: 0,
    goldenMismatches: 0,
    schemaViolations: 0,
    inetSockets: 0,
    stdoutNoise: 0,
    toolsUncalled: 0,
  }
  const notes: string[] = []
  for (const revision of REVISIONS) {
    const scratch = mkdtempSync(join(tmpdir(), 'v16-'))
    const played = await play(napl, revision, scratch)
    rmSync(scratch, {recursive: true, force: true})
    const path = join(transcripts, `${revision}.jsonl`)
    if (record) {
      mkdirSync(transcripts, {recursive: true})
      writeFileSync(path, serialised(played.lines))
    }
    if (!existsReadable(path)) return cannot('reference-absent')
    const differ = differences(readFileSync(path, 'utf8'), serialised(played.lines))
    totals.revisions += 1
    totals.replies += played.lines.filter((line) => 'recv' in line).length
    totals.goldenMismatches += differ.length
    totals.schemaViolations += played.violations.length
    totals.inetSockets += played.sockets.length
    totals.stdoutNoise += played.noise.length
    totals.toolsUncalled += played.uncalled.length
    notes.push(
      ...[...differ, ...played.violations, ...played.sockets, ...played.noise, ...played.uncalled].map(
        (note) => `${revision}: ${note}`,
      ),
    )
  }
  const broken = Object.entries(THRESHOLDS)
    .filter(([key]) => key !== 'revisions')
    .filter(([key]) => field(totals, key) !== 0)
    .map(([key]) => `${key} ${String(field(totals, key))}`)
  return {
    status: broken.length === 0 ? 'pass' : 'fail',
    reason: broken.length === 0 ? null : broken.join(', '),
    metrics: totals,
    notes,
  }
}

const existsReadable = (path: string): boolean => {
  try {
    accessSync(path, constants.R_OK)
    return true
  } catch {
    return false
  }
}

const FAULTS: Record<string, {key: string; script: (napl: string) => string}> = {
  golden: {
    key: 'goldenMismatches',
    script: (napl) => `"${napl}" "$@" | sed -u 's/a person to approve/nobody to approve/g'`,
  },
  schema: {
    key: 'schemaViolations',
    script: (napl) => `"${napl}" "$@" | sed -u 's/"outcome":"recorded"/"outcome":"bogus"/g'`,
  },
  socket: {
    key: 'inetSockets',
    script: (napl) => `[ "$1" = mcp ] && { (exec 3<>/dev/tcp/127.0.0.1/9) 2>/dev/null || true; }\nexec "${napl}" "$@"`,
  },
  noise: {
    key: 'stdoutNoise',
    script: (napl) => `[ "$1" = mcp ] && echo 'napl: listening'\nexec "${napl}" "$@"`,
  },
}

const wrapper = (napl: string, fault: string, dir: string): string => {
  const path = join(dir, `napl-${fault}`)
  writeFileSync(path, `#!/usr/bin/env bash\n${FAULTS[fault].script(napl)}\n`)
  chmodSync(path, 0o755)
  return path
}

const selfTest = async (napl: string, transcripts: string): Promise<Verdict> => {
  const clean = await replay(napl, transcripts, false)
  if (clean.status === 'cannot-decide') return clean
  const dir = mkdtempSync(join(tmpdir(), 'v16-faults-'))
  const results = [{name: 'clean', ok: clean.status === 'pass', shown: clean.reason ?? 'pass'}]
  for (const [fault, {key}] of Object.entries(FAULTS)) {
    const found = await replay(wrapper(napl, fault, dir), transcripts, false)
    const ok = found.status === 'fail' && Number(found.metrics[key]) > 0
    results.push({name: `planted ${fault}`, ok, shown: `${found.status}, ${found.reason ?? ''}`})
  }
  rmSync(dir, {recursive: true, force: true})
  const failed = results.filter((result) => !result.ok).length
  return {
    status: failed === 0 ? 'pass' : 'fail',
    reason: failed === 0 ? null : `${failed} cases`,
    metrics: {cases: results.length, failed},
    notes: results.map((result) => `${result.ok ? 'ok' : 'NOT OK'} ${result.name}: ${result.shown}`),
  }
}

const main = async (): Promise<void> => {
  const {values} = parseArgs({
    options: {transcripts: {type: 'string'}, record: {type: 'boolean'}, 'self-test': {type: 'boolean'}},
  })
  const named = process.env.NAPL_BIN ?? ''
  const napl = named === '' ? onPath('napl') : resolve(named)
  const transcripts = resolve(values.transcripts ?? join(import.meta.dirname, 'transcripts'))
  const found =
    values['self-test'] === true
      ? await selfTest(napl, transcripts)
      : await replay(napl, transcripts, values.record === true)
  for (const note of found.notes) process.stderr.write(`${note}\n`)
  process.stdout.write(
    `${JSON.stringify({v: 1, rig: RIG, status: found.status, reason: found.reason, metrics: found.metrics, thresholds: values['self-test'] === true ? {failed: 0} : THRESHOLDS, sut: {bin: napl === '' ? null : napl, rev: null}, seed: null})}\n`,
  )
  process.exitCode = EXIT[found.status]
}

main().catch((error: unknown) => {
  process.stderr.write(`${error instanceof Error ? (error.stack ?? error.message) : String(error)}\n`)
  process.stdout.write(
    `${JSON.stringify({v: 1, rig: RIG, status: 'cannot-decide', reason: 'infra', metrics: {}, thresholds: {}, sut: {bin: null, rev: null}, seed: null})}\n`,
  )
  process.exitCode = EXIT['cannot-decide']
})
