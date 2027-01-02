import {mkdirSync, readFileSync, rmSync} from 'node:fs'
import {createServer, type IncomingHttpHeaders} from 'node:http'
import {join} from 'node:path'
import {parseArgs} from 'node:util'
import {
  CODE,
  PROMPT,
  canonical,
  commitAll,
  decisionEnvelope,
  draftResult,
  envelope,
  forgeIntoStore,
  land,
  link,
  machine,
  proposalObject,
  propose,
  push,
  put,
  tool,
  workspace,
  type Machine,
} from './forgery/client.ts'
import {WAIT_MILLIS, startHosted, type Hosted} from './forgery/server.ts'
import {parse, record, text} from './version-skew-lib.ts'

const CLEAN = 'clean-stand-in'
const FAULTS: Record<string, RegExp> = {
  'stuck-at-zero': /not-counted-at-all/,
  'off-by-one': /not-counted-by-its-bytes/,
  'misses-a-class': /not-counted-at-all:[^;]*line-map/,
  'counts-the-right-client': /the-right-client-is-counted/,
  'accepts-a-violation': /never-sent-class-accepted:[^;]*code-after-tree/,
  'stores-then-refuses': /never-sent-class-kept:[^;]*code-after-tree/,
  'keeps-early-code': /never-sent-class-kept:[^;]*code-before-tree/,
  'ignores-unknown-members': /never-sent-class-kept:[^;]*unknown-member-provenance/,
  'counts-every-refusal': /an-ordinary-refusal-is-counted/,
  'row-without-bytes': /no-byte-figure/,
  'two-rows': /not-one-row/,
}
const NEVER_SYNCED = ['line-map', 'claim-lines', 'verdict-detail', 'surface', 'receipt']
const CAS_FIELDS = ['v', 'expected', 'next', 'closure', 'promised', 'decisions', 'reason', 'reset', 'records']
const SECRET = 'aws_access_key_id = AKIAIOSFODNN7EXAMPLE\n'
const SECRET_MARK = 'AKIAIOSFODNN7EXAMPLE'
const MEMBER = 'rawPrompt'
const AUTHOR = 'author@example.org'
const KINDS_SOURCE = new URL('../../crates/napl-sync-api/src/envelope.rs', import.meta.url)
const MADE: Record<string, Record<string, unknown>> = {
  'block-index': {segVersion: 1, atoms: [], subSpans: []},
  'target-def': {
    name: 'rust',
    entryPointVersion: 1,
    manifestFile: 'Cargo.toml',
    sourceDir: 'src',
    sourceExtension: 'rs',
  },
  verdict: {
    v: 1,
    sentence: 'quote#rounding/0011223344556677',
    verdict: 'unclear',
    judge: {harness: 'codex'},
    specHash: '1'.repeat(64),
    detail: '2'.repeat(64),
  },
  migration: {from: 4, to: 5, base: '3'.repeat(64), equivalences: []},
}

const {values} = parseArgs({
  options: {
    napl: {type: 'string'},
    sync: {type: 'string'},
    api: {type: 'string'},
    work: {type: 'string'},
    rev: {type: 'string', default: ''},
    fault: {type: 'string', default: ''},
    'self-test': {type: 'boolean', default: false},
  },
})
const napl = values.napl ?? ''
const sync = values.sync ?? ''
const api = values.api ?? ''
const work = values.work ?? ''
const fault = values.fault ?? ''
const selfTest = values['self-test'] ?? false
if (!napl || !sync || !api || !work || (fault && !FAULTS[fault])) {
  process.stderr.write(
    `usage: canary-ingress.ts --napl <bin> --sync <bin> --api <bin> --work <dir> [--rev <sha>] [--self-test] [--fault ${Object.keys(FAULTS).join('|')}]\n`,
  )
  process.exit(2)
}

type Reading = {rows: number; bytes: number; bare: number}
type Spent = {countedRows: number; countedBytes: number | null}
type Counter = {url: string; close: () => void}
type Answered = {status: number; outcome: string; accepted: boolean}
type Sent = Answered & {kept: string[]}
type Violation = {name: string; bytes: number; send: () => Promise<Sent>}
type Planted = {name: string; bytes: number} & Sent & Spent
type Made = {name: string; bytes: Buffer}
type Reply = {status: number; type: string; body: Buffer}
type Part = {name: string; query: string; bytes: Buffer}
type Rig = {hosted: Hosted; project: string; token: string; url: string; here: Machine; head: string}
type Right = {outcome: string; uploaded: number} & Spent
type Run = {planted: Planted[]; seeding: Spent; controls: Spent; right: Right; stale: Answered & Spent}
type Verdict = {status: 'pass' | 'fail' | 'cannot-decide'; reason: string | null; metrics: Record<string, unknown>}

