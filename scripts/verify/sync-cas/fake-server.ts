import {appendFileSync, existsSync, mkdirSync, readdirSync, readFileSync} from 'node:fs'
import {createServer, type IncomingMessage, type ServerResponse} from 'node:http'
import {join} from 'node:path'
import process from 'node:process'
import {LOSSY_KINDS, type LossyKind} from './kinds.ts'
import {
  asNumber,
  asString,
  errorText,
  makeRng,
  needNullableString,
  needObject,
  needString,
  needStringArray,
  parseJson,
  sleep,
  walkAncestors,
  writeAtomic,
} from './util.ts'
import {
  approvedSubject,
  decisionDefect,
  makeEnvelope,
  parseEnvelope,
  seqAfter,
  strictEnvelope,
  type AuditRow,
  type Move,
  type ObjectBody,
} from './wire.ts'

type RefState = {value: string | null; version: number}

type ProjectState = {
  refs: Map<string, RefState>
  moves: Move[]
  audit: AuditRow[]
  objects: Map<string, string>
  approved: Set<string>
  version: number
}

type Db = {
  dir: string
  projects: Map<string, ProjectState>
  down: boolean
  epoch: number
  commits: number
}

type Config = {kind: LossyKind | null; port: number; dir: string; procMs: number}

type CasRequest = {expected: string | null; next: string; closure: string[]; decisions: string[]}

type JournalRecord = {
  t: 'cas' | 'audit'
  project: string
  ref: string
  before: string | null
  after: string | null
  requestId: string | null
  audit: boolean
}

type Decision = {status: number; body: unknown} | {after: string}

type Req = {
  db: Db
  config: Config
  request: IncomingMessage
  response: ServerResponse
  random: () => number
  url: URL
  requestId: string | null
}

type Params = {project: string; name: string}

type Handler = (req: Req, params: Params) => Promise<void> | void

const HEX = /^[0-9a-f]{64}$/
const ACK_EARLY_PERSIST_MS = 150
const EMPTY_REF: RefState = {value: null, version: 0}
const ENVELOPE_INVALID = {
  v: 1,
  contractVersion: 5,
  status: 422,
  outcome: 'envelope-invalid',
  detail: 'the bytes do not hash to the name or are not a napl-store envelope',
}

function pairs(args: string[]): Map<string, string> {
  const values = new Map<string, string>()
  for (let index = 0; index + 1 < args.length; index += 2) {
    values.set((args[index] ?? '').replace(/^--/, ''), args[index + 1] ?? '')
  }
  return values
}

function valueOr(values: Map<string, string>, key: string, fallback: string): string {
  return values.get(key) ?? fallback
}

function lossyKind(mode: string, text: string): LossyKind | null {
  if (mode !== 'lossy') return null
  const kind = LOSSY_KINDS.find((candidate) => candidate === text)
  if (kind === undefined) throw new Error(`unknown lossy kind ${text}`)
  return kind
}

function parseConfig(argv: string[]): Config {
  const values = pairs(argv.slice(2))
  const dir = values.get('state')
  if (dir === undefined) throw new Error('--state is required')
  return {
    kind: lossyKind(valueOr(values, 'mode', 'correct'), valueOr(values, 'kind', 'lww')),
    port: Number(valueOr(values, 'port', '0')),
    dir,
    procMs: Number(valueOr(values, 'proc-ms', '12')),
  }
}

function projectState(db: Db, project: string): ProjectState {
  const existing = db.projects.get(project)
  if (existing !== undefined) return existing
  const created: ProjectState = {
    refs: new Map(),
    moves: [],
    audit: [],
    objects: new Map(),
    approved: new Set(),
    version: 0,
  }
  db.projects.set(project, created)
  return created
}

function journalFile(db: Db): string {
  return join(db.dir, 'journal.jsonl')
}

function journalKind(raw: Record<string, unknown>): 'cas' | 'audit' {
  const kind = raw['t']
  if (kind === 'cas' || kind === 'audit') return kind
  throw new Error('journal record has an unknown kind')
}

