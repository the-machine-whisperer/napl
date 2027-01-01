import {spawn, type ChildProcess} from 'node:child_process'
import {createServer, type Server} from 'node:http'
import {database, freePort, provider, type Database} from './retention-erasure-db.ts'
import {
  canary,
  executable,
  isRecord,
  judged,
  message,
  must,
  parse,
  record,
  sha256,
  text,
  undecided,
  type Json,
  type Part,
} from './retention-erasure-lib.ts'

type Answer = {status: number; body: Json; bytes: Buffer; cookie: string}
type Person = {name: string; access: string; refresh: string}
type Column = {schema: string; table: string; column: string; type: string}
type Row = {table: string; value: Json}
type Credential = {what: string; status: () => Promise<number>}
type Pushed = {snapshot: string; objects: Map<string, Buffer>; excerpt: string}
type Served = {
  url: string
  db: Database
  env: Record<string, string>
  bucket: Map<string, Buffer>
  operator: (args: string[]) => Promise<string>
  stop: () => Promise<void>
}

const ERASED = 'zed.erasable@rig.invalid'
const SECOND = 'alice.second@rig.invalid'
const THIRD = 'carol.third@rig.invalid'
const FOURTH = 'dave.fourth@rig.invalid'
const PROJECTS = ['p-a', 'p-b']
const TEXTUAL = /^(text|character|json|jsonb|bytea|citext|name)/

function bucketServer(held: Map<string, Buffer>): Server {
  return createServer((request, response) => {
    const key = (request.url ?? '').split('?')[0] ?? ''
    const chunks: Buffer[] = []
    request.on('data', (chunk: Buffer) => chunks.push(chunk))
    request.on('end', () => {
      if (request.method === 'PUT') {
        if (held.has(key) && request.headers['if-none-match'] === '*') return response.writeHead(412).end()
        held.set(key, Buffer.concat(chunks))
        return response.writeHead(200).end()
      }
      if (request.method === 'DELETE') {
        held.delete(key)
        return response.writeHead(204).end()
      }
      const found = held.get(key)
      return found ? response.writeHead(200).end(found) : response.writeHead(404).end()
    })
  })
}

async function start(api: string, db: Database, scratch: string): Promise<Served> {
  const bucket = new Map<string, Buffer>()
  const s3 = bucketServer(bucket)
  await new Promise<void>((resolve) => s3.listen(0, '127.0.0.1', () => resolve()))
  const address = s3.address()
  const s3Port = typeof address === 'object' && address ? address.port : 0
  const env = {
    PATH: process.env['PATH'] ?? '/usr/bin:/bin',
    LC_ALL: 'C',
    HOME: scratch,
    SYNC_CAS_DATABASE_URL: `postgres://napl_sync_service:svc-password@127.0.0.1:${db.port}/napl_sync`,
    SYNC_CAS_ADMIN_DATABASE_URL: `postgres://napl@127.0.0.1:${db.port}/napl_sync`,
    SYNC_CAS_S3_ENDPOINT: `http://127.0.0.1:${s3Port}`,
    SYNC_CAS_S3_BUCKET: 'napl-objects',
    SYNC_CAS_S3_ACCESS_KEY: 'rig',
    SYNC_CAS_S3_SECRET_KEY: 'rig-secret',
  }
  const operator = async (args: string[]) => (await must(api, args, {cwd: scratch, env})).trim()
  let child: ChildProcess | undefined
  const stop = async () => {
    child?.kill('SIGKILL')
    s3.closeAllConnections()
    s3.close()
  }
  try {
    await operator(['migrate'])
    const port = await freePort()
    const url = `http://127.0.0.1:${port}`
    child = spawn(api, ['serve', '--listen', `127.0.0.1:${port}`, '--public-url', url], {env, stdio: 'ignore'})
    for (let attempt = 0; ; attempt += 1) {
      const up = await fetch(`${url}/healthz`).then(
        (answer) => answer.ok,
        () => false,
      )
      if (up) break
      if (attempt > 300 || child.exitCode !== null) throw new Error('setup: the server never answered')
      await new Promise((resolve) => setTimeout(resolve, 100))
    }
    return {url, db, env, bucket, operator, stop}
  } catch (error) {
    await stop()
    throw error
  }
}