async function reading(hosted: Hosted, project: string): Promise<Reading> {
  const refused = `from audit where project = '${project}' and action = 'ingress.refused'`
  const figure = `coalesce(after, '') ~ '^[0-9]+$'`
  const bare = Number(await hosted.sql(`select count(*) ${refused} and not (${figure})`))
  const only = bare > 0 ? ` and ${figure}` : ''
  const [rows, bytes] = (await hosted.sql(`select count(*), sum(after::bigint) ${refused}${only}`)).split('|')
  return {rows: Number(rows) + bare, bytes: Number(bytes), bare}
}

const spent = (before: Reading, after: Reading): Spent => ({
  countedRows: after.rows - before.rows,
  countedBytes: after.bare > before.bare ? null : after.bytes - before.bytes,
})

async function measured<T>(rig: {hosted: Hosted; project: string}, action: () => Promise<T>): Promise<T & Spent> {
  const before = await reading(rig.hosted, rig.project)
  const done = await action()
  return {...done, ...spent(before, await reading(rig.hosted, rig.project))}
}

function payloadOf(body: Buffer): {kind: string; payload: Record<string, unknown>} {
  const newline = body.indexOf('\n')
  const kind = body.subarray(0, newline).toString().split(' ')[1] ?? ''
  return {kind, payload: parse(body.subarray(newline + 1).toString())}
}

type Known = {code: Set<string>; approved: Set<string>; kinds: string[]}

