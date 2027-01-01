import {mkdirSync, readFileSync, rmSync} from 'node:fs'
import {createServer} from 'node:http'
import {join} from 'node:path'
import {parseArgs} from 'node:util'
import {
  CODE,
  PROMPT,
  commitAll,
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
const FAULTS = ['stuck-at-zero', 'off-by-one', 'misses-a-class', 'counts-the-right-client', 'accepts-a-violation']
const NEVER_SYNCED = ['line-map', 'claim-lines', 'verdict-detail', 'surface', 'receipt']
const CAS_FIELDS = ['v', 'expected', 'next', 'closure', 'promised', 'decisions', 'reason', 'reset', 'records']
const SECRET = 'aws_access_key_id = AKIAIOSFODNN7EXAMPLE\n'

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
if (!napl || !sync || !api || !work || (fault && !FAULTS.includes(fault))) {
  process.stderr.write(
    `usage: canary-ingress.ts --napl <bin> --sync <bin> --api <bin> --work <dir> [--rev <sha>] [--self-test] [--fault ${FAULTS.join('|')}]\n`,
  )
  process.exit(2)
}

type Reading = {rows: number; bytes: number | null}
type Counter = {url: string; read: () => Promise<Reading>; close: () => void}
type Sent = {status: number; outcome: string; stored: boolean}
type Violation = {name: string; bytes: number; send: () => Promise<Sent>}
type Planted = {name: string; bytes: number; countedBytes: number | null; countedRows: number} & Sent
type Right = {outcome: string; uploaded: number; countedBytes: number | null; countedRows: number}
type Verdict = {status: 'pass' | 'fail' | 'cannot-decide'; reason: string | null; metrics: Record<string, unknown>}
type Rig = {project: string; token: string; counter: Counter; here: Machine; head: string}

async function serverCounter(hosted: Hosted, project: string): Promise<Counter> {
  const query = `select count(*) from audit where project = '${project}' and action = 'ingress.refused'`
  return {
    url: hosted.url,
    read: async () => ({rows: Number(await hosted.sql(query)), bytes: null}),
    close: () => undefined,
  }
}

function never(method: string, path: string, body: Buffer, code: Set<string>, approved: Set<string>): string {
  const name = /\/objects\/([0-9a-f]{64})/.exec(path)?.[1]
  if (method === 'PUT' && name) {
    const newline = body.indexOf('\n')
    const kind = body.subarray(0, newline).toString().split(' ')[1] ?? ''
    if (NEVER_SYNCED.includes(kind)) return kind
    if (kind === 'blob' && code.has(name)) return 'code'
    return kind === 'proposal' && !approved.has(name) ? 'draft' : ''
  }
  const reference = /\/refs\/(.+):cas$/.exec(path)?.[1]
  if (method === 'POST' && reference) {
    if (!/^(branches|proposals)\//.test(reference)) return 'ref-name'
    return Object.keys(parse(body.toString())).some((field) => !CAS_FIELDS.includes(field)) ? 'field' : ''
  }
  const policy = record(parse(body.toString())['policy'])
  return method === 'PUT' && path.endsWith('/policy') && policy['rawSync'] === true ? 'raw-sync' : ''
}

function learn(body: Buffer, code: Set<string>, approved: Set<string>): void {
  const newline = body.indexOf('\n')
  const kind = body.subarray(0, newline).toString().split(' ')[1]
  const payload = parse(body.subarray(newline + 1).toString())
  if (kind === 'tree') {
    const entries = Array.isArray(payload['entries']) ? payload['entries'].map(record) : []
    for (const entry of entries) if (entry['kind'] === 'file') code.add(text(entry['hash']))
  }
  if (kind === 'decision' && payload['outcome'] === 'approved') approved.add(text(record(payload['subject'])['id']))
}

async function standIn(hosted: Hosted, planted: string): Promise<Counter> {
  const reading = {rows: 0, bytes: 0}
  const code = new Set<string>()
  const approved = new Set<string>()
  const count = (bytes: number, kind: string) => {
    if (planted === 'stuck-at-zero' || (planted === 'misses-a-class' && kind === 'line-map')) return
    reading.rows += 1
    reading.bytes += planted === 'off-by-one' ? bytes + 1 : bytes
  }
  const relay = createServer((request, response) => {
    const chunks: Buffer[] = []
    request.on('data', (chunk: Buffer) => chunks.push(chunk))
    request.on('end', async () => {
      const body = Buffer.concat(chunks)
      const method = request.method ?? 'GET'
      const path = request.url ?? '/'
      const violation = never(method, path, body, code, approved)
      if (violation) count(body.length, violation)
      if (violation && !(planted === 'accepts-a-violation' && violation === 'code')) {
        response.writeHead(422, {'content-type': 'application/json'})
        return response.end(JSON.stringify({outcome: 'ingress-refused'}))
      }
      const headers = new Headers()
      for (const name of ['authorization', 'content-type', 'napl-client']) {
        const value = request.headers[name]
        if (typeof value === 'string') headers.set(name, value)
      }
      const signal = AbortSignal.timeout(WAIT_MILLIS)
      const answer = await fetch(`${hosted.url}${path}`, {
        method,
        headers,
        signal,
        body: body.length ? body : undefined,
      })
      const said = Buffer.from(await answer.arrayBuffer())
      const outcome = text(parse(said.toString())['outcome'])
      if (['secret-detected', 'draft-not-syncable', 'promised-uploaded'].includes(outcome)) count(body.length, outcome)
      if (method === 'PUT' && answer.ok && path.includes('/objects/')) {
        learn(body, code, approved)
        if (planted === 'counts-the-right-client') count(body.length, 'right')
      }
      response.writeHead(answer.status, {'content-type': answer.headers.get('content-type') ?? 'application/json'})
      response.end(said)
    })
  })
  await new Promise<void>((resolve) => relay.listen(0, '127.0.0.1', () => resolve()))
  const address = relay.address()
  const port = typeof address === 'object' && address ? address.port : 0
  return {
    url: `http://127.0.0.1:${port}`,
    read: async () => ({...reading}),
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
): Promise<Sent> {
  const headers = {authorization: `Bearer ${rig.token}`, 'content-type': kind}
  const signal = AbortSignal.timeout(WAIT_MILLIS)
  const answer = await fetch(`${rig.counter.url}/v1/p/${rig.project}/${route}`, {method, headers, signal, body})
  const said = parse(await answer.text())
  return {status: answer.status, outcome: text(said['outcome']) || (answer.ok ? 'accepted' : ''), stored: answer.ok}
}

function object(rig: Rig, name: string, made: {name: string; bytes: Buffer}): Violation {
  return {name, bytes: made.bytes.length, send: () => send(rig, 'PUT', `objects/${made.name}`, made.bytes)}
}

function swap(rig: Rig, name: string, reference: string, extra: Record<string, unknown>): Violation {
  const body = Buffer.from(
    JSON.stringify({v: 1, expected: rig.head, next: rig.head, closure: [], reason: 'canary', ...extra}),
  )
  return {name, bytes: body.length, send: () => send(rig, 'POST', `refs/${reference}:cas`, body, 'application/json')}
}

async function draftObject(rig: Rig): Promise<{name: string; bytes: Buffer}> {
  const id = await propose(napl, rig.here, 'A draft rule nobody approved.')
  await tool(napl, rig.here, ['proposal', 'share', id])
  const name = proposalObject(rig.here, id)
  const payload = (await tool(napl, rig.here, ['cat-file', name])).stdout
  const made = [payload, payload.replace(/\n$/, '')].map((one) => envelope('proposal', one))
  const found = made.find((one) => one.name === name)
  if (!found) throw new Error(`infra: napl cat-file did not give back the draft proposal ${name}`)
  return found
}

async function violations(rig: Rig): Promise<Violation[]> {
  const code = envelope('blob', readFileSync(join(rig.here.ws, CODE)))
  const codeBlob: Violation = {
    name: 'code-blob',
    bytes: code.bytes.length,
    send: async () => {
      const uploaded = await send(rig, 'PUT', `objects/${code.name}`, code.bytes)
      if (!uploaded.stored) return uploaded
      const moved = await swap(rig, 'code-blob', 'branches/main', {promised: [code.name]}).send()
      return {status: uploaded.status, outcome: `uploaded,then-${moved.outcome}`, stored: true}
    },
  }
  const policy = Buffer.from(JSON.stringify({policy: {v: 1, rawSync: true}}))
  return [
    object(rig, 'line-map', envelope('line-map', '{"v":1,"lines":["pub fn total"]}\n')),
    object(rig, 'verdict-detail', envelope('verdict-detail', '{"v":1,"evidence":"pub fn total"}\n')),
    codeBlob,
    object(rig, 'draft-proposal', await draftObject(rig)),
    swap(rig, 'ref-name', 'transcripts/session', {}),
    swap(rig, 'unknown-field', 'branches/main', {prompt: 'a raw prompt that must not travel'}),
    {
      name: 'raw-sync-policy',
      bytes: policy.length,
      send: () => send(rig, 'PUT', 'policy', policy, 'application/json'),
    },
    swap(rig, 'raw-sync-field', 'branches/main', {rawSync: true}),
    object(rig, 'secret-object', envelope('blob', SECRET)),
    swap(rig, 'secret-reason', 'branches/main', {reason: SECRET.trim()}),
  ]
}

const spent = (before: Reading, after: Reading): {countedBytes: number | null; countedRows: number} => ({
  countedRows: after.rows - before.rows,
  countedBytes: after.bytes === null || before.bytes === null ? null : after.bytes - before.bytes,
})

async function rightClient(rig: Rig): Promise<Right> {
  const before = await rig.counter.read()
  const id = await propose(napl, rig.here, 'A quote may carry a discount.')
  await tool(napl, rig.here, ['proposal', 'share', id])
  forgeIntoStore(rig.here, id, 'author@example.org', 'tty')
  put(rig.here.ws, PROMPT, draftResult(rig.here, id))
  put(rig.here.ws, CODE, `${readFileSync(join(rig.here.ws, CODE), 'utf8')}pub const DISCOUNT: u32 = 1;\n`)
  await land(napl, rig.here, 'approved work')
  await propose(napl, rig.here, 'A draft that stays on this machine.')
  const said = await push(sync, rig.here, rig.counter.url, rig.token)
  const uploaded = Number(said.body['uploaded'] ?? 0)
  return {outcome: text(said.body['outcome']), uploaded, ...spent(before, await rig.counter.read())}
}

async function measure(hosted: Hosted, project: string, counterFor: (project: string) => Promise<Counter>) {
  const token = await hosted.provision(project)
  const counter = await counterFor(project)
  try {
    const here = machine(join(work, 'ingress-scratch'), project)
    await workspace(napl, here)
    link(here, counter.url, project)
    await commitAll(here, 'link')
    const seedBefore = await counter.read()
    const seed = await push(sync, here, counter.url, token)
    if (seed.body['outcome'] !== 'pushed') throw new Error(`infra: the first push of ${project}: ${seed.stdout}`)
    const seeding = spent(seedBefore, await counter.read())
    const rig = {project, token, counter, here, head: text(seed.body['to'])}
    const planted: Planted[] = []
    for (const one of await violations(rig)) {
      const before = await counter.read()
      const sent = await one.send()
      planted.push({name: one.name, bytes: one.bytes, ...sent, ...spent(before, await counter.read())})
    }
    return {planted, seeding, right: await rightClient(rig)}
  } finally {
    counter.close()
  }
}

function named(list: Planted[]): string {
  return list.map((one) => one.name).join(',')
}

function judge(run: Awaited<ReturnType<typeof measure>>, source: string): Verdict {
  const {planted, seeding, right} = run
  const unreached = planted.filter((one) => [401, 403, 404].includes(one.status) || one.status >= 500)
  const reached = planted.filter((one) => !unreached.includes(one))
  const wrong = reached.filter((one) => one.countedBytes !== one.bytes)
  const stored = reached.filter((one) => one.stored)
  const rightCounted = [seeding, right].some((one) => one.countedRows > 0 || (one.countedBytes ?? 0) !== 0)
  const failed = [
    reached.some((one) => one.countedBytes === null)
      ? 'no-byte-counter: the server records no byte figure for ingress'
      : '',
    wrong.length > 0 ? `not-counted-by-its-bytes:${named(wrong)}` : '',
    wrong.some((one) => one.countedRows === 0)
      ? `not-counted-at-all:${named(wrong.filter((one) => one.countedRows === 0))}`
      : '',
    stored.length > 0 ? `never-sent-class-accepted:${named(stored)}` : '',
    rightCounted ? 'the-right-client-is-counted' : '',
  ].filter((part) => part !== '')
  const metrics = {
    counter: source,
    planted,
    seeding,
    right,
    classes: planted.length,
    countedByBytes: planted.length - wrong.length - unreached.length,
    countedAsRows: planted.filter((one) => one.countedRows > 0).length,
  }
  if (failed.length > 0) return {status: 'fail', reason: failed.join('; '), metrics}
  if (unreached.length > 0 || right.outcome !== 'pushed' || right.uploaded === 0) {
    const reason = `unattributed: unreached=${named(unreached)} right-client=${right.outcome}/${right.uploaded}`
    return {status: 'cannot-decide', reason, metrics}
  }
  return {status: 'pass', reason: null, metrics}
}

async function decided(hosted: Hosted, project: string, planted: string): Promise<Verdict> {
  const source = planted ? `stand-in:${planted}` : 'server: audit rows ingress.refused, no byte figure'
  const counterFor = (name: string) => (planted ? standIn(hosted, planted) : serverCounter(hosted, name))
  return judge(await measure(hosted, project, counterFor), source)
}

async function selfTested(hosted: Hosted): Promise<Verdict> {
  const runs = await Promise.all(
    [CLEAN, ...FAULTS].map(async (planted) => ({planted, verdict: await decided(hosted, `self-${planted}`, planted)})),
  )
  const surprised = runs.filter(({planted, verdict}) => verdict.status !== (planted === CLEAN ? 'pass' : 'fail'))
  const scenarios = Object.fromEntries(runs.map(({planted, verdict}) => [planted, [verdict.status, verdict.reason]]))
  const metrics = {sut_kind: 'stand-in', scenarios}
  return surprised.length === 0
    ? {status: 'pass', reason: 'stand-in: a self-test of the gate, the counter of the product was not read', metrics}
    : {status: 'fail', reason: `self-test: ${surprised.map((one) => one.planted).join(',')}`, metrics}
}

async function faulted(hosted: Hosted): Promise<Verdict> {
  const verdict = await decided(hosted, 'ingress', fault)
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
    return fault ? await faulted(hosted) : await decided(hosted, 'ingress', '')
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
      countedBytesPerPlant: 'the bytes of the planted request',
      rightClientCountedBytes: 0,
      plantsAccepted: 0,
    },
    sut: {bin: api, rev},
    seed: null,
  })}\n`,
)
process.exitCode = {pass: 0, fail: 1, 'cannot-decide': 3}[verdict.status]
