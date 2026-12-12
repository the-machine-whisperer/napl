import {readFileSync} from 'node:fs'
import {fileURLToPath} from 'node:url'
import {parseArgs} from 'node:util'

const B08_USD = 500
const REMEDIAL_USD = 575
const GIB = 1024 ** 3
const DEFAULT_PRICES = fileURLToPath(new URL('../../fixtures/pricing/prices-2026-12-12.json', import.meta.url))
const DEFAULT_STACKS = fileURLToPath(new URL('../../fixtures/pricing/stacks.json', import.meta.url))
const LOAD_STRESS = 10

type Row = {id: string; kind: 'price' | 'allowance'; amount: number; source_url: string; retrieved: string}
type Workload = Record<string, number>
type Qty = {fixed: number} | {driver: string; times: number}
type Line = {price: string; qty: Qty; allowance: {row: string; times: number} | null}
type Stack = {id: string; lines: Line[]}
type Band = 'within' | 'remedial' | 'over'
type Status = 'pass' | 'fail' | 'cannot-decide'

const WORKLOAD_KEYS = [
  'projects',
  'seats',
  'amendment_bytes',
  'requests_per_amendment',
  'amendments_per_seat_per_month',
  'readers_per_amendment',
  'months_stored',
  'db_gib',
]

const isRecord = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v)

const field = (obj: Record<string, unknown>, key: string): unknown => obj[key]

const str = (v: unknown, what: string): string => {
  if (typeof v !== 'string' || v === '') throw new Error(`${what}: expected a non-empty string`)
  return v
}

const num = (v: unknown, what: string): number => {
  if (typeof v !== 'number' || !Number.isFinite(v) || v < 0) throw new Error(`${what}: expected a non-negative number`)
  return v
}

const arr = (v: unknown, what: string): unknown[] => {
  if (!Array.isArray(v)) throw new Error(`${what}: expected an array`)
  return v
}

const rec = (v: unknown, what: string): Record<string, unknown> => {
  if (!isRecord(v)) throw new Error(`${what}: expected an object`)
  return v
}

const parseRow = (v: unknown): Row => {
  const o = rec(v, 'price row')
  const id = str(field(o, 'id'), 'price row id')
  const kind = field(o, 'kind')
  if (kind !== 'price' && kind !== 'allowance') throw new Error(`${id}: kind must be price or allowance`)
  return {
    id,
    kind,
    amount: num(field(o, 'amount'), `${id}.amount`),
    source_url: str(field(o, 'source_url'), `${id}.source_url`),
    retrieved: str(field(o, 'retrieved'), `${id}.retrieved`),
  }
}

const parseQty = (v: unknown, what: string): Qty => {
  const o = rec(v, what)
  if ('fixed' in o) return {fixed: num(field(o, 'fixed'), `${what}.fixed`)}
  const times = 'times' in o ? num(field(o, 'times'), `${what}.times`) : 1
  return {driver: str(field(o, 'driver'), `${what}.driver`), times}
}

const parseLine = (v: unknown): Line => {
  const o = rec(v, 'line')
  const price = str(field(o, 'price'), 'line.price')
  const raw = field(o, 'allowance')
  const allowance =
    raw === undefined
      ? null
      : {
          row: str(field(rec(raw, `${price}.allowance`), 'row'), `${price}.allowance.row`),
          times: num(field(rec(raw, `${price}.allowance`), 'times'), `${price}.allowance.times`),
        }
  return {price, qty: parseQty(field(o, 'qty'), `${price}.qty`), allowance}
}

const parseStack = (v: unknown): Stack => {
  const o = rec(v, 'stack')
  return {id: str(field(o, 'id'), 'stack.id'), lines: arr(field(o, 'lines'), 'stack.lines').map(parseLine)}
}

const parseWorkload = (v: unknown): Workload => {
  const o = rec(v, 'workload')
  return Object.fromEntries(WORKLOAD_KEYS.map((k) => [k, num(field(rec(field(o, k), `workload.${k}`), 'value'), k)]))
}

const readJson = (path: string): unknown => JSON.parse(readFileSync(path, 'utf8'))

const parseStacksFile = (v: unknown): {workload: Workload; stacks: Stack[]} => {
  const o = rec(v, 'stacks file')
  return {
    workload: parseWorkload(field(o, 'workload')),
    stacks: arr(field(o, 'stacks'), 'stacks').map(parseStack),
  }
}

const parsePrices = (v: unknown): Row[] => arr(field(rec(v, 'prices file'), 'rows'), 'rows').map(parseRow)

const provenanceProblems = (rows: Row[]): string[] =>
  rows.flatMap((r) => {
    const bad: string[] = []
    if (!/^https:\/\/[^\s]+$/.test(r.source_url)) bad.push(`${r.id}: source_url is not an https URL`)
    if (!/^\d{4}-\d{2}-\d{2}$/.test(r.retrieved) || Number.isNaN(Date.parse(r.retrieved))) {
      bad.push(`${r.id}: retrieved is not a YYYY-MM-DD date`)
    }
    return bad
  })

