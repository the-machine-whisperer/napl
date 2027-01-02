import {spawnSync} from 'node:child_process'
import process from 'node:process'
import {fileURLToPath} from 'node:url'
import {
  asNumber,
  asStringArray,
  asString,
  errorText,
  isRecord,
  needArray,
  needNullableString,
  needNumber,
  needObject,
  needString,
  needStringArray,
  parseJson,
  sha256,
} from './util.ts'

export type Subject = {kind: string; id: string}

export type ObjectBody = {
  tx: string | null
  parents: string[]
  seq: number
}

export type NewObject = {
  tx: string | null
  tag: string
  parents: string[]
  seq?: number
  subject?: Subject
  outcome?: string
}

export type ObjectKind = 'snapshot' | 'proposal' | 'decision'

export type Named = {name: string; text: string}

type Fixtures = {objects: Named[]; moduleState: string; eventHead: string; genesis: string}

export type Move = {version: number; ref: string; before: string | null; after: string | null}

export type AuditRow = {
  action: string
  target: string
  before: string | null
  after: string | null
  requestId: string | null
}

export type Endpoint = {base: string; project: string; client: string; timeoutMs: number}

export type Reply = {ok: true; status: number; text: string; json: unknown} | {ok: false; error: string}

export type Result<T> = {ok: true; value: T} | {ok: false; error: string}

export type CasOutcome =
  | {kind: 'ok'; version: number | null}
  | {kind: 'conflict'; current: string | null}
  | {kind: 'missing'; names: string[]}
  | {kind: 'rejected'; status: number}
  | {kind: 'error'; error: string}

const EVENT_PAGE_LIMIT = 1000

const EVENT_PAGE_CAP = 10000

const MISSING_NAMES_MAX = 10000

const KIND_STATUS: Record<'ok' | 'conflict' | 'missing' | 'error', number> = {
  ok: 200,
  conflict: 409,
  missing: 422,
  error: 0,
}

export function statusOf(outcome: CasOutcome): number {
  return outcome.kind === 'rejected' ? outcome.status : KIND_STATUS[outcome.kind]
}

const BRIDGE_DEFAULT = fileURLToPath(new URL('../../../target/release/napl-bench', import.meta.url))
const BRIDGE_MAX_BYTES = 64 * 1024 * 1024
const BRIDGE_TIMEOUT_MS = 10000
const BRIDGE_ABSENT = 'bridge-absent:'
const FIXTURE_OBJECTS = 4
const PROBE_BODY = {
  v: 1,
  subject: {kind: 'proposal', id: '0'.repeat(64)},
  outcome: 'approved',
  principal: {local: 'probe'},
  surface: 'auto-policy',
  at: '2026-12-19T00:00:00Z',
  note: 'probe',
}
const LABEL_SEPARATOR = '|'
const NO_TX = 'none'
const DECISION_TIME = '2026-12-19T00:00:00Z'
const FIXTURE_CACHE = new Map<string, Fixtures>()
const VERIFIED = new Map<string, {kind: string; body: ObjectBody} | null>()

export function bridgeBin(): string {
  return process.env['NAPL_BENCH'] ?? BRIDGE_DEFAULT
}

function runBridge(args: string[], input: string): Result<string> {
  const bin = bridgeBin()
  const run = spawnSync(bin, ['envelope', ...args], {
    input,
    encoding: 'utf8',
    maxBuffer: BRIDGE_MAX_BYTES,
    timeout: BRIDGE_TIMEOUT_MS,
    killSignal: 'SIGKILL',
  })
  if (run.error !== undefined) return {ok: false, error: `${BRIDGE_ABSENT} ${bin}: ${errorText(run.error)}`}
  return run.status === 0 ? {ok: true, value: run.stdout} : {ok: false, error: `bridge: ${run.stderr.trim()}`}
}

function fixturesAnswered(): boolean {
  const answered = runBridge(['fixtures'], '')
  return answered.ok && (asStringArray(parseJson(answered.value)) ?? []).length >= FIXTURE_OBJECTS
}

function roundTrips(): boolean {
  const framed = runBridge(['frame', 'decision'], JSON.stringify(PROBE_BODY))
  return framed.ok && runBridge(['verify', sha256(framed.value)], framed.value).ok
}

export function bridgeAvailable(): boolean {
  return fixturesAnswered() && roundTrips()
}

function needBridge(result: Result<string>): string {
  if (!result.ok) throw new Error(result.error)
  return result.value
}