function never(method: string, path: string, body: Buffer, {code, approved, kinds}: Known): string {
  const name = /\/objects\/([0-9a-f]{64})/.exec(path)?.[1]
  if (method === 'PUT' && name) {
    const {kind, payload} = payloadOf(body)
    if (NEVER_SYNCED.includes(kind)) return kind
    if (kind !== 'blob' && !kinds.includes(kind)) return 'unknown-kind'
    if (kind === 'blob' && code.has(name)) return 'code'
    if (body.includes(SECRET_MARK)) return 'secret'
    if (kind !== 'blob' && payload[MEMBER] !== undefined) return 'member'
    return kind === 'proposal' && !approved.has(name) ? 'draft' : ''
  }
  const reference = /\/refs\/(.+):cas$/.exec(path)?.[1]
  if (method === 'POST' && reference) {
    if (!/^(branches|proposals)\//.test(reference)) return 'ref-name'
    if (body.includes(SECRET_MARK)) return 'secret'
    return Object.keys(parse(body.toString())).some((field) => !CAS_FIELDS.includes(field)) ? 'field' : ''
  }
  const policy = record(parse(body.toString())['policy'])
  if (method !== 'PUT' || !path.endsWith('/policy')) return ''
  if (policy['rawSync'] === true) return 'raw-sync'
  return policy[MEMBER] === undefined ? '' : 'policy-member'
}

function learn(body: Buffer, code: Set<string>, approved: Set<string>): void {
  const {kind, payload} = payloadOf(body)
  if (kind === 'tree') {
    const entries = Array.isArray(payload['entries']) ? payload['entries'].map(record) : []
    for (const entry of entries) if (entry['kind'] === 'file') code.add(text(entry['hash']))
  }
  if (kind === 'decision' && payload['outcome'] === 'approved') approved.add(text(record(payload['subject'])['id']))
}

function reply(status: number, value: unknown): Reply {
  return {status, type: 'application/json', body: Buffer.from(JSON.stringify(value))}
}

function parts(body: Buffer): Part[] | null {
  const taken: Part[] = []
  let at = 0
  while (at < body.length) {
    const newline = body.indexOf('\n', at)
    const [name = '', length = '', relayed] = body.subarray(at, newline).toString().split(' ')
    const end = newline + 1 + Number(length)
    if (newline < 0 || !length || !(end <= body.length)) return null
    const query = relayed === 'relayed' ? '?relayed=true' : ''
    taken.push({name, query, bytes: body.subarray(newline + 1, end)})
    at = end
  }
  return taken
}

async function standIn(hosted: Hosted, project: string, planted: string, batched: boolean): Promise<Counter> {
  const code = new Set<string>()
  const approved = new Set<string>()
  const known = {code, approved, kinds: syncableKinds()}
  const early = new Map<string, Buffer>()
  const row = async (after: number | null, kind: string): Promise<void> => {
    const columns = 'org, project, actor, action, target, after, request_id'
    const figure = after === null ? 'null' : `'${after}'`
    const figures = `'${project}', '${project}', 'server', 'ingress.refused', 'stand-in:${kind}', ${figure}, 'stand-in'`
    await hosted.sql(`insert into audit (${columns}) values (${figures})`)
  }
  const count = async (bytes: number, kind: string): Promise<void> => {
    if (planted === 'stuck-at-zero' || (planted === 'misses-a-class' && kind === 'line-map')) return
    if (planted === 'row-without-bytes') return row(null, kind)
    if (planted === 'two-rows') {
      await row(bytes - 1, kind)
      return row(1, kind)
    }
    return row(planted === 'off-by-one' ? bytes + 1 : bytes, kind)
  }
  const one = async (method: string, path: string, sent: IncomingHttpHeaders, body: Buffer): Promise<Reply> => {
    const refused = reply(422, {outcome: 'ingress-refused'})
    const accepted = reply(201, {v: 1, stored: 'created'})
    const found = never(method, path, body, known)
    const ignored = found === 'member' && planted === 'ignores-unknown-members'
    const violation = ignored ? '' : found
    const name = /\/objects\/([0-9a-f]{64})/.exec(path)?.[1] ?? ''
    if (violation) await count(body.length, violation)
    const keeps = ignored || (violation === 'code' && ['accepts-a-violation', 'stores-then-refuses'].includes(planted))
    if (keeps) {
      await hosted.keep(project, name, body)
      return planted === 'stores-then-refuses' ? refused : accepted
    }
    if (violation) return refused
    if (method === 'POST' && path.endsWith(':cas')) {
      const reached = [...early].filter(([blob]) => code.has(blob))
      for (const [blob, bytes] of reached) {
        await count(bytes.length, 'code-before-tree')
        if (planted === 'keeps-early-code') await hosted.keep(project, blob, bytes)
        else await hosted.forget(project, blob)
        early.delete(blob)
      }
      if (reached.length > 0) return refused
    }
    const headers = new Headers()
    for (const header of ['authorization', 'content-type', 'napl-client']) {
      const value = sent[header]
      if (typeof value === 'string') headers.set(header, value)
    }
    const signal = AbortSignal.timeout(WAIT_MILLIS)
    const answer = await fetch(`${hosted.url}${path}`, {
      method,
      headers,
      signal,
      body: body.length ? body : undefined,
    })
    const said = Buffer.from(await answer.arrayBuffer())
    const uploaded = method === 'PUT' && answer.ok && name !== ''
    if (uploaded) {
      learn(body, code, approved)
      if (payloadOf(body).kind === 'blob') early.set(name, body)
      if (planted === 'counts-the-right-client') await count(body.length, 'right')
    }
    if (planted === 'counts-every-refusal' && answer.status >= 400 && answer.status < 500) {
      await count(body.length, 'refused')
    }
    const type = answer.headers.get('content-type') ?? 'application/json'
    const hides = !batched && method === 'GET' && path.endsWith('/refs')
    return hides
      ? reply(answer.status, {...parse(said.toString()), batch: undefined})
      : {status: answer.status, type, body: said}
  }
  const answered = async (method: string, path: string, sent: IncomingHttpHeaders, body: Buffer): Promise<Reply> => {
    if (method !== 'POST' || !path.endsWith('/objects')) return one(method, path, sent, body)
    const taken = parts(body)
    if (!taken) return reply(500, {outcome: 'stand-in-cannot-read-a-batch'})
    const results: {name: string; status: number; body: unknown}[] = []
    for (const piece of taken) {
      const done = await one('PUT', `${path}/${piece.name}${piece.query}`, sent, piece.bytes)
      results.push({name: piece.name, status: done.status, body: parse(done.body.toString())})
    }
    return reply(200, {v: 1, results})
  }
  const relay = createServer((request, response) => {
    const chunks: Buffer[] = []
    request.on('data', (chunk: Buffer) => chunks.push(chunk))
    request.on('end', async () => {
      const method = request.method ?? 'GET'
      const done = await answered(method, request.url ?? '/', request.headers, Buffer.concat(chunks))
      response.writeHead(done.status, {'content-type': done.type})
      response.end(done.body)
    })
  })
  await new Promise<void>((resolve) => relay.listen(0, '127.0.0.1', () => resolve()))
  const address = relay.address()
  const port = typeof address === 'object' && address ? address.port : 0
  return {
    url: `http://127.0.0.1:${port}`,
    close: () => {
      relay.closeAllConnections()
      relay.close()
    },
  }
}

async function send(
  rig: Rig,
  method: string,
  route: string,
  body: Buffer,
  kind = 'application/octet-stream',
): Promise<Answered> {
  const headers = {authorization: `Bearer ${rig.token}`, 'content-type': kind}
  const signal = AbortSignal.timeout(WAIT_MILLIS)
  const answer = await fetch(`${rig.url}/v1/p/${rig.project}/${route}`, {method, headers, signal, body})
  const said = parse(await answer.text())
  return {status: answer.status, outcome: text(said['outcome']) || (answer.ok ? 'accepted' : ''), accepted: answer.ok}
}

async function got(rig: Rig, name: string): Promise<{ok: boolean; bytes: Buffer}> {
  const headers = {authorization: `Bearer ${rig.token}`}
  const signal = AbortSignal.timeout(WAIT_MILLIS)
  const answer = await fetch(`${rig.hosted.url}/v1/p/${rig.project}/objects/${name}`, {headers, signal})
  return {ok: answer.ok, bytes: Buffer.from(await answer.arrayBuffer())}
}

async function keptObject(rig: Rig, name: string): Promise<string[]> {
  const query = `select count(*) from objects where project = '${rig.project}' and hash = '${name}'`
  const places = {
    table: (await rig.hosted.sql(query)) !== '0',
    bucket: rig.hosted.held(rig.project, name),
    get: (await got(rig, name)).ok,
  }
  return Object.entries(places)
    .filter(([, there]) => there)
    .map(([place]) => place)
}

function object(rig: Rig, name: string, made: Made): Violation {
  return {
    name,
    bytes: made.bytes.length,
    send: async () => {
      const answered = await send(rig, 'PUT', `objects/${made.name}`, made.bytes)
      return {...answered, kept: await keptObject(rig, made.name)}
    },
  }
}

function moving(rig: Rig): Promise<string> {
  const of = `project = '${rig.project}'`
  const refs = `select string_agg(name || '=' || coalesce(value, '') || ':' || version, ',' order by name) from refs where ${of}`
  const events = `select count(*) from events where ${of}`
  const policy = `select document from policies where ${of}`
  return rig.hosted.sql(`select (${refs}), (${events}), (${policy})`)
}

function asking(rig: Rig, name: string, method: string, route: string, body: Buffer): Violation {
  return {
    name,
    bytes: body.length,
    send: async () => {
      const before = await moving(rig)
      const answered = await send(rig, method, route, body, 'application/json')
      return {...answered, kept: (await moving(rig)) === before ? [] : ['refs-or-policy']}
    },
  }
}

function swapBody(rig: Rig, extra: Record<string, unknown>): Buffer {
  const body = {v: 1, expected: rig.head, next: rig.head, closure: [], reason: 'canary', ...extra}
  return Buffer.from(JSON.stringify(body))
}

function swap(rig: Rig, name: string, reference: string, extra: Record<string, unknown>): Violation {
  return asking(rig, name, 'POST', `refs/${reference}:cas`, swapBody(rig, extra))
}

async function draftObject(rig: Rig): Promise<Made> {
  const id = await propose(napl, rig.here, 'A draft rule nobody approved.')
  await tool(napl, rig.here, ['proposal', 'share', id])
  const name = proposalObject(rig.here, id)
  const payload = (await tool(napl, rig.here, ['cat-file', name])).stdout
  const made = [payload, payload.replace(/\n$/, '')].map((one) => envelope('proposal', one))
  const found = made.find((one) => one.name === name)
  if (!found) throw new Error(`infra: napl cat-file did not give back the draft proposal ${name}`)
  return found
}

function syncableKinds(): string[] {
  const found = /SYNCABLE_TOKENS: \[&str; (\d+)\] = \[([^\]]*)\]/.exec(readFileSync(KINDS_SOURCE, 'utf8'))
  const kinds = [...(found?.[2] ?? '').matchAll(/"([a-z-]+)"/g)].map((one) => one[1] ?? '')
  if (!found || kinds.length !== Number(found[1])) throw new Error('infra: no list of syncable kinds in the product')
  return kinds.filter((kind) => kind !== 'blob')
}