async function ask(
  url: string,
  method: string,
  options: {token?: string; json?: unknown; body?: Buffer | string; headers?: Record<string, string>} = {},
): Promise<Answer> {
  const headers: Record<string, string> = {...options.headers}
  if (options.token !== undefined) headers['authorization'] = `Bearer ${options.token}`
  if (options.json !== undefined) headers['content-type'] = 'application/json'
  const body = options.json === undefined ? options.body : JSON.stringify(options.json)
  const answer = await fetch(url, {
    method,
    headers,
    body: typeof body === 'string' || body === undefined ? body : new Uint8Array(body),
    redirect: 'manual',
    signal: AbortSignal.timeout(30_000),
  })
  const bytes = Buffer.from(await answer.arrayBuffer())
  const cookie = (answer.headers.get('set-cookie') ?? '').split(';')[0] ?? ''
  return {status: answer.status, body: parse(bytes.toString('utf8')), bytes, cookie}
}

async function expect(answer: Promise<Answer>, allowed: number[], what: string): Promise<Answer> {
  const got = await answer
  if (!allowed.includes(got.status)) {
    throw new Error(`setup: ${what} answered ${got.status}: ${got.bytes.toString('utf8').slice(0, 300)}`)
  }
  return got
}

async function deviceCode(server: Served): Promise<{device: string; user: string}> {
  const got = await expect(ask(`${server.url}/v1/auth/device`, 'POST', {json: {client: 'napl-sync'}}), [200], 'device')
  return {device: text(got.body['deviceCode']), user: text(got.body['userCode'])}
}

async function signIn(server: Served, name: string): Promise<Person> {
  const code = await deviceCode(server)
  await server.operator(['approve', code.user, '--principal', name])
  const got = await expect(
    ask(`${server.url}/v1/auth/token`, 'POST', {json: {deviceCode: code.device}}),
    [200],
    'token',
  )
  return {name, access: text(got.body['accessToken']), refresh: text(got.body['refreshToken'])}
}

function canonical(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(canonical)
  if (!isRecord(value)) return value
  return Object.fromEntries(
    Object.keys(value)
      .toSorted()
      .map((key) => [key, canonical(value[key])]),
  )
}

function envelope(kind: string, payload: Buffer): {name: string; bytes: Buffer} {
  const bytes = Buffer.concat([Buffer.from(`napl-store ${kind} v1 ${payload.length}\n`), payload])
  return {name: sha256(bytes), bytes}
}

function framed(kind: string, value: Json): {name: string; bytes: Buffer} {
  return envelope(kind, Buffer.from(`${JSON.stringify(canonical(value))}\n`))
}

async function push(
  server: Served,
  person: Person,
  project: string,
  label: string,
  parent: string | null,
): Promise<Pushed> {
  const prompt = envelope('blob', Buffer.from(`prompt ${label}`))
  const span = {byteStart: 0, byteEnd: 0, lineStart: 1, lineEnd: 1}
  const atom = {atomIndex: 0, contentHash: sha256(label), ...span}
  const index = framed('block-index', {segVersion: 1, atoms: [atom], subSpans: []})
  const state = framed('module-state', {promptBlob: prompt.name, blockIndex: index.name, targets: {}})
  const event = framed('event', {
    parents: [],
    module: 'm',
    ordinal: 1,
    timestamp: 't',
    engine: 'e',
    payload: {kind: 'move', fields: {context: label}},
  })
  const snapshot = framed('snapshot', {
    parents: parent === null ? [] : [parent],
    seq: 1,
    root: {[label]: {moduleState: state.name, eventHead: event.name}},
  })
  const excerpt = canary(`excerpt-${label}`)
  const proposal = framed('proposal', {
    v: 1,
    base: snapshot.name,
    module: 'm',
    ops: [],
    attribution: [],
    disposition: 'amended',
    rationale: `r ${label}`,
    promptRefs: [{id: `01J${label}`, hmac: 'h', harness: 'claude-code', session: 's', excerpt}],
  })
  const decision = framed('decision', {
    v: 1,
    subject: {kind: 'proposal', id: proposal.name},
    outcome: 'approved',
    principal: {local: person.name},
    surface: 'tty',
    at: '2026-12-19T00:00:00Z',
  })
  const objects = [prompt, index, state, event, snapshot, decision, proposal]
  const base = `${server.url}/v1/p/${project}`
  for (const object of objects) {
    await expect(
      ask(`${base}/objects/${object.name}`, 'PUT', {token: person.access, body: object.bytes}),
      [200, 201],
      `upload of ${label}`,
    )
  }
  const branch = {expected: parent, next: snapshot.name, closure: [snapshot.name], decisions: [decision.name]}
  await expect(
    ask(`${base}/refs/branches/main:cas`, 'POST', {token: person.access, json: branch}),
    [200],
    `move of main by ${label}`,
  )
  const offered = {expected: null, next: proposal.name, closure: [proposal.name], decisions: [decision.name]}
  await expect(
    ask(`${base}/refs/proposals/pr-${label}:cas`, 'POST', {token: person.access, json: offered}),
    [200],
    `proposal ref of ${label}`,
  )
  return {snapshot: snapshot.name, objects: new Map(objects.map((one) => [one.name, one.bytes])), excerpt}
}