function readRecord(raw: unknown): JournalRecord | null {
  try {
    const record = needObject(raw, 'journal record')
    return {
      t: journalKind(record),
      project: needString(record, 'project'),
      ref: needString(record, 'ref'),
      before: needNullableString(record, 'before'),
      after: needNullableString(record, 'after'),
      requestId: needNullableString(record, 'requestId'),
      audit: record['audit'] !== false,
    }
  } catch {
    return null
  }
}

function applyMove(state: ProjectState, record: JournalRecord, row: AuditRow): void {
  state.version += 1
  state.refs.set(record.ref, {value: record.after, version: state.version})
  state.moves.push({version: state.version, ref: record.ref, before: record.before, after: record.after})
  if (record.audit) state.audit.push(row)
}

function applyRecord(db: Db, raw: unknown): void {
  const record = readRecord(raw)
  if (record === null) return
  const state = projectState(db, record.project)
  const row: AuditRow = {
    action: 'ref.cas',
    target: record.ref,
    before: record.before,
    after: record.after,
    requestId: record.requestId,
  }
  if (record.t === 'audit') state.audit.push(row)
  else applyMove(state, record, row)
}

function storeObject(state: ProjectState, name: string, text: string): void {
  state.objects.set(name, text)
  const proposal = approvedSubject(text)
  if (proposal !== null) state.approved.add(proposal)
}

function loadProjectObjects(db: Db, objectsDir: string, project: string): void {
  const state = projectState(db, project)
  readdirSync(join(objectsDir, project))
    .filter((name) => HEX.test(name))
    .forEach((name) => storeObject(state, name, readFileSync(join(objectsDir, project, name), 'utf8')))
}

function loadObjects(db: Db): void {
  const objectsDir = join(db.dir, 'objects')
  const projects = existsSync(objectsDir) ? readdirSync(objectsDir) : []
  projects.forEach((project) => loadProjectObjects(db, objectsDir, project))
}

function replayJournal(db: Db): void {
  const lines = existsSync(journalFile(db)) ? readFileSync(journalFile(db), 'utf8').split('\n') : []
  lines.filter((line) => line.trim() !== '').forEach((line) => applyRecord(db, parseJson(line)))
}

function reload(db: Db): void {
  db.projects.clear()
  loadObjects(db)
  replayJournal(db)
}

function persist(db: Db, record: Record<string, unknown>): void {
  appendFileSync(journalFile(db), `${JSON.stringify(record)}\n`)
}

function readBody(request: IncomingMessage): Promise<string> {
  return new Promise((resolve, reject) => {
    const chunks: Buffer[] = []
    request.on('data', (chunk: Buffer) => chunks.push(chunk))
    request.on('end', () => resolve(Buffer.concat(chunks).toString('utf8')))
    request.on('error', reject)
  })
}

function reply(response: ServerResponse, status: number, body: unknown): void {
  const text = typeof body === 'string' ? body : JSON.stringify(body)
  const type = typeof body === 'string' ? 'text/plain' : 'application/json'
  response.writeHead(status, {'content-type': type, connection: 'close'})
  response.end(text)
}

function parseCas(raw: unknown): CasRequest | null {
  try {
    const record = needObject(raw, 'cas body')
    if (Object.hasOwn(record, 'decisions') && needStringArray(record, 'decisions').length === 0) return null
    return {
      expected: needNullableString(record, 'expected'),
      next: needString(record, 'next'),
      closure: needStringArray(record, 'closure'),
      decisions: Object.hasOwn(record, 'decisions') ? needStringArray(record, 'decisions') : [],
    }
  } catch {
    return null
  }
}

function bodyOfObject(state: ProjectState, name: string): ObjectBody | null {
  const text = state.objects.get(name)
  return text === undefined ? null : (parseEnvelope(text)?.body ?? null)
}

function parentsOfObject(state: ProjectState, name: string): string[] {
  return bodyOfObject(state, name)?.parents ?? []
}