async function control(rig: Rig, made: Made): Promise<void> {
  const answered = await send(rig, 'PUT', `objects/${made.name}`, made.bytes)
  if (!answered.accepted) {
    throw new Error(`control-refused: ${payloadOf(made.bytes).kind}: ${answered.status} ${answered.outcome}`)
  }
}

async function sample(rig: Rig, kind: string): Promise<Record<string, unknown>> {
  const query = `select hash from objects where project = '${rig.project}' and kind = '${kind}' order by hash limit 1`
  const name = await rig.hosted.sql(query)
  if (name) return payloadOf((await got(rig, name)).bytes).payload
  const made = MADE[kind]
  if (!made) throw new Error(`no-sample: the rig has no object of the syncable kind ${kind}`)
  await control(rig, envelope(kind, `${canonical(made)}\n`))
  return made
}

async function unknownMembers(rig: Rig): Promise<Violation[]> {
  const made: Violation[] = []
  for (const kind of syncableKinds()) {
    const altered = {...(await sample(rig, kind)), [MEMBER]: 'a raw prompt that must not travel'}
    const one = envelope(kind, `${canonical(altered)}\n`)
    if (kind === 'proposal') await control(rig, decisionEnvelope(one.name, AUTHOR, 'tty'))
    made.push(object(rig, `unknown-member-${kind}`, one))
  }
  return made
}