const drivers = (w: Workload, load: number): Record<string, number> => {
  const amendments = w.seats * w.amendments_per_seat_per_month * load
  const ingressGib = (amendments * w.amendment_bytes) / GIB
  return {
    amendments,
    api_requests_millions: (amendments * w.requests_per_amendment) / 1e6,
    ingress_gib: ingressGib,
    egress_gib: ingressGib * w.readers_per_amendment,
    stored_gib: ingressGib * w.months_stored,
    writes_millions: amendments / 1e6,
    reads_millions: (amendments * w.readers_per_amendment) / 1e6,
    db_gib: w.db_gib,
  }
}

const rowById = (rows: Row[], id: string, kind: Row['kind']): Row => {
  const row = rows.find((r) => r.id === id)
  if (row === undefined) throw new Error(`unknown price row ${id}`)
  if (row.kind !== kind) throw new Error(`${id} is a ${row.kind} row, expected ${kind}`)
  return row
}

const lineCost = (rows: Row[], d: Record<string, number>, line: Line): number => {
  const unit = rowById(rows, line.price, 'price').amount
  const raw = 'fixed' in line.qty ? line.qty.fixed : driverValue(d, line.qty.driver) * line.qty.times
  const free =
    line.allowance === null ? 0 : rowById(rows, line.allowance.row, 'allowance').amount * line.allowance.times
  return Math.max(0, raw - free) * unit
}

const driverValue = (d: Record<string, number>, name: string): number => {
  const v = d[name]
  if (v === undefined) throw new Error(`unknown driver ${name}`)
  return v
}

const stackCost = (rows: Row[], w: Workload, stack: Stack, load: number): number => {
  const d = drivers(w, load)
  return stack.lines.reduce((sum, line) => sum + lineCost(rows, d, line), 0)
}

const classify = (usd: number): Band => (usd <= B08_USD ? 'within' : usd <= REMEDIAL_USD ? 'remedial' : 'over')

const cents = (usd: number): number => Math.round(usd * 100) / 100

const cheapest = (costs: [string, number][]): [string, number] => {
  const first = costs[0]
  if (first === undefined) throw new Error('no stacks')
  return costs.reduce((best, c) => (c[1] < best[1] ? c : best), first)
}

const summaryLine = (
  status: Status,
  reason: string | null,
  metrics: Record<string, number | string>,
): Record<string, unknown> => ({
  v: 1,
  rig: 'S-10.8a',
  status,
  reason,
  metrics,
  thresholds: {b08_usd: B08_USD, remedial_usd: REMEDIAL_USD},
  sut: {bin: null, rev: null},
  seed: null,
})

const EXIT_BY_STATUS: Record<Status, number> = {pass: 0, fail: 1, 'cannot-decide': 3}

const loadRows = (pricesPath: string): Row[] => {
  const rows = parsePrices(readJson(pricesPath))
  const problems = provenanceProblems(rows)
  if (problems.length > 0) throw new Error(problems.join('; '))
  return rows
}

const costsAt = (rows: Row[], workload: Workload, stacks: Stack[], load: number): [string, number][] =>
  stacks.map((s) => [s.id, stackCost(rows, workload, s, load)])

const metricsFor = (
  rows: Row[],
  workload: Workload,
  stacks: Stack[],
): {metrics: Record<string, number | string>; band: Band} => {
  const costs = costsAt(rows, workload, stacks, 1)
  const stressed = costsAt(rows, workload, stacks, LOAD_STRESS)
  const [bestId, bestUsd] = cheapest(costs)
  const band = classify(bestUsd)
  const metrics = {
    ...Object.fromEntries(costs.map(([id, usd]) => [`${id}_usd`, cents(usd)])),
    ...Object.fromEntries(stressed.map(([id, usd]) => [`${id}_load_${LOAD_STRESS}x_usd`, cents(usd)])),
    cheaper_stack: bestId,
    cheaper_usd: cents(bestUsd),
    band,
    price_rows: rows.length,
  }
  return {metrics, band}
}

const decide = (band: Band, accountsRecorded: boolean): {status: Status; reason: string | null} => {
  if (!accountsRecorded) return {status: 'cannot-decide', reason: 'accounts-absent:act-6'}
  if (band === 'within') return {status: 'pass', reason: null}
  return {status: 'fail', reason: band === 'remedial' ? 'remedial-band' : 'over-b08'}
}

const model = (
  pricesPath: string,
  stacksPath: string,
  accountsRecorded: boolean,
): {line: Record<string, unknown>; exit: number} => {
  const rows = loadRows(pricesPath)
  const {workload, stacks} = parseStacksFile(readJson(stacksPath))
  const {metrics, band} = metricsFor(rows, workload, stacks)
  const {status, reason} = decide(band, accountsRecorded)
  return {line: summaryLine(status, reason, metrics), exit: EXIT_BY_STATUS[status]}
}