async function webLink(server: Served, person: Person): Promise<string> {
  const got = await expect(
    ask(`${server.url}/v1/auth/web-links`, 'POST', {token: person.access, json: {}}),
    [200],
    'web link',
  )
  return text(got.body['url'])
}

function redeem(server: Served, link: string): Promise<Answer> {
  const token = new URL(link).searchParams.get('token') ?? ''
  return ask(`${server.url}/app/sign-in`, 'POST', {
    body: `token=${token}`,
    headers: {'content-type': 'application/x-www-form-urlencoded', 'sec-fetch-site': 'same-origin'},
  })
}

async function browser(server: Served, person: Person): Promise<string> {
  const got = await redeem(server, await webLink(server, person))
  if (got.status !== 303 || got.cookie === '') throw new Error(`setup: browser sign-in answered ${got.status}`)
  return got.cookie
}

async function invite(server: Served, by: Person, project: string, principal: string, role: string): Promise<string> {
  const got = await expect(
    ask(`${server.url}/v1/p/${project}/invitations`, 'POST', {token: by.access, json: {principal, role}}),
    [200],
    `invitation of ${principal}`,
  )
  return text(got.body['url'])
}

async function grant(server: Served, by: Person): Promise<string> {
  const got = await expect(
    ask(`${server.url}/v1/p/p-a/tokens`, 'POST', {token: by.access, json: {role: 'ci'}}),
    [200],
    'token',
  )
  return text(got.body['token'])
}

async function columnsOf(db: Database): Promise<Column[]> {
  const out = await db.sql(
    `select n.nspname, c.relname, a.attname, format_type(a.atttypid, a.atttypmod)
     from pg_attribute a join pg_class c on c.oid = a.attrelid join pg_namespace n on n.oid = c.relnamespace
     where c.relkind in ('r', 'p', 'm') and a.attnum > 0 and not a.attisdropped
       and n.nspname not like 'pg\\_%' and n.nspname <> 'information_schema'
     order by 1, 2, 3;`,
  )
  return out
    .split('\n')
    .filter((line) => line !== '')
    .map((line) => {
      const [schema = '', table = '', column = '', type = ''] = line.split('|')
      return {schema, table, column, type}
    })
}

async function hits(db: Database, columns: Column[], needle: string): Promise<Map<string, number>> {
  const plain = needle.toLowerCase().replaceAll("'", "''")
  const hex = Buffer.from(needle).toString('hex')
  const queries = columns.map((one) => {
    const value = `lower("${one.column}"::text)`
    return `select '${one.schema}.${one.table}.${one.column}', count(*) from "${one.schema}"."${one.table}" where position('${plain}' in ${value}) > 0 or position('${hex}' in ${value}) > 0 having count(*) > 0`
  })
  const out = await db.sql(`${queries.join('\nunion all\n')};`)
  return new Map(
    out
      .split('\n')
      .filter((line) => line !== '')
      .map((line) => {
        const [column = '', count = '0'] = line.split('|')
        return [column, Number(count)]
      }),
  )
}