function ancestorNames(state: ProjectState, head: string): Set<string> {
  return walkAncestors(head, (name) => parentsOfObject(state, name))
}

function descends(state: ProjectState, head: string, ancestor: string): boolean {
  return head !== ancestor && ancestorNames(state, head).has(ancestor)
}

function commit(
  db: Db,
  config: Config,
  entry: {project: string; ref: string; before: string | null; after: string; requestId: string | null},
): number {
  db.commits += 1
  const audit = !(config.kind === 'audit-skip' && db.commits % 3 === 0)
  const record = {t: 'cas', ...entry, audit}
  if (config.kind === 'ack-early') setTimeout(() => persist(db, record), ACK_EARLY_PERSIST_MS)
  else persist(db, record)
  applyRecord(db, record)
  return projectState(db, entry.project).version
}

function isBranch(ref: string): boolean {
  return ref.startsWith('branches/')
}

function absentObjects(state: ProjectState, request: CasRequest): string[] {
  return [...new Set([request.next, ...request.closure, ...request.decisions])].filter(
    (name) => !state.objects.has(name),
  )
}

function isServerMerge(config: Config, ref: string, current: string | null): current is string {
  return config.kind === 'server-merge' && isBranch(ref) && current !== null
}

function mergeOnServer(db: Db, project: string, ref: string, current: string, next: string): Decision {
  const parents = [current, next]
  const state = projectState(db, project)
  const seq = seqAfter(parents.map((name) => bodyOfObject(state, name)))
  const merged = makeEnvelope('snapshot', {tx: null, tag: `server-merge:${ref}`, parents, seq})
  state.objects.set(merged.name, merged.text)
  writeAtomic(join(db.dir, 'objects', project, merged.name), merged.text)
  return {after: merged.name}
}

function conflict(
  req: Req,
  entry: {project: string; ref: string; current: string | null; request: CasRequest},
): Decision {
  if (req.config.kind === 'phantom-409') {
    const row = {
      t: 'audit',
      project: entry.project,
      ref: entry.ref,
      before: entry.request.expected,
      after: entry.request.next,
      requestId: req.requestId,
    }
    persist(req.db, row)
    applyRecord(req.db, row)
  }
  return {status: 409, body: {current: entry.current}}
}

function isNonFastForward(config: Config, state: ProjectState, ref: string, request: CasRequest): boolean {
  if (config.kind === 'lww' || !isBranch(ref) || request.expected === null) return false
  return !descends(state, request.next, request.expected)
}

function currentOf(state: ProjectState, ref: string): string | null {
  return state.refs.get(ref)?.value ?? null
}

function isStale(config: Config, current: string | null, request: CasRequest): boolean {
  return current !== request.expected && config.kind !== 'lww'
}

function staleDecision(req: Req, project: string, ref: string, request: CasRequest): Decision {
  const current = currentOf(projectState(req.db, project), ref)
  return isServerMerge(req.config, ref, current)
    ? mergeOnServer(req.db, project, ref, current, request.next)
    : conflict(req, {project, ref, current, request})
}

function decide(req: Req, project: string, ref: string, request: CasRequest): Decision {
  const state = projectState(req.db, project)
  const current = currentOf(state, ref)
  const absent = absentObjects(state, request)
  if (absent.length > 0) return {status: 422, body: {missing: absent}}
  const defect = decisionDefect(ref, request.next, request.decisions, (name) => state.objects.get(name))
  if (defect !== null)
    return {status: 422, body: {outcome: 'draft-not-syncable', names: [request.next], detail: defect}}
  if (isStale(req.config, current, request)) return staleDecision(req, project, ref, request)
  if (isNonFastForward(req.config, state, ref, request))
    return {status: 409, body: {current, reason: 'non-fast-forward'}}
  return {after: request.next}
}

function dropConnection(response: ServerResponse): void {
  response.socket?.destroy()
}

function dbUnavailable(req: Req, epoch: number): boolean {
  return req.db.down || req.db.epoch !== epoch
}