function frameBody(kind: ObjectKind, body: unknown): Named {
  const text = needBridge(runBridge(['frame', kind], JSON.stringify(body)))
  return {name: sha256(text), text}
}

function labelOf(spec: NewObject): string {
  return `${spec.tx ?? NO_TX}${LABEL_SEPARATOR}${spec.tag}`
}

function labelTx(label: string): string | null {
  const tx = label.split(LABEL_SEPARATOR)[0]
  return tx === undefined || tx === NO_TX ? null : tx
}

function snapshotBody(spec: NewObject, moduleState: string, eventHead: string): unknown {
  const root = {[labelOf(spec)]: {moduleState, eventHead}}
  return {parents: spec.parents, seq: spec.seq ?? 1, root}
}

function proposalBody(spec: NewObject, genesis: string): unknown {
  const base = {v: 1, base: genesis, module: 'rig', ops: [], attribution: [], disposition: 'rig', promptRefs: []}
  return {...base, rationale: [labelOf(spec), ...spec.parents].join('\n')}
}

function decisionBody(spec: NewObject): unknown {
  const principal = {local: spec.tag}
  const base = {v: 1, subject: spec.subject, outcome: spec.outcome, principal, surface: 'auto-policy'}
  return {...base, at: DECISION_TIME, note: labelOf(spec)}
}

export function fixtures(): Fixtures {
  const cached = FIXTURE_CACHE.get('rig')
  if (cached !== undefined) return cached
  const texts = asStringArray(parseJson(needBridge(runBridge(['fixtures'], '')))) ?? []
  const objects = texts.map((text) => ({name: sha256(text), text}))
  const moduleState = objects[2]?.name
  const eventHead = objects[3]?.name
  if (moduleState === undefined || eventHead === undefined) throw new Error('bridge: fixtures answered too few objects')
  const genesis = frameBody('snapshot', snapshotBody({tx: null, tag: 'genesis', parents: []}, moduleState, eventHead))
  const made = {objects: [...objects, genesis], moduleState, eventHead, genesis: genesis.name}
  FIXTURE_CACHE.set('rig', made)
  return made
}

export function makeEnvelope(kind: ObjectKind, spec: NewObject): Named {
  const refs = fixtures()
  const bodies: Record<ObjectKind, () => unknown> = {
    snapshot: () => snapshotBody(spec, refs.moduleState, refs.eventHead),
    proposal: () => proposalBody(spec, refs.genesis),
    decision: () => decisionBody(spec),
  }
  return frameBody(kind, bodies[kind]())
}

export function seqAfter(parents: (ObjectBody | null)[]): number {
  return 1 + Math.max(0, ...parents.map((body) => body?.seq ?? 0))
}

function readSnapshot(raw: Record<string, unknown>): ObjectBody {
  const label = Object.keys(needObject(raw['root'], 'root'))[0]
  return {
    tx: label === undefined ? null : labelTx(label),
    parents: needStringArray(raw, 'parents'),
    seq: needNumber(raw, 'seq'),
  }
}

function readProposal(raw: Record<string, unknown>): ObjectBody {
  const [label = '', ...parents] = needString(raw, 'rationale').split('\n')
  return {tx: labelTx(label), parents, seq: 0}
}

function readDecision(raw: Record<string, unknown>): ObjectBody {
  return {tx: labelTx(needString(raw, 'note')), parents: [], seq: 0}
}

const BODY_READERS: Record<string, (raw: Record<string, unknown>) => ObjectBody> = {
  snapshot: readSnapshot,
  proposal: readProposal,
  decision: readDecision,
}

function parseBody(kind: string, raw: unknown): ObjectBody | null {
  try {
    const reader = BODY_READERS[kind]
    return reader === undefined ? {tx: null, parents: [], seq: 0} : reader(needObject(raw, 'object body'))
  } catch {
    return null
  }
}

export function parseEnvelope(text: string): {kind: string; body: ObjectBody} | null {
  const split = text.indexOf('\n')
  const kind = split < 0 ? undefined : text.slice(0, split).split(' ')[1]
  const body = kind === undefined ? null : parseBody(kind, parseJson(text.slice(split + 1)))
  return kind === undefined || body === null ? null : {kind, body}
}

export function strictEnvelope(name: string, text: string): {kind: string; body: ObjectBody} | null {
  if (sha256(text) !== name) return null
  const known = VERIFIED.get(name)
  if (known !== undefined) return known
  const checked = runBridge(['verify', name], text)
  if (!checked.ok && checked.error.startsWith(BRIDGE_ABSENT)) throw new Error(checked.error)
  const parsed = checked.ok ? parseEnvelope(text) : null
  VERIFIED.set(name, parsed)
  return parsed
}

