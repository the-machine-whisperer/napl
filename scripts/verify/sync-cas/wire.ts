import {
  asNumber,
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
  ref: string
  parents: string[]
  author: string
  note: string
  subject?: Subject
  outcome?: string
}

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

export function makeEnvelope(kind: string, body: ObjectBody): {name: string; text: string} {
  const text = `napl-store ${kind} v1\n${JSON.stringify(body)}\n`
  return {name: sha256(text), text}
}

function headerKind(header: string): string | null {
  const [tag, kind, version] = header.split(' ')
  const valid = tag === 'napl-store' && version === 'v1'
  return valid && kind !== undefined ? kind : null
}

function parseBody(raw: unknown): ObjectBody | null {
  try {
    const record = needObject(raw, 'object body')
    return {
      tx: needNullableString(record, 'tx'),
      ref: needString(record, 'ref'),
      parents: needStringArray(record, 'parents'),
      author: needString(record, 'author'),
      note: needString(record, 'note'),
    }
  } catch {
    return null
  }
}

export function parseEnvelope(text: string): {kind: string; body: ObjectBody} | null {
  const split = text.indexOf('\n')
  const kind = headerKind(text.slice(0, Math.max(split, 0)))
  const body = parseBody(parseJson(text.slice(split + 1)))
  return kind === null || body === null ? null : {kind, body}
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