async function rowsOf(db: Database, columns: Column[]): Promise<Row[]> {
  const tables = [...new Set(columns.map((one) => `${one.schema}.${one.table}`))]
  const queries = tables.map((table) => {
    const [schema = '', name = ''] = table.split('.')
    return `select '${table}', to_jsonb(t)::text from "${schema}"."${name}" t`
  })
  const out = await db.sql(`${queries.join('\nunion all\n')};`)
  return out
    .split('\n')
    .filter((line) => line !== '')
    .map((line) => {
      const split = line.indexOf('|')
      return {table: line.slice(0, split), value: parse(line.slice(split + 1))}
    })
}

function names(row: Row, needle: string): boolean {
  return JSON.stringify(row.value).toLowerCase().includes(needle)
}

function replaced(value: unknown, name: string, id: string): unknown {
  if (typeof value === 'string') {
    return value.replaceAll(`principal:${name}`, `principal:erased-${id}`).replaceAll(name, `erased:${id}`)
  }
  if (Array.isArray(value)) return value.map((one) => replaced(one, name, id))
  if (!isRecord(value)) return value
  return Object.fromEntries(Object.entries(value).map(([key, one]) => [key, replaced(one, name, id)]))
}

function auditMisses(before: Row[], after: Row[], id: string): {misses: string[]; rewritten: number} {
  const audit = (rows: Row[]) => rows.filter((row) => row.table === 'public.audit').map((row) => row.value)
  const now = new Map(audit(after).map((row) => [row['seq'], row]))
  const misses = audit(before).flatMap((row) => {
    const found = now.get(row['seq'])
    if (found === undefined) return [`audit row ${String(row['seq'])} (${text(row['action'])}) is gone`]
    const wanted = JSON.stringify(replaced(row, ERASED, id))
    if (JSON.stringify(found) === wanted) return []
    return [
      `audit row ${String(row['seq'])} (${text(row['action'])}) differs beyond the tombstone: ${JSON.stringify(found).slice(0, 200)}`,
    ]
  })
  const rewritten = audit(before).filter((row) => JSON.stringify(row).includes(ERASED)).length
  return {misses, rewritten}
}

function eraseRows(before: Row[], after: Row[], tombstone: string): {misses: string[]; projects: string[]} {
  const affected = new Set(
    before
      .filter((row) => names(row, ERASED) && text(row.value['project']) !== '')
      .map((row) => text(row.value['project'])),
  )
  const seen = new Set(before.filter((row) => row.table === 'public.audit').map((row) => row.value['seq']))
  const added = after.filter((row) => row.table === 'public.audit' && !seen.has(row.value['seq']))
  const misses = added
    .filter((row) => row.value['action'] !== 'erase' || row.value['target'] !== tombstone)
    .map((row) => `a new audit row is no erase row naming only the tombstone: ${JSON.stringify(row.value)}`)
  const projects = added.map((row) => text(row.value['project'])).toSorted()
  if (JSON.stringify(projects) !== JSON.stringify([...affected].toSorted())) {
    misses.push(`erase rows are for [${projects}] and the affected projects are [${[...affected].toSorted()}]`)
  }
  return {misses, projects}
}

function secondPerson(before: Row[], after: Row[], id: string): {misses: string[]; before: number; after: number} {
  const key = (row: Row) => `${row.table} ${JSON.stringify(row.value)}`
  const own = before.filter((row) => names(row, SECOND) && !names(row, ERASED))
  const shared = before
    .filter((row) => names(row, SECOND) && names(row, ERASED))
    .map((row) => key({table: row.table, value: record(replaced(row.value, ERASED, id))}))
  const now = after.filter((row) => names(row, SECOND))
  const left = now.map(key)
  const missing = own.map(key).filter((one) => {
    const at = left.indexOf(one)
    if (at < 0) return true
    left.splice(at, 1)
    return false
  })
  const extra = left.filter((one) => !shared.includes(one))
  const misses = [
    ...missing.map((one) => `a row of the second person changed or went: ${one.slice(0, 200)}`),
    ...extra.map((one) => `a row naming the second person is new: ${one.slice(0, 200)}`),
  ]
  return {misses, before: own.length, after: now.length}
}