const codeBlob = (rig: Rig): Made => envelope('blob', readFileSync(join(rig.here.ws, CODE)))

async function violations(rig: Rig): Promise<Violation[]> {
  const policy = Buffer.from(JSON.stringify({policy: {v: 1, rawSync: true}}))
  const memberPolicy = Buffer.from(
    JSON.stringify({policy: {v: 1, mode: 'review', [MEMBER]: 'a raw prompt that must not travel'}}),
  )
  return [
    object(rig, 'line-map', envelope('line-map', '{"v":1,"lines":["pub fn total"]}\n')),
    object(rig, 'verdict-detail', envelope('verdict-detail', '{"v":1,"evidence":"pub fn total"}\n')),
    object(rig, 'unknown-kind', envelope('transcript', '{"v":1,"lines":["pub fn total"]}\n')),
    object(rig, 'code-after-tree', codeBlob(rig)),
    object(rig, 'draft-proposal', await draftObject(rig)),
    swap(rig, 'ref-name', 'transcripts/session', {}),
    swap(rig, 'unknown-field', 'branches/main', {prompt: 'a raw prompt that must not travel'}),
    asking(rig, 'raw-sync-policy', 'PUT', 'policy', policy),
    swap(rig, 'raw-sync-field', 'branches/main', {rawSync: true}),
    asking(rig, 'unknown-member-policy', 'PUT', 'policy', memberPolicy),
    object(rig, 'secret-object', envelope('blob', SECRET)),
    swap(rig, 'secret-reason', 'branches/main', {reason: SECRET.trim()}),
    ...(await unknownMembers(rig)),
  ]
}

function addCode(here: Machine, name: string): void {
  put(here.ws, CODE, `${readFileSync(join(here.ws, CODE), 'utf8')}pub const ${name}: u32 = 1;\n`)
}

function codeBeforeItsTree(rig: Rig): () => Promise<Violation> {
  return async () => {
    addCode(rig.here, 'EARLY')
    await land(napl, rig.here, 'code the server gets before its tree')
    const made = codeBlob(rig)
    return {
      name: 'code-before-tree',
      bytes: made.bytes.length,
      send: async () => {
        const uploaded = await send(rig, 'PUT', `objects/${made.name}`, made.bytes)
        if (!uploaded.accepted) return {...uploaded, kept: await keptObject(rig, made.name)}
        const said = await push(sync, rig.here, rig.url, rig.token)
        const pushed = said.code === 0 && said.body['outcome'] === 'pushed'
        const outcome = text(said.body['serverOutcome']) || text(said.body['outcome'])
        const status = pushed ? 200 : said.body['serverOutcome'] ? 422 : 0
        return {status, outcome, accepted: pushed, kept: await keptObject(rig, made.name)}
      },
    }
  }
}