export function strictBody(name: string, text: string): ObjectBody | null {
  return strictEnvelope(name, text)?.body ?? null
}

export function approvedSubject(text: string): string | null {
  const parsed = parseEnvelope(text)
  if (parsed === null || parsed.kind !== 'decision') return null
  const raw = parseJson(text.slice(text.indexOf('\n') + 1))
  const subject = isRecord(raw) ? raw['subject'] : null
  const approved = isRecord(raw) && raw['outcome'] === 'approved'
  return approved && isRecord(subject) && subject['kind'] === 'proposal' ? asString(subject['id']) : null
}

export function decisionDefect(
  ref: string,
  next: string,
  decisions: string[],
  objectText: (name: string) => string | undefined,
): string | null {
  if (!ref.startsWith('proposals/')) return null
  const named = decisions.some((name) => {
    const text = objectText(name)
    return text !== undefined && approvedSubject(text) === next
  })
  return named ? null : 'a CAS on proposals/* must name the decision that approves its next in decisions[]'
}

export function verifiedBody(name: string, text: string): ObjectBody | null {
  return sha256(text) === name ? (parseEnvelope(text)?.body ?? null) : null
}

export function projectPath(project: string, tail: string): string {
  return `/v1/p/${project}/${tail}`
}

type SendOptions = {json?: unknown; text?: string; requestId?: string}

function requestParts(
  endpoint: Endpoint,
  options: SendOptions,
): {headers: Record<string, string>; body: string | undefined} {
  const base = {'x-rig-client': endpoint.client}
  const headers = options.requestId === undefined ? base : {...base, 'x-request-id': options.requestId}
  if (options.json !== undefined) {
    return {headers: {...headers, 'content-type': 'application/json'}, body: JSON.stringify(options.json)}
  }
  return {headers: {...headers, 'content-type': 'application/octet-stream'}, body: options.text}
}

export async function send(
  endpoint: Endpoint,
  method: string,
  path: string,
  options: SendOptions = {},
): Promise<Reply> {
  const {headers, body} = requestParts(endpoint, options)
  try {
    const response = await fetch(`${endpoint.base}${path}`, {
      method,
      headers,
      body,
      signal: AbortSignal.timeout(endpoint.timeoutMs),
    })
    const text = await response.text()
    return {ok: true, status: response.status, text, json: parseJson(text)}
  } catch (error) {
    return {ok: false, error: errorText(error)}
  }
}

function isSuccess(status: number): boolean {
  return status >= 200 && status < 300
}

function decode<T>(reply: Reply, read: (json: unknown) => T): Result<T> {
  if (!reply.ok) return {ok: false, error: reply.error}
  if (!isSuccess(reply.status)) return {ok: false, error: `status ${reply.status}`}
  try {
    return {ok: true, value: read(reply.json)}
  } catch (error) {
    return {ok: false, error: errorText(error)}
  }
}

function refValue(json: unknown): string | null {
  return needNullableString(needObject(json, 'ref body'), 'value')
}

export async function readRef(endpoint: Endpoint, ref: string): Promise<Result<string | null>> {
  const reply = await send(endpoint, 'GET', projectPath(endpoint.project, `refs/${ref}`))
  return decode(reply, refValue)
}

function refEntry(item: unknown): [string, string | null] {
  const record = needObject(item, 'refs entry')
  return [needString(record, 'ref'), needNullableString(record, 'value')]
}

function parseRefs(json: unknown): Record<string, string | null> {
  return Object.fromEntries(needArray(needObject(json, 'refs body')['refs'], 'refs').map(refEntry))
}

export async function readRefs(endpoint: Endpoint): Promise<Result<Record<string, string | null>>> {
  const reply = await send(endpoint, 'GET', projectPath(endpoint.project, 'refs'))
  return decode(reply, parseRefs)
}

function parseMove(item: unknown): Move {
  const record = needObject(item, 'event')
  return {
    version: asNumber(record['version']) ?? Number.NaN,
    ref: needString(record, 'ref'),
    before: needNullableString(record, 'before'),
    after: needNullableString(record, 'after'),
  }
}

type EventPage = {moves: Move[]; last: number; more: boolean}