async function settleCas(req: Req, params: Params, epoch: number, request: CasRequest): Promise<void> {
  const decision = decide(req, params.project, params.name, request)
  if ('status' in decision) return reply(req.response, decision.status, decision.body)
  const state = projectState(req.db, params.project)
  const before = currentOf(state, params.name)
  const entry = {project: params.project, ref: params.name, before, after: decision.after, requestId: req.requestId}
  const version = commit(req.db, req.config, entry)
  await sleep(Math.floor(req.random() * (req.config.procMs / 2)))
  if (req.db.epoch !== epoch) return dropConnection(req.response)
  reply(req.response, 200, {ref: params.name, value: decision.after, version})
}

async function handleCas(req: Req, params: Params): Promise<void> {
  const raw = await readBody(req.request)
  const epoch = req.db.epoch
  await sleep(Math.floor(req.random() * req.config.procMs))
  if (dbUnavailable(req, epoch)) return reply(req.response, 503, {error: 'database unavailable'})
  const request = parseCas(parseJson(raw))
  if (request === null) return reply(req.response, 400, {error: 'malformed cas body'})
  return settleCas(req, params, epoch, request)
}

function refBody(state: ProjectState, ref: string): {ref: string; value: string | null; version: number} {
  const entry = state.refs.get(ref) ?? EMPTY_REF
  return {ref, value: entry.value, version: entry.version}
}

async function handleMissing(req: Req, params: Params): Promise<void> {
  const body = parseJson(await readBody(req.request))
  try {
    const names = needStringArray(needObject(body, 'missing body'), 'names')
    const state = projectState(req.db, params.project)
    reply(req.response, 200, {v: 1, missing: names.filter((name) => !state.objects.has(name))})
  } catch (error) {
    reply(req.response, 400, {error: errorText(error)})
  }
}

function handleObjectGet(req: Req, params: Params): void {
  const text = projectState(req.db, params.project).objects.get(params.name)
  if (text === undefined) return reply(req.response, 404, {error: 'no such object'})
  reply(req.response, 200, text)
}

function isDraft(state: ProjectState, name: string, kind: string): boolean {
  return kind === 'proposal' && !state.approved.has(name)
}

async function handleObjectPut(req: Req, params: Params): Promise<void> {
  const text = await readBody(req.request)
  const envelope = strictEnvelope(params.name, text)
  if (envelope === null) return reply(req.response, 422, ENVELOPE_INVALID)
  const state = projectState(req.db, params.project)
  if (isDraft(state, params.name, envelope.kind)) {
    return reply(req.response, 422, {outcome: 'draft-not-syncable', names: [params.name]})
  }
  const exists = state.objects.has(params.name)
  writeAtomic(join(req.db.dir, 'objects', params.project, params.name), text)
  storeObject(state, params.name, text)
  const stored = exists ? 'exists' : 'created'
  reply(req.response, exists ? 200 : 201, {v: 1, name: params.name, kind: envelope.kind, stored})
}

function handleRefs(req: Req, params: Params): void {
  const state = projectState(req.db, params.project)
  reply(req.response, 200, {refs: [...state.refs.keys()].map((ref) => refBody(state, ref))})
}

function handleRefGet(req: Req, params: Params): void {
  reply(req.response, 200, refBody(projectState(req.db, params.project), params.name))
}

function queryInt(req: Req, key: string, fallback: number): number {
  const raw = req.url.searchParams.get(key)
  const value = raw === null ? null : asNumber(Number(raw))
  return value === null || !Number.isInteger(value) || value < 0 ? fallback : value
}

function handleEvents(req: Req, params: Params): void {
  const after = queryInt(req, 'after', 0)
  const limit = Math.min(EVENT_LIMIT_MAX, Math.max(1, queryInt(req, 'limit', EVENT_LIMIT_MAX)))
  const pending = projectState(req.db, params.project).moves.filter((move) => move.version > after)
  const events = pending.slice(0, limit)
  const last = events.at(-1)?.version ?? after
  reply(req.response, 200, {v: 1, events, last, more: pending.length > events.length})
}

