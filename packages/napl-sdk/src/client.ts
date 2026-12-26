import type {components, operations} from './generated/openapi.ts'
import {readEventStream, type NaplEvent} from './events.ts'

type QQuery = NonNullable<operations['q']['parameters']['query']>

export type QOptions = {
  readonly expr: QQuery['expr']
  readonly output?: QQuery['output']
  readonly workingTree?: QQuery['workingTree']
  readonly raw?: QQuery['raw']
  readonly signal?: AbortSignal
}

export type RawQOptions = QOptions & {readonly raw: true}

export type DocsEnvelope = components['schemas']['DocsEnvelope']

export type CanonicalError = components['schemas']['CanonicalError']

export type NaplRecords = components['schemas']['NaplRecords']

export type NaplProposal = components['schemas']['NaplProposal']

export type NaplDecision = components['schemas']['NaplDecision']

export type NaplPromptRef = components['schemas']['NaplPromptRef']

export type NaplDriftFinding = components['schemas']['NaplDriftFinding']

export type NaplCaptureGaps = components['schemas']['NaplCaptureGaps']

export type NaplVerdict = components['schemas']['NaplVerdict']

export type NaplSync = components['schemas']['NaplSync']

export type NaplClient = {
  readonly baseUrl: string
  readonly q: {
    (options: RawQOptions): Promise<string>
    (options: QOptions): Promise<unknown>
  }
  readonly openapi: (options?: {readonly signal?: AbortSignal}) => Promise<unknown>
  readonly events: (options?: {readonly signal?: AbortSignal}) => AsyncGenerator<NaplEvent>
}

export type NaplClientOptions = {
  readonly baseUrl: string
  readonly fetch?: typeof globalThis.fetch
}

export type NaplServerError = Error & {
  readonly status: number
  readonly body: unknown
}

export const isNaplServerError = (value: unknown): value is NaplServerError =>
  value instanceof Error && value.name === 'NaplServerError'

const serverError = (status: number, detail: string, body: unknown): NaplServerError =>
  Object.assign(new Error(detail), {name: 'NaplServerError', status, body})

const detailOf = (body: unknown, status: number): string => {
  if (typeof body === 'object' && body !== null) {
    const fields: Record<string, unknown> = {...body}
    if (typeof fields.detail === 'string') return fields.detail
  }
  return `the napl server answered ${String(status)}`
}

export const isDocsEnvelope = (value: unknown): value is DocsEnvelope => {
  if (typeof value !== 'object' || value === null) return false
  const fields: Record<string, unknown> = {...value}
  return (
    typeof fields.docsVersion === 'number' &&
    (typeof fields.head === 'string' || fields.head === null || fields.head === undefined) &&
    Array.isArray(fields.modules)
  )
}

const resultsOf = (text: string): unknown => {
  const values = text
    .split('\n')
    .filter((line) => line.length > 0)
    .map((line): unknown => JSON.parse(line))
  return values.length === 1 ? values[0] : values
}

const queryOf = (options: QOptions): URLSearchParams => {
  const query = new URLSearchParams()
  query.set('expr', options.expr)
  if (options.output !== undefined) query.set('output', options.output)
  if (options.workingTree === true) query.set('workingTree', 'true')
  if (options.raw === true) query.set('raw', 'true')
  return query
}

export const createNaplClient = (options: NaplClientOptions): NaplClient => {
  const baseUrl = options.baseUrl.replace(/\/$/, '')
  const call = options.fetch ?? globalThis.fetch

  const request = async (route: string, query: URLSearchParams, signal?: AbortSignal): Promise<Response> => {
    const suffix = query.size === 0 ? '' : `?${query.toString()}`
    const response = await call(`${baseUrl}${route}${suffix}`, {signal})
    if (response.ok) return response
    const body: unknown = await response.json().catch(() => null)
    throw serverError(response.status, detailOf(body, response.status), body)
  }

  const q = async (given: QOptions): Promise<unknown> => {
    const response = await request('/q', queryOf(given), given.signal)
    const text = await response.text()
    return given.raw === true ? text : resultsOf(text)
  }

  return {
    baseUrl,
    q: q as NaplClient['q'],
    openapi: async (given = {}) => {
      const response = await request('/openapi.json', new URLSearchParams(), given.signal)
      return response.json()
    },
    events: async function* (given = {}) {
      const response = await request('/events', new URLSearchParams(), given.signal)
      if (response.body === null) throw new Error('the event stream carried no body')
      yield* readEventStream(response.body)
    },
  }
}