function digests(bucket: Map<string, Buffer>): string {
  return JSON.stringify([...bucket].map(([key, bytes]) => [key, sha256(bytes)]).toSorted())
}

async function statuses(credentials: Credential[]): Promise<[string, number][]> {
  const found: [string, number][] = []
  for (const one of credentials) found.push([one.what, await one.status()])
  return found
}

async function judge(server: Served, api: string): Promise<Part> {
  const {db, url} = server
  for (const [at, project] of PROJECTS.entries()) {
    await server.operator(['provision', '--project', project, '--org', at === 0 ? 'acme' : 'beta', '--owner', SECOND])
  }
  const alice = await signIn(server, SECOND)
  let zed = await signIn(server, ERASED)
  const memberOf = async (project: string, role: string) =>
    expect(
      ask(`${url}/v1/p/${project}/members/${ERASED}`, 'PUT', {token: alice.access, json: {role}}),
      [200, 201, 204],
      `membership of ${project}`,
    )
  await memberOf('p-a', 'owner')
  await memberOf('p-b', 'contributor')

  const first = await push(server, alice, 'p-a', 'alice', null)
  const second = await push(server, zed, 'p-a', 'zed', first.snapshot)
  const third = await push(server, zed, 'p-b', 'zedbee', null)
  const pushed = [second, third]

  await invite(server, zed, 'p-a', THIRD, 'contributor')
  await invite(server, alice, 'p-a', FOURTH, 'contributor')
  const invitationLink = await invite(server, alice, 'p-b', ERASED, 'contributor')
  const zedGrant = await grant(server, zed)
  const aliceGrant = await grant(server, alice)
  await expect(
    ask(`${url}/v1/p/p-a/policy`, 'PUT', {
      token: zed.access,
      json: {policy: {v: 1, review: {approvers: ['author', `principal:${ERASED}`]}}},
    }),
    [200],
    'policy',
  )

  const zedCookie = await browser(server, zed)
  const aliceCookie = await browser(server, alice)
  const unusedLink = await webLink(server, zed)
  const approvedByOperator = await deviceCode(server)
  await server.operator(['approve', approvedByOperator.user, '--principal', ERASED])
  const approvedByThemselves = await deviceCode(server)
  await expect(
    ask(`${url}/v1/auth/device/approve`, 'POST', {token: zed.access, json: {userCode: approvedByThemselves.user}}),
    [200, 204],
    'approval of a terminal',
  )
  await ask(`${url}/v1/auth/device/approve`, 'POST', {token: zed.access, json: {userCode: 'BCDF-GHJK'}})

  const rotated = await expect(
    ask(`${url}/v1/auth/refresh`, 'POST', {json: {refreshToken: zed.refresh}}),
    [200],
    'refresh',
  )
  zed = {name: ERASED, access: text(rotated.body['accessToken']), refresh: text(rotated.body['refreshToken'])}

  const page = async (cookie: string) => (await ask(`${url}/app`, 'GET', {headers: {cookie}})).status
  const bearer = async (path: string, token: string) => (await ask(`${url}${path}`, 'GET', {token})).status
  const credentials: Credential[] = [
    {what: 'terminal access token', status: () => bearer('/v1/auth/me', zed.access)},
    {what: 'grant token they minted', status: () => bearer('/v1/p/p-a/refs', zedGrant)},
    {what: 'browser session', status: () => page(zedCookie)},
  ]
  const links: Credential[] = [
    {what: 'unused web link', status: async () => (await ask(unusedLink, 'GET')).status},
    {what: 'invitation for them', status: async () => (await ask(invitationLink, 'GET')).status},
  ]
  const others: Credential[] = [
    {what: 'access token of the second person', status: () => bearer('/v1/auth/me', alice.access)},
    {what: 'grant token of the second person', status: () => bearer('/v1/p/p-a/refs', aliceGrant)},
    {what: 'browser session of the second person', status: () => page(aliceCookie)},
  ]
  const live = await statuses([...credentials, ...links, ...others])
  const asleep = live.filter(([, status]) => status !== 200)
  if (asleep.length > 0) throw new Error(`setup: a credential was not live before the erasure: ${asleep}`)

  const columns = await columnsOf(db)
  const before = await rowsOf(db, columns)
  const nameBefore = await hits(db, columns, ERASED)
  const bucketBefore = digests(server.bucket)
  const promptRefsBefore = before.filter(
    (row) => row.table === 'public.prompt_refs' && row.value['principal'] === ERASED,
  ).length
  const reached = new Set([...nameBefore.keys()].map((column) => column.split('.')[1]))
  const unreached = [
    'members',
    'grants',
    'sessions',
    'refresh_tokens',
    'device_codes',
    'web_sessions',
    'web_links',
    'invitations',
    'objects',
    'decisions',
    'decision_uploads',
    'prompt_refs',
    'refs',
    'policies',
    'audit',
    'principals',
  ].filter((table) => !reached.has(table))
  if (unreached.length > 0) throw new Error(`setup: the person is not in ${unreached.join(', ')} before the erasure`)

  const answered = await server.operator(['erase', '--principal', ERASED])
  const id = /erased:([0-9A-Za-z_-]+)/.exec(answered)?.[1]
  if (id === undefined) throw new Error(`setup: erase printed no tombstone: ${answered}`)
  const tombstone = `erased:${id}`
  const after = await rowsOf(db, columns)
  const left = await hits(db, columns, ERASED)
  const command = `napl-sync-api erase --principal ${ERASED}`
  const misses: string[] = []
  const miss = (what: string) => misses.push(`${what}: ${command}`)

  for (const [column, count] of left) miss(`the name is still in ${column} (${count} rows)`)
  for (const one of pushed) {
    const excerpts = await hits(db, columns, one.excerpt)
    if (excerpts.size > 0) miss(`an excerpt of their prompt references is still in ${[...excerpts.keys()]}`)
  }
  const promptRefs = after.filter(
    (row) => row.table === 'public.prompt_refs' && [ERASED, tombstone].includes(text(row.value['principal'])),
  ).length
  if (promptRefs > 0) miss(`${promptRefs} of their prompt-reference rows are left`)
  const ids = new Set(
    after.flatMap((row) =>
      [...JSON.stringify(row.value).matchAll(/erased[:-]([0-9A-Za-z_-]+)/g)].map((found) => found[1] ?? ''),
    ),
  )
  if (ids.size !== 1 || !ids.has(id)) miss(`the tombstone is not one and the same: ${[...ids]} and ${tombstone}`)

  const audit = auditMisses(before, after, id)
  for (const one of audit.misses) miss(one)
  const erased = eraseRows(before, after, tombstone)
  for (const one of erased.misses) miss(one)
  const other = secondPerson(before, after, id)
  for (const one of other.misses) miss(one)

  const dead = await statuses(credentials)
  const refreshed = await ask(`${url}/v1/auth/refresh`, 'POST', {json: {refreshToken: zed.refresh}})
  dead.push(['refresh token', refreshed.status])
  for (const [what, status] of dead) if (status !== 401) miss(`${what} answers ${status}, not 401`)
  const spent = await statuses(links)
  for (const [what, status] of spent) if (status < 400) miss(`${what} still answers ${status}`)
  const redeemed = await redeem(server, unusedLink)
  spent.push(['redeeming the unused web link', redeemed.status])
  if (redeemed.status < 400 || redeemed.cookie !== '') miss('the unused web link signs a browser in')
  const codes: [string, {device: string}][] = [
    ['device code the operator approved for them', approvedByOperator],
    ['device code they approved', approvedByThemselves],
  ]
  for (const [what, code] of codes) {
    const polled = await ask(`${url}/v1/auth/token`, 'POST', {json: {deviceCode: code.device}})
    spent.push([what, polled.status])
    if (polled.status < 400 || text(polled.body['accessToken']) !== '') miss(`the ${what} gives a sign-in`)
  }
  const kept = await statuses(others)
  for (const [what, status] of kept) if (status !== 200) miss(`${what} answers ${status}`)

  if (digests(server.bucket) !== bucketBefore) miss('the bytes of the mirrored store objects changed')
  let served = 0
  const uploads: [string, Pushed][] = [
    ['p-a', second],
    ['p-b', third],
  ]
  for (const [project, one] of uploads) {
    for (const [name, bytes] of one.objects) {
      const got = await ask(`${url}/v1/p/${project}/objects/${name}`, 'GET', {token: alice.access})
      if (got.status === 200 && got.bytes.equals(bytes)) served += 1
      else miss(`object ${name} of ${project} answers ${got.status} or other bytes`)
    }
  }

  await db.sql(
    `create table rig_planted (note jsonb, raw bytea, labels text[]);
     insert into rig_planted values (jsonb_build_object('by', '${ERASED}'), convert_to('${ERASED}', 'UTF8'), array['x', '${ERASED}']);
     alter table projects add column rig_note text;
     update projects set rig_note = '${ERASED}' where id = 'p-a';`,
  )
  const planted = await hits(db, await columnsOf(db), ERASED)
  const expected = [
    'public.projects.rig_note',
    'public.rig_planted.labels',
    'public.rig_planted.note',
    'public.rig_planted.raw',
  ]
  const columnReported = expected.every((column) => planted.has(column))
  await db.sql(
    `alter table audit disable trigger all;
     update audit set request_id = request_id || '-changed' where seq = (select min(seq) from audit);`,
  )
  const tampered = auditMisses(before, await rowsOf(db, columns), id).misses.length
  const controls = {
    plantedColumn: {
      fault: 'the name in a new table (jsonb, bytea, text[]) and a new column',
      found: [...planted.keys()],
      reported: columnReported,
    },
    plantedAuditChange: {fault: 'one more field of one audit row changed', reported: tampered > 0},
  }

  const measured = {
    database: db.provider,
    principalId: 'the principals table keys a person by the name: no other id to search',
    tombstone: 'one erased:<id> (as principal:erased-<id> in a policy approver)',
    columnsSearched: columns.length,
    textJsonByteaColumns: columns.filter((one) => TEXTUAL.test(one.type)).length,
    tables: new Set(columns.map((one) => `${one.schema}.${one.table}`)).size,
    columnsHoldingTheNameBefore: nameBefore.size,
    columnsHoldingTheNameAfter: left.size,
    promptReferenceRows: {before: promptRefsBefore, after: promptRefs},
    auditRows: {
      before: before.filter((row) => row.table === 'public.audit').length,
      compared: before.filter((row) => row.table === 'public.audit').length,
      naming: audit.rewritten,
      differingBeyondTheTombstone: audit.misses.length,
      eraseRowsForProjects: erased.projects,
    },
    secondPerson: {rowsOwnBefore: other.before, rowsNamingAfter: other.after, changed: other.misses.length},
    credentials401: Object.fromEntries(dead),
    oneTimeLinksAndCodes: Object.fromEntries(spent),
    mirroredObjects: {inBucket: server.bucket.size, servedUnchanged: served},
    serverBin: api,
    controls,
  }
  const unflagged = Object.entries(controls)
    .filter(([, control]) => !control.reported)
    .map(([name]) => name)
  if (unflagged.length > 0) return undecided(`vacuous-run: control not reported: ${unflagged.join(', ')}`, measured)
  return judged(misses, measured)
}

export async function hostedPart(scratch: string, api: string): Promise<Part> {
  if (!executable(api)) return undecided('sut-absent', {needs: 'NAPL_SYNC_API_BIN'})
  const found = await provider(scratch)
  if ('missing' in found) return undecided(`tool-absent:${found.missing}`, {needs: 'PostgreSQL 17 or newer'})
  let db: Database | undefined
  let server: Served | undefined
  const stop = async () => {
    await server?.stop()
    await db?.stop()
  }
  const interrupted = () => {
    stop().finally(() => process.exit(3))
  }
  process.once('SIGINT', interrupted)
  process.once('SIGTERM', interrupted)
  try {
    db = await database(found, scratch)
    server = await start(api, db, scratch)
    return await judge(server, api)
  } catch (error) {
    return undecided(`infra: ${message(error).slice(0, 500)}`, {database: db?.provider ?? null})
  } finally {
    await stop()
    process.removeListener('SIGINT', interrupted)
    process.removeListener('SIGTERM', interrupted)
  }
}