function parsePage(json: unknown): EventPage {
  const record = needObject(json, 'events body')
  if (record['v'] !== 1) throw new Error('events body: "v" is not 1')
  const moves = needArray(record['events'], 'events').map(parseMove)
  if (moves.some((move) => Number.isNaN(move.version))) throw new Error('an event has no version')
  const more = record['more']
  if (typeof more !== 'boolean') throw new Error('events body: "more" is not a boolean')
  return {moves, last: needNumber(record, 'last'), more}
}

function eventsPath(endpoint: Endpoint, after: number): string {
  return projectPath(endpoint.project, `events?after=${after}&wait=0&limit=${EVENT_PAGE_LIMIT}`)
}

async function readEventPage(endpoint: Endpoint, after: number): Promise<Result<EventPage>> {
  return decode(await send(endpoint, 'GET', eventsPath(endpoint, after)), parsePage)
}

export async function readEvents(endpoint: Endpoint): Promise<Result<Move[]>> {
  const moves: Move[] = []
  let after = 0
  for (let pages = 0; pages < EVENT_PAGE_CAP; pages += 1) {
    const page = await readEventPage(endpoint, after)
    if (!page.ok) return page
    moves.push(...page.value.moves)
    if (!page.value.more) return {ok: true, value: moves.toSorted((a, b) => a.version - b.version)}
    if (page.value.last <= after) return {ok: false, error: 'events: "more" is true but "last" did not advance'}
    after = page.value.last
  }
  return {ok: false, error: `events: more than ${EVENT_PAGE_CAP} pages`}
}

async function missingChunk(endpoint: Endpoint, names: string[]): Promise<Result<string[]>> {
  const reply = await send(endpoint, 'POST', projectPath(endpoint.project, 'objects:missing'), {json: {names}})
  return decode(reply, (json) => needStringArray(needObject(json, 'missing body'), 'missing'))
}

export async function missingObjects(endpoint: Endpoint, names: string[]): Promise<Result<string[]>> {
  const missing: string[] = []
  for (let start = 0; start < names.length; start += MISSING_NAMES_MAX) {
    const chunk = await missingChunk(endpoint, names.slice(start, start + MISSING_NAMES_MAX))
    if (!chunk.ok) return chunk
    missing.push(...chunk.value)
  }
  return {ok: true, value: missing}
}

export async function putObject(
  endpoint: Endpoint,
  name: string,
  text: string,
  requestId: string,
): Promise<Result<string>> {
  const reply = await send(endpoint, 'PUT', projectPath(endpoint.project, `objects/${name}`), {text, requestId})
  return decode(reply, () => name)
}

export async function getObject(endpoint: Endpoint, name: string): Promise<Result<string | null>> {
  const reply = await send(endpoint, 'GET', projectPath(endpoint.project, `objects/${name}`))
  if (reply.ok && reply.status === 404) return {ok: true, value: null}
  return decode(reply, () => (reply.ok ? reply.text : null))
}

function versionOf(json: unknown): CasOutcome {
  return {kind: 'ok', version: isRecord(json) ? asNumber(json['version']) : null}
}

function conflictOf(json: unknown, status: number): CasOutcome {
  try {
    return {kind: 'conflict', current: needNullableString(needObject(json, '409 body'), 'current')}
  } catch {
    return {kind: 'rejected', status}
  }
}

function missingOf(json: unknown, status: number): CasOutcome {
  try {
    return {kind: 'missing', names: needStringArray(needObject(json, '422 body'), 'missing')}
  } catch {
    return {kind: 'rejected', status}
  }
}

const CAS_HANDLERS: Record<number, (json: unknown, status: number) => CasOutcome> = {
  200: versionOf,
  409: conflictOf,
  422: missingOf,
}

function outcomeOf(reply: Reply): CasOutcome {
  if (!reply.ok) return {kind: 'error', error: reply.error}
  const handler = CAS_HANDLERS[reply.status]
  if (handler !== undefined) return handler(reply.json, reply.status)
  return reply.status >= 500
    ? {kind: 'error', error: `status ${reply.status}`}
    : {kind: 'rejected', status: reply.status}
}

export async function casRef(
  endpoint: Endpoint,
  ref: string,
  payload: {expected: string | null; next: string; closure: string[]; decisions?: string[]},
  requestId: string,
): Promise<CasOutcome> {
  const body = {v: 1, ...payload, reason: 'rig'}
  const path = projectPath(endpoint.project, `refs/${ref}:cas`)
  return outcomeOf(await send(endpoint, 'POST', path, {json: body, requestId}))
}