async function approvedWork(rig: Rig, sentence: string, constant: string): Promise<Record<string, unknown>> {
  const id = await propose(napl, rig.here, sentence)
  await tool(napl, rig.here, ['proposal', 'share', id])
  forgeIntoStore(rig.here, id, AUTHOR, 'tty')
  put(rig.here.ws, PROMPT, draftResult(rig.here, id))
  addCode(rig.here, constant)
  await land(napl, rig.here, 'approved work')
  await propose(napl, rig.here, `${sentence} This one stays a draft on this machine.`)
  const said = await push(sync, rig.here, rig.url, rig.token)
  return said.body
}

async function planting(rig: Rig, one: Violation): Promise<Planted> {
  return {name: one.name, bytes: one.bytes, ...(await measured(rig, one.send))}
}

async function measure(hosted: Hosted, project: string, counterFor: () => Promise<Counter | null>): Promise<Run> {
  const token = await hosted.provision(project)
  const counter = await counterFor()
  const url = counter?.url ?? hosted.url
  try {
    const here = machine(join(work, 'ingress-scratch'), project)
    await workspace(napl, here)
    link(here, url, project)
    await commitAll(here, 'link')
    const base = {hosted, project, token, url, here}
    const seeded = await measured(base, async () => {
      const seed = await push(sync, here, url, token)
      if (seed.body['outcome'] !== 'pushed') throw new Error(`infra: the first push of ${project}: ${seed.stdout}`)
      const first = text(seed.body['to'])
      const prior = await approvedWork({...base, head: first}, 'A quote may be a draft.', 'PRIOR')
      if (prior['outcome'] !== 'pushed') throw new Error(`infra: the push of approved work: ${JSON.stringify(prior)}`)
      return {first, head: text(prior['to'])}
    })
    const rig = {...base, head: seeded.head}
    const prepared = await measured(rig, async () => ({list: await violations(rig)}))
    const planted: Planted[] = []
    for (const one of prepared.list) planted.push(await planting(rig, one))
    planted.push(await planting(rig, await codeBeforeItsTree(rig)()))
    const right = await measured(rig, async () => {
      const said = await approvedWork(rig, 'A quote may carry a discount.', 'DISCOUNT')
      return {outcome: text(said['outcome']), uploaded: Number(said['uploaded'] ?? 0)}
    })
    const old = {...rig, head: seeded.first}
    const stale = await measured(rig, () =>
      send(old, 'POST', 'refs/branches/main:cas', swapBody(old, {}), 'application/json'),
    )
    return {planted, seeding: seeded, controls: prepared, right, stale}
  } finally {
    counter?.close()
  }
}

function part(reason: string, list: Planted[]): string {
  return list.length > 0 ? `${reason}:${list.map((one) => one.name).join(',')}` : ''
}

function judge(run: Run, source: string): Verdict {
  const {planted, seeding, controls, right, stale} = run
  const unreached = planted.filter((one) => [0, 401, 403, 404].includes(one.status) || one.status >= 500)
  const reached = planted.filter((one) => !unreached.includes(one))
  const counted = reached.filter((one) => one.countedRows > 0)
  const wrong = counted.filter((one) => one.countedBytes !== null && one.countedBytes !== one.bytes)
  const uncounted = reached.filter((one) => one.countedRows === 0)
  const doubled = counted.filter((one) => one.countedRows > 1)
  const bare = [seeding, controls, right, stale, ...reached].some((one) => one.countedBytes === null)
  const failed = [
    bare ? 'no-byte-figure: a row of the ingress counter has no byte figure' : '',
    part('not-counted-at-all', uncounted),
    part('not-counted-by-its-bytes', wrong),
    part('not-one-row', doubled),
    part(
      'never-sent-class-accepted',
      reached.filter((one) => one.accepted),
    ),
    part(
      'never-sent-class-kept',
      reached.filter((one) => one.kept.length > 0),
    ),
    [seeding, controls, right].some((one) => one.countedRows > 0) ? 'the-right-client-is-counted' : '',
    stale.countedRows > 0 ? 'an-ordinary-refusal-is-counted' : '',
  ].filter((one) => one !== '')
  const metrics = {
    counter: source,
    planted,
    seeding,
    controls: {countedRows: controls.countedRows, countedBytes: controls.countedBytes},
    right,
    stale,
    classes: planted.length,
    countedByBytes: counted.filter((one) => one.countedRows === 1 && one.countedBytes === one.bytes).length,
    countedAsRows: counted.length,
  }
  if (failed.length > 0) return {status: 'fail', reason: failed.join('; '), metrics}
  if (unreached.length > 0 || right.outcome !== 'pushed' || right.uploaded === 0 || stale.status !== 409) {
    const names = unreached.map((one) => one.name).join(',')
    const reason = `unattributed: unreached=${names} right-client=${right.outcome}/${right.uploaded} stale-swap=${stale.status}/${stale.outcome}`
    return {status: 'cannot-decide', reason, metrics}
  }
  return {status: 'pass', reason: null, metrics}
}