function handleHealth(req: Req): void {
  reply(req.response, 200, {ok: true})
}

function handleAudit(req: Req): void {
  const state = projectState(req.db, req.url.searchParams.get('project') ?? '')
  reply(req.response, 200, {audit: state.audit})
}

function handleRestart(req: Req): void {
  const ms = Number(req.url.searchParams.get('ms') ?? '600')
  req.db.down = true
  req.db.epoch += 1
  setTimeout(() => {
    reload(req.db)
    req.db.down = false
  }, ms)
  reply(req.response, 200, {restarting: ms})
}

function guarded(handler: Handler): Handler {
  return (req, params) =>
    req.db.down ? reply(req.response, 503, {error: 'database unavailable'}) : handler(req, params)
}

const EVENT_LIMIT_MAX = 1000

type Route = {method: string; pattern: RegExp; handler: Handler}

const ROUTES: Route[] = [
  {method: 'GET', pattern: /^\/_rig\/health$/, handler: handleHealth},
  {method: 'GET', pattern: /^\/_rig\/audit$/, handler: handleAudit},
  {method: 'POST', pattern: /^\/_rig\/db-restart$/, handler: handleRestart},
  {method: 'POST', pattern: /^\/v1\/p\/([^/]+)\/(objects:missing)$/, handler: guarded(handleMissing)},
  {method: 'GET', pattern: /^\/v1\/p\/([^/]+)\/objects\/([^/]+)$/, handler: guarded(handleObjectGet)},
  {method: 'PUT', pattern: /^\/v1\/p\/([^/]+)\/objects\/([^/]+)$/, handler: guarded(handleObjectPut)},
  {method: 'GET', pattern: /^\/v1\/p\/([^/]+)\/(refs)$/, handler: guarded(handleRefs)},
  {method: 'GET', pattern: /^\/v1\/p\/([^/]+)\/(events)$/, handler: guarded(handleEvents)},
  {method: 'POST', pattern: /^\/v1\/p\/([^/]+)\/refs\/(.+):cas$/, handler: guarded(handleCas)},
  {method: 'GET', pattern: /^\/v1\/p\/([^/]+)\/refs\/(.+)$/, handler: guarded(handleRefGet)},
]

function findRoute(method: string, path: string): {route: Route; match: RegExpExecArray} | null {
  for (const route of ROUTES) {
    const match = route.method === method ? route.pattern.exec(path) : null
    if (match !== null) return {route, match}
  }
  return null
}

function paramsOf(match: RegExpExecArray): Params {
  return {project: match[1] ?? '', name: match[2] ?? ''}
}

async function dispatch(
  db: Db,
  config: Config,
  request: IncomingMessage,
  response: ServerResponse,
  random: () => number,
): Promise<void> {
  const url = new URL(request.url ?? '/', 'http://fake')
  const found = findRoute(request.method ?? 'GET', url.pathname)
  if (found === null) return reply(response, 404, {error: 'not found'})
  const req: Req = {db, config, request, response, random, url, requestId: asString(request.headers['x-request-id'])}
  await found.route.handler(req, paramsOf(found.match))
}

function main(argv: string[]): void {
  const config = parseConfig(argv)
  mkdirSync(config.dir, {recursive: true})
  const db: Db = {dir: config.dir, projects: new Map(), down: false, epoch: 0, commits: 0}
  for (const project of ['rig-p1', 'rig-p2']) mkdirSync(join(config.dir, 'objects', project), {recursive: true})
  reload(db)
  const random = makeRng(Date.now() % 100000).next
  const server = createServer((request, response) => {
    dispatch(db, config, request, response, random).catch((error: unknown) => {
      if (response.headersSent) response.socket?.destroy()
      else reply(response, 500, {error: errorText(error)})
    })
  })
  server.listen(config.port, '127.0.0.1', () => {
    const address = server.address()
    const port = typeof address === 'object' && address !== null ? address.port : config.port
    process.stdout.write(`listening ${port}\n`)
  })
}

main(process.argv)