const SELF_TEST_ROWS: Row[] = [
  {id: 'box', kind: 'price', amount: 10, source_url: 'https://example.test/box', retrieved: '2026-01-01'},
  {id: 'gib-out', kind: 'price', amount: 0.5, source_url: 'https://example.test/out', retrieved: '2026-01-01'},
  {id: 'gib-out-free', kind: 'allowance', amount: 2, source_url: 'https://example.test/out', retrieved: '2026-01-01'},
  {id: 'gib-kept', kind: 'price', amount: 4, source_url: 'https://example.test/kept', retrieved: '2026-01-01'},
  {id: 'mreq', kind: 'price', amount: 100, source_url: 'https://example.test/req', retrieved: '2026-01-01'},
]

const SELF_TEST_WORKLOAD: Workload = {
  projects: 16,
  seats: 128,
  amendment_bytes: 1048576,
  requests_per_amendment: 10,
  amendments_per_seat_per_month: 8,
  readers_per_amendment: 3,
  months_stored: 2,
  db_gib: 0,
}

const SELF_TEST_STACK: Stack = {
  id: 'hand',
  lines: [
    {price: 'box', qty: {fixed: 2}, allowance: null},
    {price: 'gib-out', qty: {driver: 'egress_gib', times: 1}, allowance: {row: 'gib-out-free', times: 1}},
    {price: 'gib-kept', qty: {driver: 'stored_gib', times: 1}, allowance: null},
    {price: 'mreq', qty: {driver: 'api_requests_millions', times: 1}, allowance: null},
  ],
}

const HAND_WORKED_USD = 29.524

const selfTest = (): string[] => {
  const failures: string[] = []
  const expect = (name: string, ok: boolean) => {
    if (!ok) failures.push(name)
  }
  const got = stackCost(SELF_TEST_ROWS, SELF_TEST_WORKLOAD, SELF_TEST_STACK, 1)
  expect('hand-worked example equals 29.524', Math.abs(got - HAND_WORKED_USD) < 1e-9)
  expect('band 500 is within', classify(500) === 'within')
  expect('band 500.01 is remedial', classify(500.01) === 'remedial')
  expect('band 575 is remedial', classify(575) === 'remedial')
  expect('band 575.01 is over', classify(575.01) === 'over')
  expect('provenance accepts the example rows', provenanceProblems(SELF_TEST_ROWS).length === 0)
  expect(
    'provenance rejects a missing url and a bad date',
    provenanceProblems([{id: 'x', kind: 'price', amount: 1, source_url: 'n/a', retrieved: '12/12/2026'}]).length === 2,
  )
  const real = parsePrices(readJson(DEFAULT_PRICES))
  expect('every real price row has a source URL and a retrieval date', provenanceProblems(real).length === 0)
  const {workload, stacks} = parseStacksFile(readJson(DEFAULT_STACKS))
  expect('two candidate stacks', stacks.length === 2)
  const resolves = stacks.every((s) =>
    s.lines.every((l) => {
      rowById(real, l.price, 'price')
      if (l.allowance !== null) rowById(real, l.allowance.row, 'allowance')
      return 'fixed' in l.qty || l.qty.driver in drivers(workload, 1)
    }),
  )
  expect('every stack line resolves to a price row and a driver', resolves)
  return failures
}

const runSelfTest = (): number => {
  const failures = selfTest()
  if (failures.length > 0) {
    process.stderr.write(`self-test failed: ${failures.join('; ')}\n`)
    return 1
  }
  process.stdout.write('self-test: ok\n')
  return 0
}

const main = (argv: string[]): number => {
  const {values} = parseArgs({
    args: argv,
    options: {
      'self-test': {type: 'boolean'},
      'accounts-recorded': {type: 'boolean'},
      prices: {type: 'string'},
      stacks: {type: 'string'},
    },
    strict: true,
    allowPositionals: false,
  })
  if (values['self-test'] === true) return runSelfTest()
  const {line, exit} = model(
    values.prices ?? DEFAULT_PRICES,
    values.stacks ?? DEFAULT_STACKS,
    values['accounts-recorded'] === true,
  )
  process.stdout.write(`${JSON.stringify(line)}\n`)
  return exit
}

const usage = (message: string): number => {
  process.stderr.write(
    `${message}\nusage: cost-model.ts [--self-test] [--accounts-recorded] [--prices <file>] [--stacks <file>]\n`,
  )
  return 2
}

const run = (argv: string[]): number => {
  try {
    return main(argv)
  } catch (error) {
    return usage(error instanceof Error ? error.message : String(error))
  }
}

process.exitCode = run(process.argv.slice(2))