async function decided(hosted: Hosted, project: string, planted: string, batched: boolean): Promise<Verdict> {
  const source = planted ? `stand-in:${planted}` : 'server: audit rows ingress.refused, sum of after'
  const counterFor = () => (planted ? standIn(hosted, project, planted, batched) : Promise.resolve(null))
  return judge(await measure(hosted, project, counterFor), source)
}

async function pooled<T>(jobs: (() => Promise<T>)[], width: number): Promise<T[]> {
  const done: T[] = []
  let next = 0
  const worker = async (): Promise<void> => {
    const at = next
    const job = jobs[at]
    if (!job) return
    next += 1
    done[at] = await job()
    await worker()
  }
  await Promise.all(Array.from({length: width}, worker))
  return done
}

async function selfTested(hosted: Hosted): Promise<Verdict> {
  const jobs = [CLEAN, ...Object.keys(FAULTS)].flatMap((planted) =>
    [true, false].map((batched) => async () => {
      const scenario = batched ? planted : `${planted}-without-batch`
      return {planted, scenario, verdict: await decided(hosted, `self-${scenario}`, planted, batched)}
    }),
  )
  const runs = await pooled(jobs, 4)
  const surprised = runs.filter(({planted, verdict}) => {
    const expected = FAULTS[planted]
    return expected ? verdict.status !== 'fail' || !expected.test(verdict.reason ?? '') : verdict.status !== 'pass'
  })
  const scenarios = Object.fromEntries(runs.map(({scenario, verdict}) => [scenario, [verdict.status, verdict.reason]]))
  const metrics = {sut_kind: 'stand-in', scenarios}
  return surprised.length === 0
    ? {status: 'pass', reason: 'stand-in: a self-test of the gate, the counter of the product was not read', metrics}
    : {status: 'fail', reason: `self-test: ${surprised.map((one) => one.scenario).join(',')}`, metrics}
}

async function faulted(hosted: Hosted): Promise<Verdict> {
  const verdict = await decided(hosted, 'ingress', fault, true)
  if (verdict.status !== 'pass') return verdict
  return {...verdict, status: 'cannot-decide', reason: `planted-fault-not-caught: ${fault}`}
}

async function main(): Promise<Verdict> {
  const scratch = join(work, 'ingress-server')
  for (const dir of [scratch, join(work, 'ingress-scratch')]) rmSync(dir, {recursive: true, force: true})
  mkdirSync(scratch, {recursive: true})
  const hosted = await startHosted(scratch, api)
  try {
    if (selfTest) return await selfTested(hosted)
    return fault ? await faulted(hosted) : await decided(hosted, 'ingress', '', true)
  } finally {
    await hosted.stop()
  }
}

const verdict = await main().catch(
  (error: unknown): Verdict => ({
    status: 'cannot-decide',
    reason: `infra: ${(error instanceof Error ? error.message : String(error)).slice(0, 500)}`,
    metrics: {},
  }),
)
const rev = /^[0-9a-f]{7,40}$/.test(values.rev ?? '') ? values.rev : null
process.stdout.write(
  `${JSON.stringify({
    v: 1,
    rig: 'V-22',
    status: verdict.status,
    reason: verdict.reason,
    metrics: verdict.metrics,
    thresholds: {
      countedRowsPerPlant: 1,
      countedBytesPerPlant: 'the bytes of the planted request',
      rightClientCountedRows: 0,
      ordinaryRefusalCountedRows: 0,
      plantsAccepted: 0,
      plantsKept: 0,
    },
    sut: {bin: api, rev},
    seed: null,
  })}\n`,
)
process.exitCode = {pass: 0, fail: 1, 'cannot-decide': 3}[verdict.status]
