import {spawnSync} from 'node:child_process'
import {mkdtempSync, readFileSync, rmSync, writeFileSync} from 'node:fs'
import {tmpdir} from 'node:os'
import {dirname, join} from 'node:path'
import {parseArgs} from 'node:util'
import {fileURLToPath} from 'node:url'

const RIG = 'V-37'
const TOLERANCE = 1e-12
const CONFIDENCE_ALPHA = 0.1
const KAPPA_CLAIM = 0.6
const KAPPA_Z = 1.28
const T_QUANTILE_LEVEL = 0.9
const EXIT_CODES = {pass: 0, fail: 1, usage: 2, 'cannot-decide': 3}
const SELF_TEST_FAILED = 'self-test-failed'

type Status = 'pass' | 'fail' | 'cannot-decide'
type Band = 'PASS' | 'REMEDIAL' | 'PARTIAL' | 'KILL' | 'FAIL'
type BelowK = 'remedial' | 'partial' | 'none'
type Scalar = number | string | boolean | null
type Fields = Record<string, Scalar>
type Row = string[]

type Decision = {status: Status; reason: string | null; lines: string[]; metrics: Fields; thresholds: Fields}

type CountExpect = {
  k: number
  kPct: string | null
  ff: string
  fp: string
  ffr: string | null
  fpr: string | null
  asWritten: {k: number; n: number; ff: string} | null
}

type CountCriterion = {
  id: string
  upper: boolean
  n: number
  pT: number
  pBad: number | null
  alpha: number
  severe: number | null
  belowK: BelowK
  ratingsMin: number | null
  needsKappa: boolean
  expect: CountExpect | null
}

type MeanCriterion = {
  id: string
  log: boolean
  claim: number
  n: number
  plannerS: number
  bad: number
  severe: number | null
  needsKappa: boolean
  expect: {threshold: string; ff: string; fp: string}
}

type KappaTableCase = {counts: number[][]; kappa: string; pO: string; pE: string; se: string}

type Headline = {
  id: string
  n: number
  k: number | null
  atMost: number | null
  ff: string | null
  acceptsAtClaim: string | null
}

type Golden = {
  kappa: {pO: number; pE: number; claim: number; z: number; cases: {n: number; se: string; floor: string}[]}
  kappaTables: KappaTableCase[]
  t: {cases: {df: number; q: string}[]}
  ci: {cases: {x: number; n: number; lo: string; hi: string}[]}
  mirror: {n: number; p: number; alpha: number; atMost: number}
  headline: Headline[]
  kappaHeadline: {n: number; floor: string}
  counts: CountCriterion[]
  means: MeanCriterion[]
  composites: Record<string, string[]>
}

type Check = {name: string; ok: boolean; detail: string}

type PlanRow = {k: number; ff: number; fp: number | null; severe: number | null; ffr: number | null; fpr: number | null}

type Kappa = {n: number; kappa: number | null; pO: number; pE: number; se: number; floor: number}

type RatingsTable = {items: string[]; raters: string[]; values: Map<string, Map<string, string>>}

type Outcome = {item: string; hit: boolean}

type MeanStats = {statistic: number; n: number; s: number; threshold: number; fp: number}

type Options = {
  selfTest: boolean
  criterion: string | undefined
  ratings: string | undefined
  counts: string | undefined
  golden: string
  x: number | null
  n: number | null
  rate: number | null
  alpha: number
  bad: number | null
  upper: boolean
  retry: boolean
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function readRecord(value: unknown, where: string): Record<string, unknown> {
  if (!isRecord(value)) throw new Error(`${where}: expected an object`)
  return value
}

function readArray(value: unknown, where: string): unknown[] {
  if (!Array.isArray(value)) throw new Error(`${where}: expected an array`)
  return value
}

function readNumber(record: Record<string, unknown>, key: string, where: string): number {
  const value = record[key]
  if (typeof value !== 'number') throw new Error(`${where}.${key}: expected a number`)
  return value
}

function readString(record: Record<string, unknown>, key: string, where: string): string {
  const value = record[key]
  if (typeof value !== 'string') throw new Error(`${where}.${key}: expected a string`)
  return value
}

function readOptionalNumber(record: Record<string, unknown>, key: string, where: string): number | null {
  return record[key] === undefined || record[key] === null ? null : readNumber(record, key, where)
}

function readOptionalString(record: Record<string, unknown>, key: string, where: string): string | null {
  return record[key] === undefined || record[key] === null ? null : readString(record, key, where)
}

function readBelowK(record: Record<string, unknown>, where: string): BelowK {
  const value = readString(record, 'below_k', where)
  if (value === 'remedial' || value === 'partial' || value === 'none') return value
  throw new Error(`${where}.below_k: unknown value ${value}`)
}

function readNumberRow(value: unknown, where: string): number[] {
  return readArray(value, where).map((entry) => readNumber({entry}, 'entry', where))
}

function decodeAsWritten(record: Record<string, unknown>, where: string): CountExpect['asWritten'] {
  const k = readOptionalNumber(record, 'as_written_k', where)
  const n = readOptionalNumber(record, 'as_written_n', where)
  const ff = readOptionalString(record, 'as_written_ff', where)
  return k !== null && n !== null && ff !== null ? {k, n, ff} : null
}

function decodeCountExpect(value: unknown, where: string): CountExpect {
  const record = readRecord(value, where)
  return {
    k: readNumber(record, 'k', where),
    kPct: readOptionalString(record, 'k_pct', where),
    ff: readString(record, 'ff', where),
    fp: readString(record, 'fp', where),
    ffr: readOptionalString(record, 'ffr', where),
    fpr: readOptionalString(record, 'fpr', where),
    asWritten: decodeAsWritten(record, where),
  }
}

function decodeCount(value: unknown, index: number): CountCriterion {
  const where = `criteria[${index}]`
  const record = readRecord(value, where)
  return {
    id: readString(record, 'id', where),
    upper: readString(record, 'kind', where) === 'count-upper',
    n: readNumber(record, 'n', where),
    pT: readNumber(record, 'p_t', where),
    pBad: readOptionalNumber(record, 'p_bad', where),
    alpha: readNumber(record, 'alpha', where),
    severe: readOptionalNumber(record, 'severe', where),
    belowK: readBelowK(record, where),
    ratingsMin: readOptionalNumber(record, 'ratings_min', where),
    needsKappa: record['needs_kappa'] === true,
    expect: record['expect'] === undefined ? null : decodeCountExpect(record['expect'], `${where}.expect`),
  }
}

function decodeMean(value: unknown, index: number): MeanCriterion {
  const where = `means[${index}]`
  const record = readRecord(value, where)
  const expect = readRecord(record['expect'], `${where}.expect`)
  return {
    id: readString(record, 'id', where),
    log: readString(record, 'scale', where) === 'log',
    claim: readNumber(record, 'claim', where),
    n: readNumber(record, 'n', where),
    plannerS: readNumber(record, 'planner_s', where),
    bad: readNumber(record, 'bad', where),
    severe: readOptionalNumber(record, 'severe', where),
    needsKappa: record['needs_kappa'] === true,
    expect: {
      threshold: readString(expect, 'threshold', `${where}.expect`),
      ff: readString(expect, 'ff', `${where}.expect`),
      fp: readString(expect, 'fp', `${where}.expect`),
    },
  }
}

function decodeHeadline(value: unknown, index: number): Headline {
  const where = `headline[${index}]`
  const record = readRecord(value, where)
  return {
    id: readString(record, 'id', where),
    n: readNumber(record, 'n', where),
    k: readOptionalNumber(record, 'k', where),
    atMost: readOptionalNumber(record, 'at_most', where),
    ff: readOptionalString(record, 'ff', where),
    acceptsAtClaim: readOptionalString(record, 'accepts_at_claim', where),
  }
}

function decodeKappaTable(value: unknown, index: number): KappaTableCase {
  const where = `kappa.tables[${index}]`
  const record = readRecord(value, where)
  return {
    counts: readArray(record['counts'], `${where}.counts`).map((row) => readNumberRow(row, where)),
    kappa: readString(record, 'kappa', where),
    pO: readString(record, 'p_o', where),
    pE: readString(record, 'p_e', where),
    se: readString(record, 'se', where),
  }
}

function decodeKappaCase(value: unknown): {n: number; se: string; floor: string} {
  const record = readRecord(value, 'kappa.cases')
  return {
    n: readNumber(record, 'n', 'kappa.cases'),
    se: readString(record, 'se', 'kappa.cases'),
    floor: readString(record, 'floor', 'kappa.cases'),
  }
}

function decodeStringList(value: unknown, where: string): string[] {
  return readArray(value, where).map((part) => readString({part}, 'part', where))
}

function decodeComposites(value: unknown): Record<string, string[]> {
  const record = readRecord(value, 'composites')
  const entries = Object.keys(record).map((key): [string, string[]] => [
    key,
    decodeStringList(record[key], `composites.${key}`),
  ])
  return Object.fromEntries(entries)
}

function decodeTCase(value: unknown): {df: number; q: string} {
  const record = readRecord(value, 't.cases')
  return {df: readNumber(record, 'df', 't.cases'), q: readString(record, 'q', 't.cases')}
}

function decodeCiCase(value: unknown): {x: number; n: number; lo: string; hi: string} {
  const record = readRecord(value, 'ci.cases')
  return {
    x: readNumber(record, 'x', 'ci.cases'),
    n: readNumber(record, 'n', 'ci.cases'),
    lo: readString(record, 'lo', 'ci.cases'),
    hi: readString(record, 'hi', 'ci.cases'),
  }
}

function decodeKappa(value: unknown): Golden['kappa'] {
  const record = readRecord(value, 'kappa')
  return {
    pO: readNumber(record, 'p_o', 'kappa'),
    pE: readNumber(record, 'p_e', 'kappa'),
    claim: readNumber(record, 'claim', 'kappa'),
    z: readNumber(record, 'z', 'kappa'),
    cases: readArray(record['cases'], 'kappa.cases').map(decodeKappaCase),
  }
}

function decodeMirror(value: unknown): Golden['mirror'] {
  const record = readRecord(value, 'mirror')
  return {
    n: readNumber(record, 'n', 'mirror'),
    p: readNumber(record, 'p', 'mirror'),
    alpha: readNumber(record, 'alpha', 'mirror'),
    atMost: readNumber(record, 'at_most', 'mirror'),
  }
}

function decodeGolden(raw: unknown): Golden {
  const root = readRecord(raw, 'golden')
  const kappaRecord = readRecord(root['kappa'], 'kappa')
  const kappaHeadline = readRecord(root['kappa_headline'], 'kappa_headline')
  return {
    kappa: decodeKappa(root['kappa']),
    kappaTables: readArray(kappaRecord['tables'], 'kappa.tables').map(decodeKappaTable),
    t: {cases: readArray(readRecord(root['t'], 't')['cases'], 't.cases').map(decodeTCase)},
    ci: {cases: readArray(readRecord(root['ci'], 'ci')['cases'], 'ci.cases').map(decodeCiCase)},
    mirror: decodeMirror(root['mirror']),
    headline: readArray(root['headline'], 'headline').map(decodeHeadline),
    kappaHeadline: {
      n: readNumber(kappaHeadline, 'n', 'kappa_headline'),
      floor: readString(kappaHeadline, 'floor', 'kappa_headline'),
    },
    counts: readArray(root['criteria'], 'criteria').map(decodeCount),
    means: readArray(root['means'], 'means').map(decodeMean),
    composites: decodeComposites(root['composites']),
  }
}

function loadGolden(path: string): Golden {
  const raw: unknown = JSON.parse(readFileSync(path, 'utf8'))
  return decodeGolden(raw)
}

const logFactorialTable: number[] = [0]

function logFactorial(n: number): number {
  for (let i = logFactorialTable.length; i <= n; i++) {
    logFactorialTable.push((logFactorialTable[i - 1] ?? 0) + Math.log(i))
  }
  return logFactorialTable[n] ?? 0
}

function pointMass(n: number, at: number): number[] {
  return Array.from({length: n + 1}, (_, i) => (i === at ? 1 : 0))
}

function binomialPmf(n: number, p: number): number[] {
  if (p <= 0) return pointMass(n, 0)
  if (p >= 1) return pointMass(n, n)
  const logP = Math.log(p)
  const logQ = Math.log1p(-p)
  const top = logFactorial(n)
  return pointMass(n, 0).map((_, i) =>
    Math.exp(top - logFactorial(i) - logFactorial(n - i) + i * logP + (n - i) * logQ),
  )
}

function sumRange(values: number[], lo: number, hi: number): number {
  return values.slice(Math.max(lo, 0), Math.max(hi + 1, 0)).reduce((total, value) => total + value, 0)
}

function probBelow(n: number, p: number, k: number): number {
  return sumRange(binomialPmf(n, p), 0, k - 1)
}

function probAtLeast(n: number, p: number, k: number): number {
  return sumRange(binomialPmf(n, p), k, n)
}

function probAtMost(n: number, p: number, k: number): number {
  return sumRange(binomialPmf(n, p), 0, k)
}

function probAbove(n: number, p: number, k: number): number {
  return sumRange(binomialPmf(n, p), k + 1, n)
}

function acceptCount(n: number, p: number, alpha: number): number {
  const pmf = binomialPmf(n, p)
  let cumulative = 0
  for (let k = 1; k <= n; k++) {
    cumulative += pmf[k - 1] ?? 0
    if (cumulative > alpha + TOLERANCE) return k - 1
  }
  return n
}

function acceptCountUpper(n: number, p: number, alpha: number): number {
  const pmf = binomialPmf(n, p)
  let tail = 0
  for (let k = n - 1; k >= 0; k--) {
    tail += pmf[k + 1] ?? 0
    if (tail > alpha + TOLERANCE) return k + 1
  }
  return 0
}

function retryPassProbability(n: number, p: number, k: number, severe: number): number {
  const pmf = binomialPmf(n, p)
  const atLeast = sumRange(pmf, k, n)
  return atLeast + sumRange(pmf, severe, k - 1) * atLeast
}

function bisect(lo: number, hi: number, isAbove: (p: number) => boolean): number {
  let low = lo
  let high = hi
  for (let i = 0; i < 100; i++) {
    const mid = (low + high) / 2
    if (isAbove(mid)) high = mid
    else low = mid
  }
  return (low + high) / 2
}

function clopperPearson(x: number, n: number, alpha: number): {lo: number; hi: number} {
  const half = alpha / 2
  const lo = x === 0 ? 0 : bisect(0, 1, (p) => probAtLeast(n, p, x) >= half)
  const hi = x === n ? 1 : bisect(0, 1, (p) => probAtMost(n, p, x) <= half)
  return {lo, hi}
}

const LANCZOS = [
  0.99999999999980993, 676.5203681218851, -1259.1392167224028, 771.32342877765313, -176.61502916214059,
  12.507343278686905, -0.13857109526572012, 9.9843695780195716e-6, 1.5056327351493116e-7,
]

function logGamma(x: number): number {
  if (x < 0.5) return Math.log(Math.PI / Math.abs(Math.sin(Math.PI * x))) - logGamma(1 - x)
  const z = x - 1
  const t = z + 7.5
  const series = LANCZOS.reduce((total, coefficient, i) => total + (i === 0 ? coefficient : coefficient / (z + i)), 0)
  return 0.5 * Math.log(2 * Math.PI) + (z + 0.5) * Math.log(t) - t + Math.log(series)
}

function clampTiny(value: number): number {
  return Math.abs(value) < 1e-300 ? 1e-300 : value
}

function lentzStep(factor: number, d: number, c: number): {d: number; c: number} {
  return {d: 1 / clampTiny(1 + factor * d), c: clampTiny(1 + factor / c)}
}

function betaContinuedFraction(a: number, b: number, x: number): number {
  let c = 1
  let d = 1 / clampTiny(1 - ((a + b) * x) / (a + 1))
  let h = d
  for (let m = 1; m <= 500; m++) {
    const m2 = 2 * m
    const even = lentzStep((m * (b - m) * x) / ((a + m2 - 1) * (a + m2)), d, c)
    const odd = lentzStep((-(a + m) * (a + b + m) * x) / ((a + m2) * (a + m2 + 1)), even.d, even.c)
    const delta = odd.d * odd.c
    h *= even.d * even.c * delta
    d = odd.d
    c = odd.c
    if (Math.abs(delta - 1) < 3e-16) break
  }
  return h
}

function regularizedBeta(x: number, a: number, b: number): number {
  if (x <= 0) return 0
  if (x >= 1) return 1
  const front = Math.exp(logGamma(a + b) - logGamma(a) - logGamma(b) + a * Math.log(x) + b * Math.log1p(-x))
  if (x < (a + 1) / (a + b + 2)) return (front * betaContinuedFraction(a, b, x)) / a
  return 1 - (front * betaContinuedFraction(b, a, 1 - x)) / b
}

function tCdf(t: number, df: number): number {
  const tail = 0.5 * regularizedBeta(df / (df + t * t), df / 2, 0.5)
  return t > 0 ? 1 - tail : tail
}

function tQuantile(level: number, df: number): number {
  let hi = 1
  while (tCdf(hi, df) < level) hi *= 2
  return bisect(0, hi, (t) => tCdf(t, df) >= level)
}

function erfSeries(x: number): number {
  let term = x
  let sum = x
  for (let i = 1; i < 400 && term >= 1e-17 * sum; i++) {
    term *= (2 * x * x) / (2 * i + 1)
    sum += term
  }
  return (2 / Math.sqrt(Math.PI)) * Math.exp(-x * x) * sum
}

function erfcTail(x: number): number {
  let t = x
  for (let m = 80; m >= 1; m--) t = x + m / 2 / t
  return Math.exp(-x * x) / (Math.sqrt(Math.PI) * t)
}

function erfc(x: number): number {
  return x < 3 ? 1 - erfSeries(x) : erfcTail(x)
}

function normalCdf(z: number): number {
  const half = 0.5 * erfc(Math.abs(z) / Math.SQRT2)
  return z < 0 ? half : 1 - half
}

function meanOf(values: number[]): number {
  return values.reduce((total, value) => total + value, 0) / values.length
}

function sampleSd(values: number[]): number {
  const mean = meanOf(values)
  const squares = values.reduce((total, value) => total + (value - mean) ** 2, 0)
  return Math.sqrt(squares / (values.length - 1))
}

function kappaFloor(pO: number, pE: number, n: number): {se: number; floor: number} {
  const se = Math.sqrt((pO * (1 - pO)) / (n * (1 - pE) ** 2))
  return {se, floor: KAPPA_CLAIM - KAPPA_Z * se}
}

function tally(labels: string[]): Map<string, number> {
  const counts = new Map<string, number>()
  for (const label of labels) counts.set(label, (counts.get(label) ?? 0) + 1)
  return counts
}

function chanceAgreement(left: Map<string, number>, right: Map<string, number>, n: number): number {
  let total = 0
  for (const [label, count] of left) total += (count / n) * ((right.get(label) ?? 0) / n)
  return total
}

function kappaFromPairs(pairs: [string, string][]): Kappa {
  const n = pairs.length
  const pO = pairs.filter(([a, b]) => a === b).length / n
  const pE = chanceAgreement(tally(pairs.map(([a]) => a)), tally(pairs.map(([, b]) => b)), n)
  const {se, floor} = kappaFloor(pO, pE, n)
  return {n, kappa: pE >= 1 ? null : (pO - pE) / (1 - pE), pO, pE, se, floor}
}

function pairsFromCounts(counts: number[][]): [string, string][] {
  const cells = counts.flatMap((row, r) => row.map((count, c) => ({r, c, count})))
  return cells.flatMap(({r, c, count}) => Array.from({length: count}, (): [string, string] => [String(r), String(c)]))
}

function cell(row: Row, index: number): string {
  return row[index] ?? ''
}

function requireHeader(lines: string[], header: string, where: string): void {
  if ((lines[0] ?? '').replace(/\s/g, '') !== header) throw new Error(`${where}: header must be ${header}`)
  if (lines.length < 2) throw new Error(`${where}: no data rows`)
}

function splitRow(line: string, index: number, columns: number, where: string): Row {
  const cells = line.split(',').map((text) => text.trim())
  if (cells.length !== columns) throw new Error(`${where}: line ${index + 2} must have ${columns} columns`)
  return cells
}

function splitRows(text: string, where: string, columns: number, header: string): Row[] {
  const lines = text
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0)
  requireHeader(lines, header, where)
  return lines.slice(1).map((line, index) => splitRow(line, index, columns, where))
}

function innerMap(values: Map<string, Map<string, string>>, item: string): Map<string, string> {
  const existing = values.get(item)
  if (existing !== undefined) return existing
  const created = new Map<string, string>()
  values.set(item, created)
  return created
}

function recordRating(values: Map<string, Map<string, string>>, row: Row, where: string): void {
  const item = cell(row, 0)
  const rater = cell(row, 1)
  const byRater = innerMap(values, item)
  if (byRater.has(rater)) throw new Error(`${where}: duplicate rating for ${item} by ${rater}`)
  byRater.set(rater, cell(row, 2))
}

function requireComplete(values: Map<string, Map<string, string>>, item: string, raters: number, where: string): void {
  if (values.get(item)?.size !== raters) throw new Error(`${where}: item ${item} is not rated by every rater`)
}

function parseRatings(text: string, where: string): RatingsTable {
  const rows = splitRows(text, where, 3, 'item,rater,value')
  const values = new Map<string, Map<string, string>>()
  rows.forEach((row) => recordRating(values, row, where))
  const items = [...values.keys()]
  const raters = [...new Set(rows.map((row) => cell(row, 1)))]
  items.forEach((item) => requireComplete(values, item, raters.length, where))
  return {items, raters, values}
}

const HIT_WORDS = new Set(['1', 'true', 'pass', 'yes'])
const MISS_WORDS = new Set(['0', 'false', 'fail', 'no'])

function parseOutcome(item: string, outcome: string, where: string): Outcome {
  const word = outcome.toLowerCase()
  if (!HIT_WORDS.has(word) && !MISS_WORDS.has(word)) {
    throw new Error(`${where}: outcome ${outcome} of ${item} is not 1, 0, pass or fail`)
  }
  return {item, hit: HIT_WORDS.has(word)}
}

function findDuplicate(items: string[]): string | null {
  const seen = new Set<string>()
  for (const item of items) {
    if (seen.has(item)) return item
    seen.add(item)
  }
  return null
}

function parseCounts(text: string, where: string): Outcome[] {
  const rows = splitRows(text, where, 2, 'item,outcome')
  const outcomes = rows.map((row) => parseOutcome(cell(row, 0), cell(row, 1), where))
  const duplicate = findDuplicate(outcomes.map((outcome) => outcome.item))
  if (duplicate !== null) throw new Error(`${where}: duplicate item ${duplicate}`)
  return outcomes
}

function ratingOf(table: RatingsTable, item: string, rater: string): string {
  return table.values.get(item)?.get(rater) ?? ''
}

function numericRating(table: RatingsTable, item: string, rater: string, where: string): number {
  const value = Number(ratingOf(table, item, rater))
  if (!Number.isFinite(value)) throw new Error(`${where}: rating of ${item} by ${rater} is not a number`)
  return value
}

function itemValues(table: RatingsTable, where: string): number[][] {
  return table.items.map((item) => table.raters.map((rater) => numericRating(table, item, rater, where)))
}

function ratingsKappa(table: RatingsTable): Kappa | null {
  const [first, second] = table.raters
  if (table.raters.length !== 2 || first === undefined || second === undefined) return null
  const pairs = table.items.map((item): [string, string] => [
    ratingOf(table, item, first),
    ratingOf(table, item, second),
  ])
  return kappaFromPairs(pairs)
}

function pct(value: number, digits: number): string {
  return (value * 100).toFixed(digits)
}

function digitsOf(text: string): number {
  const dot = text.indexOf('.')
  return dot < 0 ? 0 : text.length - dot - 1
}

function matchesPrinted(fraction: number, printed: string): boolean {
  return pct(fraction, digitsOf(printed)) === printed
}

function numberText(value: number | null, digits: number): string {
  return value === null || !Number.isFinite(value) ? 'n/a' : value.toFixed(digits)
}

function optionalPct(value: number | null, digits: number): string {
  return value === null ? 'n/a' : `${pct(value, digits)}%`
}

function severeText(severe: number | null): string {
  return severe === null ? 'n/a' : String(severe)
}

function retryText(retry: boolean): string {
  return retry ? 'used' : 'none'
}

function scaleSevere(severe: number, planningN: number, n: number, k: number): number {
  const scaled = n === planningN ? severe : Math.ceil((severe * n) / planningN - 1e-9)
  return Math.min(scaled, k)
}

function upperRow(c: CountCriterion, n: number): PlanRow {
  const k = acceptCountUpper(n, c.pT, c.alpha)
  const fp = c.pBad === null ? null : probAtMost(n, c.pBad, k)
  return {k, ff: probAbove(n, c.pT, k), fp, severe: null, ffr: null, fpr: null}
}

function retryFigures(
  c: CountCriterion,
  n: number,
  k: number,
  severe: number | null,
): {ffr: number | null; fpr: number | null} {
  if (severe === null || c.belowK !== 'remedial') return {ffr: null, fpr: null}
  const fpr = c.pBad === null ? null : retryPassProbability(n, c.pBad, k, severe)
  return {ffr: 1 - retryPassProbability(n, c.pT, k, severe), fpr}
}

function lowerRow(c: CountCriterion, n: number): PlanRow {
  const k = acceptCount(n, c.pT, c.alpha)
  const severe = c.severe === null ? null : scaleSevere(c.severe, c.n, n, k)
  const fp = c.pBad === null ? null : probAtLeast(n, c.pBad, k)
  return {k, ff: probBelow(n, c.pT, k), fp, severe, ...retryFigures(c, n, k, severe)}
}

function planRow(c: CountCriterion, n: number): PlanRow {
  return c.upper ? upperRow(c, n) : lowerRow(c, n)
}

function meetsCount(c: CountCriterion, x: number, k: number): boolean {
  return c.upper ? x <= k : x >= k
}

const MISS_BANDS: Record<BelowK, (retry: boolean) => Band> = {
  remedial: (retry) => (retry ? 'KILL' : 'REMEDIAL'),
  partial: () => 'PARTIAL',
  none: () => 'FAIL',
}

function missBand(c: CountCriterion, x: number, row: PlanRow, retry: boolean): Band {
  if (row.severe !== null && x < row.severe) return 'KILL'
  return MISS_BANDS[c.belowK](retry)
}

function classifyCount(c: CountCriterion, x: number, row: PlanRow, retry: boolean): Band {
  return meetsCount(c, x, row.k) ? 'PASS' : missBand(c, x, row, retry)
}

function statusOfBand(band: Band): Status {
  return band === 'PASS' ? 'pass' : 'fail'
}

function reasonOfBand(band: Band): string | null {
  return band === 'PASS' ? null : band.toLowerCase()
}

function reportLine(c: CountCriterion, x: number, n: number, row: PlanRow, retry: boolean, band: Band): string {
  const ci = clopperPearson(x, n, CONFIDENCE_ALPHA)
  return [
    `${RIG} ${c.id}`,
    `X=${x}/${n} (${pct(x / n, 1)}%)`,
    `CI90=[${pct(ci.lo, 1)}%,${pct(ci.hi, 1)}%]`,
    `${c.upper ? 'accept<=' : 'k='}${row.k}`,
    `severe=${severeText(row.severe)}`,
    `FF=${pct(row.ff, 2)}%`,
    `FP=${optionalPct(row.fp, 2)}`,
    `FFr=${optionalPct(row.ffr, 2)}`,
    `FPr=${optionalPct(row.fpr, 2)}`,
    `retry=${retryText(retry)}`,
    `band=${band}`,
  ].join(' ')
}

function decideCount(c: CountCriterion, x: number, n: number, retry: boolean): Decision {
  const row = planRow(c, n)
  const band = classifyCount(c, x, row, retry)
  const ci = clopperPearson(x, n, CONFIDENCE_ALPHA)
  return {
    status: statusOfBand(band),
    reason: reasonOfBand(band),
    lines: [reportLine(c, x, n, row, retry, band)],
    metrics: {
      criterion: c.id,
      x,
      n,
      observed: x / n,
      ci90_lo: ci.lo,
      ci90_hi: ci.hi,
      k: row.k,
      severe: row.severe,
      ff: row.ff,
      fp: row.fp,
      ffr: row.ffr,
      fpr: row.fpr,
      retry,
      band,
    },
    thresholds: {k: row.k, severe: row.severe, p_t: c.pT, p_bad: c.pBad, alpha: c.alpha, upper: c.upper},
  }
}

function meanThreshold(m: MeanCriterion, s: number, n: number): number {
  const margin = (tQuantile(T_QUANTILE_LEVEL, n - 1) * s) / Math.sqrt(n)
  return m.log ? m.claim * Math.exp(margin) : m.claim - margin
}

function meanFalsePass(m: MeanCriterion, s: number, n: number): number {
  const threshold = meanThreshold(m, s, n)
  const spread = s / Math.sqrt(n)
  const logZ = (Math.log(threshold) - Math.log(m.bad)) / spread
  return m.log ? normalCdf(logZ) : 1 - normalCdf((threshold - m.bad) / spread)
}

function meanMeets(m: MeanCriterion, statistic: number, threshold: number): boolean {
  return m.log ? statistic <= threshold : statistic >= threshold
}

function meanBelowSevere(m: MeanCriterion, statistic: number): boolean {
  if (m.severe === null) return false
  return m.log ? statistic > m.severe : statistic < m.severe
}

function meanKilled(m: MeanCriterion, statistic: number, retry: boolean): boolean {
  return retry || meanBelowSevere(m, statistic)
}

function classifyMean(m: MeanCriterion, statistic: number, threshold: number, retry: boolean): Band {
  if (meanMeets(m, statistic, threshold)) return 'PASS'
  if (m.severe === null) return 'FAIL'
  return meanKilled(m, statistic, retry) ? 'KILL' : 'REMEDIAL'
}

function requireItems(m: MeanCriterion, raw: number[]): void {
  if (raw.length < 2) throw new Error(`${m.id}: at least 2 items are needed`)
  if (m.log && raw.some((value) => value <= 0)) throw new Error(`${m.id}: times must be positive`)
}

function meanValues(m: MeanCriterion, raw: number[]): number[] {
  requireItems(m, raw)
  return m.log ? raw.map((value) => Math.log(value)) : raw
}

function meanStats(m: MeanCriterion, values: number[]): MeanStats {
  const n = values.length
  const s = sampleSd(values)
  const mean = meanOf(values)
  const threshold = meanThreshold(m, s, n)
  return {statistic: m.log ? Math.exp(mean) : mean, n, s, threshold, fp: meanFalsePass(m, s, n)}
}

function meanLine(m: MeanCriterion, stats: MeanStats, retry: boolean, band: Band): string {
  const wording = m.log ? {name: 'geomean', bound: 'accept<='} : {name: 'mean', bound: 'accept>='}
  return [
    `${RIG} ${m.id}`,
    `${wording.name}=${stats.statistic.toFixed(3)} n=${stats.n} s=${stats.s.toFixed(3)}`,
    `${wording.bound}${stats.threshold.toFixed(3)}`,
    `t=${tQuantile(T_QUANTILE_LEVEL, stats.n - 1).toFixed(4)}`,
    `severe=${severeText(m.severe)}`,
    `FF=10.00% FP=${pct(stats.fp, 2)}% (normal approximation)`,
    `retry=${retryText(retry)} band=${band}`,
  ].join(' ')
}

function decideMean(m: MeanCriterion, raw: number[], retry: boolean): Decision {
  const stats = meanStats(m, meanValues(m, raw))
  const band = classifyMean(m, stats.statistic, stats.threshold, retry)
  return {
    status: statusOfBand(band),
    reason: reasonOfBand(band),
    lines: [meanLine(m, stats, retry, band)],
    metrics: {criterion: m.id, ...stats, retry, band},
    thresholds: {claim: m.claim, threshold: stats.threshold, severe: m.severe, alpha: CONFIDENCE_ALPHA},
  }
}

function severityOf(decision: Decision): number {
  if (decision.reason === 'kill') return 3
  return decision.status === 'fail' ? 2 : 1
}

function worstOf(decisions: Decision[]): Decision {
  const [first, ...rest] = decisions
  if (first === undefined) throw new Error('no decisions to combine')
  return rest.reduce((worst, next) => (severityOf(next) > severityOf(worst) ? next : worst), first)
}

function requireKappa(id: string, table: RatingsTable): Kappa {
  const kappa = ratingsKappa(table)
  if (kappa === null) throw new Error(`${id}: Cohen's kappa needs exactly 2 raters, found ${table.raters.length}`)
  return kappa
}

function kappaText(kappa: Kappa): string {
  return `kappa=${numberText(kappa.kappa, 3)} SE=${numberText(kappa.se, 3)} floor=${numberText(kappa.floor, 3)}`
}

function kappaLine(id: string, kappa: Kappa): string {
  return `${RIG} ${id} ${kappaText(kappa)} n=${kappa.n}`
}

function kappaFields(kappa: Kappa): Fields {
  return {kappa: kappa.kappa, kappa_se: kappa.se, kappa_floor: kappa.floor, kappa_p_o: kappa.pO, kappa_p_e: kappa.pE}
}

function kappaGate(id: string, kappa: Kappa): Decision | null {
  const blocked = (reason: string): Decision => ({
    status: 'cannot-decide',
    reason,
    lines: [kappaLine(id, kappa)],
    metrics: {criterion: id, ...kappaFields(kappa)},
    thresholds: {kappa_floor: kappa.floor},
  })
  if (kappa.kappa === null) return blocked('kappa-undefined')
  return kappa.kappa < kappa.floor ? blocked('kappa-below-floor') : null
}

function kappaLines(id: string, kappa: Kappa | null): string[] {
  return kappa === null ? [] : [kappaLine(id, kappa)]
}

function kappaMetrics(kappa: Kappa | null): Fields {
  return kappa === null ? {} : kappaFields(kappa)
}

function kappaThresholds(kappa: Kappa | null): Fields {
  return kappa === null ? {} : {kappa_floor: kappa.floor}
}

function sharesOf(table: RatingsTable, min: number, where: string): number {
  return itemValues(table, where).filter((row) => row.every((value) => value >= min)).length
}

function qualified(decisions: Decision[], pick: (decision: Decision) => Fields): Fields {
  const entries = decisions.flatMap((decision) =>
    Object.entries(pick(decision)).map(([key, value]): [string, Scalar] => [
      `${decision.metrics['criterion']}.${key}`,
      value,
    ]),
  )
  return Object.fromEntries(entries)
}

function decidePart(part: string, golden: Golden, table: RatingsTable, retry: boolean, where: string): Decision {
  const mean = golden.means.find((m) => m.id === part)
  if (mean !== undefined) return decideMean(mean, itemValues(table, where).map(meanOf), retry)
  const count = golden.counts.find((c) => c.id === part)
  if (count === undefined || count.ratingsMin === null) throw new Error(`${part}: not a ratings criterion`)
  return decideCount(count, sharesOf(table, count.ratingsMin, where), table.items.length, retry)
}

function ratingsDecision(
  id: string,
  parts: string[],
  golden: Golden,
  table: RatingsTable,
  retry: boolean,
  kappa: Kappa | null,
  where: string,
): Decision {
  const decisions = parts.map((part) => decidePart(part, golden, table, retry, where))
  const worst = worstOf(decisions)
  return {
    status: worst.status,
    reason: worst.reason,
    lines: [...kappaLines(id, kappa), ...decisions.flatMap((d) => d.lines)],
    metrics: {
      criterion: id,
      band: worst.metrics['band'] ?? null,
      ...kappaMetrics(kappa),
      ...qualified(decisions, (d) => d.metrics),
    },
    thresholds: {...kappaThresholds(kappa), ...qualified(decisions, (d) => d.thresholds)},
  }
}

function describeRatings(table: RatingsTable, where: string): Decision {
  const rows = itemValues(table, where)
  const perItem = rows.map(meanOf)
  const share = rows.filter((row) => row.every((value) => value >= 4)).length
  const kappa = ratingsKappa(table)
  const spread = perItem.length > 1 ? sampleSd(perItem).toFixed(3) : 'n/a'
  const line = [
    `${RIG} ratings items=${table.items.length} raters=${table.raters.length}`,
    `mean=${meanOf(perItem).toFixed(3)} s=${spread}`,
    `rated>=4=${share}/${table.items.length}`,
    kappa === null ? 'kappa=n/a' : kappaText(kappa),
  ].join(' ')
  const counts = {
    items: table.items.length,
    raters: table.raters.length,
    mean: meanOf(perItem),
    rated_at_least_4: share,
  }
  return {status: 'pass', reason: null, lines: [line], metrics: {...counts, ...kappaMetrics(kappa)}, thresholds: {}}
}

function adHocCriterion(n: number, rate: number, alpha: number, bad: number | null, upper: boolean): CountCriterion {
  return {
    id: 'ad-hoc',
    upper,
    n,
    pT: rate,
    pBad: bad,
    alpha,
    severe: null,
    belowK: 'none',
    ratingsMin: null,
    needsKappa: false,
    expect: null,
  }
}

function describePlan(c: CountCriterion, n: number): Decision {
  const row = planRow(c, n)
  const line = [
    `${RIG} ${c.id} plan n=${n} p_t=${c.pT} alpha=${c.alpha}`,
    `${c.upper ? 'accept<=' : 'k='}${row.k} (${pct(row.k / n, 1)}%)`,
    `severe=${severeText(row.severe)}`,
    `FF=${pct(row.ff, 2)}% FP=${optionalPct(row.fp, 2)} FFr=${optionalPct(row.ffr, 2)} FPr=${optionalPct(row.fpr, 2)}`,
  ].join(' ')
  return {
    status: 'pass',
    reason: null,
    lines: [line],
    metrics: {criterion: c.id, n, k: row.k, severe: row.severe, ff: row.ff, fp: row.fp, ffr: row.ffr, fpr: row.fpr},
    thresholds: {p_t: c.pT, p_bad: c.pBad, alpha: c.alpha, upper: c.upper},
  }
}

function equalCheck(name: string, actual: number, expected: number): Check {
  return {name, ok: actual === expected, detail: `computed ${actual}, plan ${expected}`}
}

function integerCheck(name: string, actual: number, expected: number | null): Check[] {
  return expected === null ? [] : [equalCheck(name, actual, expected)]
}

function printedCheck(name: string, fraction: number | null, printed: string | null): Check[] {
  if (fraction === null || printed === null) return []
  return [{name, ok: matchesPrinted(fraction, printed), detail: `computed ${pct(fraction, 4)}, plan ${printed}`}]
}

function asWrittenCheck(c: CountCriterion, written: CountExpect['asWritten']): Check[] {
  if (written === null) return []
  return printedCheck(`${c.id} as-written FF`, probBelow(written.n, c.pT, written.k), written.ff)
}

function checkCountRow(c: CountCriterion): Check[] {
  if (c.expect === null) return []
  const row = planRow(c, c.n)
  return [
    ...integerCheck(`${c.id} k`, row.k, c.expect.k),
    ...printedCheck(`${c.id} k/n`, row.k / c.n, c.expect.kPct),
    ...printedCheck(`${c.id} FF`, row.ff, c.expect.ff),
    ...printedCheck(`${c.id} FP`, row.fp, c.expect.fp),
    ...printedCheck(`${c.id} FFr`, row.ffr, c.expect.ffr),
    ...printedCheck(`${c.id} FPr`, row.fpr, c.expect.fpr),
    ...asWrittenCheck(c, c.expect.asWritten),
  ]
}

function checkMeanRow(m: MeanCriterion): Check[] {
  const threshold = meanThreshold(m, m.plannerS, m.n)
  const printed = m.expect.threshold
  return [
    {
      name: `${m.id} threshold`,
      ok: threshold.toFixed(digitsOf(printed)) === printed,
      detail: `computed ${threshold.toFixed(4)}, plan ${printed}`,
    },
    {
      name: `${m.id} FF`,
      ok: pct(CONFIDENCE_ALPHA, 0) === m.expect.ff,
      detail: `by construction ${pct(CONFIDENCE_ALPHA, 0)}, plan ${m.expect.ff}`,
    },
    ...printedCheck(`${m.id} FP`, meanFalsePass(m, m.plannerS, m.n), m.expect.fp),
  ]
}

function checkHeadline(golden: Golden, h: Headline): Check[] {
  const c = golden.counts.find((entry) => entry.id === h.id)
  if (c === undefined) return [{name: `headline ${h.id}`, ok: false, detail: 'criterion missing from golden'}]
  const row = planRow(c, h.n)
  return [
    ...integerCheck(`headline ${h.id} k`, row.k, h.k),
    ...integerCheck(`headline ${h.id} at most`, row.k, h.atMost),
    ...printedCheck(`headline ${h.id} FF`, row.ff, h.ff),
    ...printedCheck(`headline ${h.id} accepts`, 1 - row.ff, h.acceptsAtClaim),
  ]
}

function closeTo(name: string, actual: number, expected: number, tolerance: number): Check {
  return {name, ok: Math.abs(actual - expected) < tolerance, detail: `${actual} vs ${expected}`}
}

function checkT(golden: Golden): Check[] {
  const table = golden.t.cases.map((entry) => {
    const q = tQuantile(T_QUANTILE_LEVEL, entry.df)
    const ok = q.toFixed(digitsOf(entry.q)) === entry.q
    return {name: `t(0.90, ${entry.df})`, ok, detail: `${q.toFixed(5)}, expected ${entry.q}`}
  })
  const one = Math.tan(Math.PI * (T_QUANTILE_LEVEL - 0.5))
  const two = (2 * T_QUANTILE_LEVEL - 1) / Math.sqrt(2 * T_QUANTILE_LEVEL * (1 - T_QUANTILE_LEVEL))
  return [
    ...table,
    closeTo('t(0.90, 1) closed form', tQuantile(T_QUANTILE_LEVEL, 1), one, 1e-9),
    closeTo('t(0.90, 2) closed form', tQuantile(T_QUANTILE_LEVEL, 2), two, 1e-9),
  ]
}

function checkCi(golden: Golden): Check[] {
  const table = golden.ci.cases.map((entry) => {
    const ci = clopperPearson(entry.x, entry.n, CONFIDENCE_ALPHA)
    return {
      name: `Clopper-Pearson ${entry.x} of ${entry.n}`,
      ok: ci.lo.toFixed(4) === entry.lo && ci.hi.toFixed(4) === entry.hi,
      detail: `[${ci.lo.toFixed(4)}, ${ci.hi.toFixed(4)}], expected [${entry.lo}, ${entry.hi}]`,
    }
  })
  const zeroN = 25
  const closed = 1 - (CONFIDENCE_ALPHA / 2) ** (1 / zeroN)
  const zero = clopperPearson(0, zeroN, CONFIDENCE_ALPHA).hi
  return [...table, closeTo('Clopper-Pearson 0 of 25 closed form', zero, closed, 1e-9)]
}

function checkNormal(): Check[] {
  return [
    closeTo('normal CDF at 1.96', normalCdf(1.96), 0.9750021048517795, 1e-12),
    closeTo('normal CDF at -6', normalCdf(-6), 9.865876450376946e-10, 1e-18),
    closeTo('binomial pmf sums to 1', sumRange(binomialPmf(2500, 0.9), 0, 2500), 1, 1e-10),
  ]
}

function checkMirror(golden: Golden): Check[] {
  const mirror = acceptCountUpper(golden.mirror.n, golden.mirror.p, golden.mirror.alpha)
  return integerCheck('mirrored rule at 0.05 of 100', mirror, golden.mirror.atMost)
}

function directPmf(n: number, p: number): number[] {
  const pmf = [(1 - p) ** n]
  for (let i = 1; i <= n; i++) pmf.push(((pmf[i - 1] ?? 0) * (n - i + 1) * p) / (i * (1 - p)))
  return pmf
}

function directAcceptCount(n: number, p: number, alpha: number): number {
  const pmf = directPmf(n, p)
  const candidates = pmf.map((_, k) => k).filter((k) => sumRange(pmf, 0, k - 1) <= alpha + TOLERANCE)
  return Math.max(...candidates)
}

function directAcceptCountUpper(n: number, p: number, alpha: number): number {
  const pmf = directPmf(n, p)
  const candidates = pmf.map((_, k) => k).filter((k) => sumRange(pmf, k + 1, n) <= alpha + TOLERANCE)
  return Math.min(...candidates, n)
}

const GRID = [1, 2, 5, 10, 20, 27, 54].flatMap((n) => [0.05, 0.1, 0.5, 0.8, 0.9, 0.95, 0.99].map((p) => ({n, p})))

function gridMismatches(fast: (n: number, p: number, a: number) => number, direct: typeof fast): number {
  return GRID.filter(({n, p}) => fast(n, p, CONFIDENCE_ALPHA) !== direct(n, p, CONFIDENCE_ALPHA)).length
}

function checkCountRules(): Check[] {
  const lower = gridMismatches(acceptCount, directAcceptCount)
  const upper = gridMismatches(acceptCountUpper, directAcceptCountUpper)
  return [
    {
      name: 'acceptance count equals the direct definition',
      ok: lower === 0,
      detail: `${lower} of ${GRID.length} differ`,
    },
    {name: 'mirrored count equals the direct definition', ok: upper === 0, detail: `${upper} of ${GRID.length} differ`},
    equalCheck('mirrored rule: the largest such k is n', acceptCountUpper(10, 0.99, CONFIDENCE_ALPHA), 10),
    closeTo('sample standard deviation', sampleSd([2, 4, 4, 4, 5, 5, 7, 9]), Math.sqrt(32 / 7), 1e-12),
  ]
}

function sameDigits(value: number | null, printed: string): boolean {
  return value !== null && value.toFixed(digitsOf(printed)) === printed
}

function kappaTableCheck(entry: KappaTableCase, index: number): Check {
  const result = kappaFromPairs(pairsFromCounts(entry.counts))
  const agrees = [
    sameDigits(result.kappa, entry.kappa),
    sameDigits(result.pO, entry.pO),
    sameDigits(result.pE, entry.pE),
    sameDigits(result.se, entry.se),
  ]
  return {
    name: `kappa contingency ${index}`,
    ok: agrees.every((ok) => ok),
    detail: `kappa ${numberText(result.kappa, 4)} p_o ${result.pO.toFixed(4)} p_e ${result.pE.toFixed(4)} SE ${result.se.toFixed(4)}`,
  }
}

function kappaCaseChecks(golden: Golden, entry: {n: number; se: string; floor: string}): Check[] {
  const {se, floor} = kappaFloor(golden.kappa.pO, golden.kappa.pE, entry.n)
  return [
    {name: `kappa SE at n=${entry.n}`, ok: sameDigits(se, entry.se), detail: `${se.toFixed(5)}, plan ${entry.se}`},
    {
      name: `kappa floor at n=${entry.n}`,
      ok: sameDigits(floor, entry.floor),
      detail: `${floor.toFixed(5)}, plan ${entry.floor}`,
    },
  ]
}

function checkKappa(golden: Golden): Check[] {
  const headline = kappaFloor(golden.kappa.pO, golden.kappa.pE, golden.kappaHeadline.n).floor
  return [
    ...golden.kappa.cases.flatMap((entry) => kappaCaseChecks(golden, entry)),
    {
      name: `kappa floor about ${golden.kappaHeadline.floor} at n=${golden.kappaHeadline.n}`,
      ok: sameDigits(headline, golden.kappaHeadline.floor),
      detail: headline.toFixed(5),
    },
    {
      name: 'rule constants match the golden file',
      ok: golden.kappa.claim === KAPPA_CLAIM && golden.kappa.z === KAPPA_Z,
      detail: `claim ${golden.kappa.claim}, z ${golden.kappa.z}`,
    },
    ...golden.kappaTables.map(kappaTableCheck),
  ]
}

function csvOfCounts(hits: number, total: number): string {
  const rows = Array.from({length: total}, (_, i) => `i${i + 1},${i < hits ? 1 : 0}`)
  return ['item,outcome', ...rows].join('\n')
}

function csvOfRatings(rows: [number, number][]): string {
  const lines = rows.flatMap(([a, b], i) => [`i${i + 1},r1,${a}`, `i${i + 1},r2,${b}`])
  return ['item,rater,value', ...lines].join('\n')
}

function findCount(golden: Golden, id: string): CountCriterion {
  const found = golden.counts.find((c) => c.id === id)
  if (found === undefined) throw new Error(`unknown criterion ${id}`)
  return found
}

function findMean(golden: Golden, id: string): MeanCriterion {
  const found = golden.means.find((m) => m.id === id)
  if (found === undefined) throw new Error(`unknown criterion ${id}`)
  return found
}

function countFromCsv(golden: Golden, id: string, csv: string, retry: boolean): Decision {
  const outcomes = parseCounts(csv, 'self-test')
  return decideCount(findCount(golden, id), outcomes.filter((o) => o.hit).length, outcomes.length, retry)
}

function expectBand(name: string, decision: Decision, status: Status, reason: string | null): Check {
  const ok = decision.status === status && decision.reason === reason
  return {name, ok, detail: `${decision.status}/${decision.reason}, expected ${status}/${reason}`}
}

function bandChecks(golden: Golden): Check[] {
  const a = 'S-01.a'
  const decideCsv = (id: string, hits: number, total: number, retry = false): Decision =>
    countFromCsv(golden, id, csvOfCounts(hits, total), retry)
  return [
    expectBand('count 46 of 54 passes', decideCsv(a, 46, 54), 'pass', null),
    expectBand('count 45 of 54 is remedial', decideCsv(a, 45, 54), 'fail', 'remedial'),
    expectBand('count 41 of 54 is remedial', decideCsv(a, 41, 54), 'fail', 'remedial'),
    expectBand('count 40 of 54 is a kill', decideCsv(a, 40, 54), 'fail', 'kill'),
    expectBand('count 45 of 54 on the re-run is a kill', decideCsv(a, 45, 54, true), 'fail', 'kill'),
    expectBand('count 46 of 54 on the re-run passes', decideCsv(a, 46, 54, true), 'pass', null),
    expectBand('agreement 65 of 100 is partial', decideCsv('S-06.agreement', 65, 100), 'fail', 'partial'),
    expectBand('agreement 64 of 100 is a kill', decideCsv('S-06.agreement', 64, 100), 'fail', 'kill'),
    expectBand('unclear 25 of 100 passes', decideCsv('S-06.unclear', 25, 100), 'pass', null),
    expectBand('unclear 26 of 100 is partial', decideCsv('S-06.unclear', 26, 100), 'fail', 'partial'),
    expectBand('count n differs from planning n', decideCsv('S-05.recall', 960, 1100), 'fail', 'remedial'),
  ]
}

function agreeingRow(i: number): [number, number] {
  if (i < 27) return [4, 4]
  if (i < 46) return [5, 5]
  return i < 50 ? [4, 5] : [5, 4]
}

function noisyRow(i: number): [number, number] {
  return i % 2 === 0 ? [5, 1] : [1, 5]
}

function soundRow(i: number): [number, number] {
  return i < 27 ? [5, 5] : [4, 4]
}

function ratingsTable(row: (i: number) => [number, number]): RatingsTable {
  return parseRatings(csvOfRatings(Array.from({length: 54}, (_, i) => row(i))), 'self-test')
}

function constantRow(): [number, number] {
  return [4, 4]
}

function meanBandChecks(golden: Golden): Check[] {
  const fidelity = findMean(golden, 'S-01.c.mean')
  const steady = (value: number): number[] => Array.from({length: 54}, () => value)
  return [
    expectBand('mean 4.0 passes', decideMean(fidelity, steady(4), false), 'pass', null),
    expectBand('mean 3.6 is remedial', decideMean(fidelity, steady(3.6), false), 'fail', 'remedial'),
    expectBand('mean 3.6 on the re-run is a kill', decideMean(fidelity, steady(3.6), true), 'fail', 'kill'),
    expectBand('mean 3.0 is a kill', decideMean(fidelity, steady(3), false), 'fail', 'kill'),
    expectBand(
      'slow onboarding fails',
      decideMean(findMean(golden, 'G-05.3'), [20, 22, 24, 26, 28], false),
      'fail',
      'fail',
    ),
  ]
}

function gateReason(row: (i: number) => [number, number]): string | null {
  return kappaGate('S-01.c', requireKappa('S-01.c', ratingsTable(row)))?.reason ?? null
}

function kappaGateChecks(): Check[] {
  return [
    {
      name: 'kappa below floor cannot be decided',
      ok: gateReason(noisyRow) === 'kappa-below-floor',
      detail: `${gateReason(noisyRow)}`,
    },
    {
      name: 'kappa undefined cannot be decided',
      ok: gateReason(constantRow) === 'kappa-undefined',
      detail: `${gateReason(constantRow)}`,
    },
    {
      name: 'kappa gate passes agreeing raters',
      ok: gateReason(agreeingRow) === null,
      detail: `${gateReason(agreeingRow)}`,
    },
  ]
}

function ratingsChecks(golden: Golden): Check[] {
  const id = 'S-01.c'
  const sound = ratingsDecision(
    id,
    golden.composites[id] ?? [],
    golden,
    ratingsTable(soundRow),
    false,
    null,
    'self-test',
  )
  const times = decideMean(findMean(golden, 'G-05.3'), [8, 9, 10, 11, 12], false)
  return [
    expectBand('fidelity ratings pass with sound raters', sound, 'pass', null),
    expectBand('geometric mean of times passes', times, 'pass', null),
    ...kappaGateChecks(),
    ...meanBandChecks(golden),
  ]
}

function rejects(action: () => unknown): boolean {
  try {
    action()
    return false
  } catch {
    return true
  }
}

function parsingChecks(): Check[] {
  return [
    {
      name: 'wrong header is rejected',
      ok: rejects(() => parseCounts('item,rater,value\na,b,1', 'self-test')),
      detail: 'ratings header given to the counts parser',
    },
    {
      name: 'duplicate item is rejected',
      ok: rejects(() => parseCounts('item,outcome\na,1\na,0', 'self-test')),
      detail: 'duplicate item in counts',
    },
    {
      name: 'unrated item is rejected',
      ok: rejects(() => parseRatings('item,rater,value\na,r1,4\na,r2,4\nb,r1,3', 'self-test')),
      detail: 'item b has one rater of two',
    },
    {
      name: 'outcome words are read',
      ok:
        parseCounts('item,outcome\na,pass\nb,FAIL\nc,yes\nd,no\ne,true\nf,false', 'self-test').filter((o) => o.hit)
          .length === 3,
      detail: 'pass, yes and true count; fail, no and false do not',
    },
    {
      name: 'empty file is rejected',
      ok: rejects(() => parseCounts('item,outcome', 'self-test')),
      detail: 'header without rows',
    },
  ]
}

const STATUSES = ['pass', 'fail', 'cannot-decide']

function isEmptySut(value: unknown): boolean {
  return isRecord(value) && value['bin'] === null && value['rev'] === null
}

function hasReason(parsed: Record<string, unknown>): boolean {
  return parsed['status'] === 'pass' || typeof parsed['reason'] === 'string'
}

function isSummaryLine(line: string): boolean {
  const parsed: unknown = JSON.parse(line)
  if (!isRecord(parsed)) return false
  return [
    parsed['v'] === 1,
    typeof parsed['rig'] === 'string',
    STATUSES.includes(String(parsed['status'])),
    hasReason(parsed),
    isRecord(parsed['metrics']),
    isRecord(parsed['thresholds']),
    isEmptySut(parsed['sut']),
    parsed['seed'] === null,
  ].every((ok) => ok)
}

function summaryLine(decision: Decision): string {
  return JSON.stringify({
    v: 1,
    rig: RIG,
    status: decision.status,
    reason: decision.reason,
    metrics: decision.metrics,
    thresholds: decision.thresholds,
    sut: {bin: null, rev: null},
    seed: null,
  })
}

function summaryChecks(): Check[] {
  const failing = summaryLine({status: 'fail', reason: 'kill', lines: [], metrics: {}, thresholds: {}})
  const passing = summaryLine({status: 'pass', reason: null, lines: [], metrics: {}, thresholds: {}})
  return [
    {name: 'summary line shape, fail', ok: isSummaryLine(failing), detail: failing},
    {name: 'summary line shape, pass', ok: isSummaryLine(passing), detail: passing},
    {name: 'summary line needs a reason', ok: !isSummaryLine('{"v":1,"status":"fail"}'), detail: 'reason is required'},
  ]
}

function headlineLine(golden: Golden, h: Headline): string {
  const c = findCount(golden, h.id)
  const row = planRow(c, h.n)
  const acceptance = c.upper ? `at most ${row.k} of ${h.n}` : `${row.k} of ${h.n}`
  return `${RIG} ${h.id}: ${acceptance} FF=${pct(row.ff, 2)}% accepts-at-claim=${pct(1 - row.ff, 1)}%`
}

function cliDecision(golden: Golden, args: string[]): Decision {
  return decideOptions(() => golden, parseOptions(args))
}

function cliMetric(golden: Golden, args: string[], key: string): Scalar | undefined {
  return cliDecision(golden, args).metrics[key]
}

type Attempt<T> = {ok: true; value: T} | {ok: false; message: string}

function attempt<T>(action: () => T): Attempt<T> {
  try {
    return {ok: true, value: action()}
  } catch (error) {
    return {ok: false, message: error instanceof Error ? error.message : String(error)}
  }
}

function guarded(label: string, build: () => Check[]): Check[] {
  const result = attempt(build)
  return result.ok ? result.value : [{name: `${label} ran to the end`, ok: false, detail: `crashed: ${result.message}`}]
}

function refusalCheck(golden: Golden, name: string, args: string[], fragment: string): Check {
  const result = attempt(() => cliDecision(golden, args))
  const ok = !result.ok && result.message.includes(fragment)
  const detail = result.ok ? `accepted: ${args.join(' ')}` : `${result.message}, expected '${fragment}'`
  return {name: `invalid input refused: ${name}`, ok, detail}
}

function acceptCheck(golden: Golden, name: string, args: string[], key: string, expected: Scalar): Check {
  const result = attempt(() => cliMetric(golden, args, key))
  const detail = result.ok ? `${key}=${result.value}, expected ${expected}` : `not scored: ${result.message}`
  return {name: `valid input accepted: ${name}`, ok: result.ok && result.value === expected, detail}
}

function spawnScore(args: string[]): {status: number | null; stdout: string; stderr: string} {
  const script = fileURLToPath(import.meta.url)
  const result = spawnSync(process.execPath, [...process.execArgv, script, ...args], {encoding: 'utf8'})
  return {status: result.status, stdout: result.stdout, stderr: result.stderr}
}

function printsBand(stdout: string, band: string | null): boolean {
  return band === null ? !stdout.includes('band=') : stdout.includes(`band=${band}`)
}

function isRefusal(stderr: string): boolean {
  return stderr.includes(`${RIG} usage error:`)
}

function refusalMatches(stderr: string, refusal: string | undefined): boolean {
  return refusal === undefined ? !isRefusal(stderr) : isRefusal(stderr) && stderr.includes(refusal)
}

function exitCheck(name: string, args: string[], status: number, band: string | null, refusal?: string): Check {
  const result = spawnScore(args)
  const ok =
    result.status === status &&
    printsBand(result.stdout, band) &&
    refusalMatches(result.stderr, refusal) &&
    !/\n\s+at /.test(result.stderr)
  const detail = `exit ${result.status}, expected ${status}; band line ${result.stdout.includes('band=')}; refused ${isRefusal(result.stderr)}`
  return {name, ok, detail}
}

function exitCodeChecks(): Check[] {
  const a = ['--criterion', 'S-01.a', '--n', '54']
  return [
    {
      name: 'exit codes follow the rig contract',
      ok: JSON.stringify(EXIT_CODES) === JSON.stringify({pass: 0, fail: 1, usage: 2, 'cannot-decide': 3}),
      detail: JSON.stringify(EXIT_CODES),
    },
    exitCheck('process exits 0 on a pass', [...a, '--x', '46'], 0, 'PASS'),
    exitCheck('process exits 1 on a remedial band', [...a, '--x', '45'], 1, 'REMEDIAL'),
    exitCheck('process exits 1 on a kill under --retry', [...a, '--x', '45', '--retry'], 1, 'KILL'),
    exitCheck('process exits 1 on a kill below the severe line', [...a, '--x', '40'], 1, 'KILL'),
    exitCheck('process exits 0 on an ad-hoc plan', ['--n', '54', '--rate', '0.9'], 0, null),
    exitCheck('process exits 0 on x equal to n', [...a, '--x', '54'], 0, 'PASS'),
    exitCheck('process exits 1 on x of zero', [...a, '--x', '0'], 1, 'KILL'),
    exitCheck('process exits 0 on a rate of 1', ['--n', '54', '--rate', '1'], 0, null),
    exitCheck('process exits 0 on n of 1', ['--n', '1', '--rate', '.9'], 0, null),
    exitCheck('process exits 2 when x exceeds n', [...a, '--x', '60'], 2, null, 'exceeds'),
    exitCheck('process exits 2 on a rate above 1', ['--n', '54', '--rate', '1.5'], 2, null, '--rate must be between'),
    exitCheck('process exits 2 on an unknown option', ['--bogus'], 2, null, 'Unknown option'),
    exitCheck(
      'process exits 2 on an unknown option beside valid input',
      ['--n', '54', '--rate', '0.9', '--bogus'],
      2,
      null,
      'Unknown option',
    ),
  ]
}

function boundaryChecks(golden: Golden): Check[] {
  const a = ['--criterion', 'S-01.a']
  const plan = (rate: string, n = '54'): string[] => ['--n', n, '--rate', rate]
  return [
    acceptCheck(golden, 'x equal to n', [...a, '--x', '54', '--n', '54'], 'band', 'PASS'),
    acceptCheck(golden, 'x equal to the planning n', [...a, '--x', '54'], 'band', 'PASS'),
    acceptCheck(golden, 'x of zero', [...a, '--x', '0', '--n', '54'], 'band', 'KILL'),
    acceptCheck(golden, 'ad-hoc x equal to n', [...plan('0.9'), '--x', '54'], 'band', 'PASS'),
    acceptCheck(golden, 'ad-hoc x of zero', [...plan('0.9'), '--x', '0'], 'band', 'FAIL'),
    acceptCheck(golden, 'rate of 1', plan('1'), 'k', 54),
    acceptCheck(golden, 'rate of 0', plan('0'), 'k', 0),
    acceptCheck(golden, 'n of 1', plan('0.9', '1'), 'k', 1),
    acceptCheck(golden, 'leading-dot rate .9', plan('.9'), 'k', 46),
    acceptCheck(golden, 'exponent rate 9e-1', plan('9e-1'), 'k', 46),
    acceptCheck(golden, 'signed rate +0.9', plan('+0.9'), 'k', 46),
    acceptCheck(golden, 'exponent n 5e1', plan('0.9', '5e1'), 'n', 50),
    acceptCheck(golden, 'padded n', plan('0.9', ' 54 '), 'n', 54),
    acceptCheck(golden, 'bad rate of 1', [...plan('0.9'), '--bad', '1'], 'fp', 1),
    acceptCheck(golden, 'bad rate of 0', [...plan('0.9'), '--bad', '0'], 'fp', 0),
    acceptCheck(golden, 'alpha of 0.5', [...plan('0.9'), '--alpha', '0.5'], 'k', 49),
    acceptCheck(golden, 'alpha of 0.999', [...plan('0.9'), '--alpha', '0.999'], 'k', 54),
  ]
}

function optionChecks(golden: Golden): Check[] {
  const observed = ['--criterion', 'S-01.a', '--n', '54', '--x', '45']
  const adHoc = ['--n', '54', '--rate', '0.9']
  const upper = ['--n', '100', '--rate', '0.2']
  const wide = ['--criterion', 'S-01.a', '--n', '100']
  const band = (args: string[]): string => `${cliMetric(golden, args, 'band')}`
  return [
    {name: 'option --retry turns a remedial into a kill', ok: band(observed) === 'REMEDIAL', detail: band(observed)},
    {
      name: 'option --retry is read',
      ok: band([...observed, '--retry']) === 'KILL',
      detail: band([...observed, '--retry']),
    },
    {name: 'ad-hoc acceptance count at alpha 0.1', ok: cliMetric(golden, adHoc, 'k') === 46, detail: 'n=54 p=0.9'},
    {
      name: 'option --alpha is read',
      ok: cliMetric(golden, [...adHoc, '--alpha', '0.045'], 'k') === 45,
      detail: 'n=54 p=0.9 alpha=0.045',
    },
    {
      name: 'ad-hoc lower acceptance count',
      ok: cliMetric(golden, upper, 'k') === 15,
      detail: 'n=100 p=0.2, lower tail',
    },
    {
      name: 'option --upper is read',
      ok: cliMetric(golden, [...upper, '--upper'], 'k') === 25,
      detail: 'n=100 p=0.2, at most',
    },
    {
      name: 'severe line rescaled to n=100 rounds up',
      ok: cliMetric(golden, wide, 'severe') === 76,
      detail: `${cliMetric(golden, wide, 'severe')}, 41 * 100 / 54 = 75.93`,
    },
    {
      name: 'x at the rescaled severe line is remedial',
      ok: band([...wide, '--x', '76']) === 'REMEDIAL',
      detail: 'x=76',
    },
    {name: 'x below the rescaled severe line is a kill', ok: band([...wide, '--x', '75']) === 'KILL', detail: 'x=75'},
  ]
}

function invalidInputChecks(golden: Golden): Check[] {
  const a = ['--criterion', 'S-01.a']
  const plan = ['--n', '54', '--rate', '0.9']
  const nonNegative = 'must be a non-negative number'
  const cases: [string, string[], string][] = [
    ['x above n', [...a, '--x', '60', '--n', '54'], '--x 60 exceeds'],
    ['x above the planning n', [...a, '--x', '60'], '--x 60 exceeds'],
    ['x one above n', [...a, '--x', '55', '--n', '54'], '--x 55 exceeds'],
    ['x one above a small n', ['--n', '1', '--rate', '0.9', '--x', '2'], '--x 2 exceeds'],
    ['negative x', [...a, '--x=-1', '--n', '54'], `--x ${nonNegative}`],
    ['n of zero', ['--n', '0', '--rate', '0.9'], '--n must be at least 1'],
    ['non-integer x', [...a, '--x', '1.5', '--n', '54'], '--x must be an integer'],
    ['non-integer n', ['--n', '54.5', '--rate', '0.9'], '--n must be an integer'],
    ['rate above 1', ['--n', '54', '--rate', '1.5'], '--rate must be between 0 and 1'],
    ['negative rate', ['--n', '54', '--rate=-0.1'], `--rate ${nonNegative}`],
    ['bad rate above 1', [...plan, '--bad', '2'], '--bad must be between 0 and 1'],
    ['alpha of 1', [...plan, '--alpha', '1'], '--alpha must be strictly between 0 and 1'],
    ['alpha of 0', [...plan, '--alpha', '0'], '--alpha must be strictly between 0 and 1'],
    ['NaN rate', ['--n', '54', '--rate', 'NaN'], `--rate ${nonNegative}`],
    ['empty n', ['--n', '', '--rate', '0.9'], `--n ${nonNegative}`],
    ['hex n', ['--n', '0x36', '--rate', '0.9'], `--n ${nonNegative}`],
    ['unknown option', [...plan, '--bogus'], 'Unknown option'],
    ['no mode', [], 'give --self-test'],
  ]
  return cases.map(([name, args, fragment]) => refusalCheck(golden, name, args, fragment))
}

function scratchFile(dir: string, name: string, rows: [number, number][]): string {
  const path = join(dir, name)
  writeFileSync(path, csvOfRatings(rows))
  return path
}

function scratchText(dir: string, name: string, text: string): string {
  const path = join(dir, name)
  writeFileSync(path, text)
  return path
}

function timesCsv(minutes: number[]): string {
  return ['item,rater,value', ...minutes.map((value, i) => `u${i + 1},timer,${value}`)].join('\n')
}

function reasonCheck(golden: Golden, name: string, args: string[], reason: string): Check {
  const result = attempt(() => cliDecision(golden, args))
  const detail = result.ok ? `${result.value.status}/${result.value.reason}, expected ${reason}` : result.message
  return {name, ok: result.ok && result.value.status === 'cannot-decide' && result.value.reason === reason, detail}
}

function fileCliChecks(golden: Golden, dir: string): Check[] {
  const sound = scratchFile(
    dir,
    'sound.csv',
    Array.from({length: 54}, (_, i) => soundRow(i)),
  )
  const either = scratchFile(
    dir,
    'either.csv',
    ratingRows([
      [38, [5, 5]],
      [1, [3, 5]],
      [15, [3, 3]],
    ]),
  )
  const noisy = scratchFile(
    dir,
    'noisy.csv',
    Array.from({length: 54}, (_, i) => noisyRow(i)),
  )
  const missing = join(dir, 'missing-golden.json')
  const composite = ['--criterion', 'S-01.c']
  const mean = ['--criterion', 'S-01.c.mean']
  const share = ['--criterion', 'S-01.c.share']
  const edge = scratchFile(
    dir,
    'edge.csv',
    ratingRows([
      [20, [5, 5]],
      [20, [4, 4]],
      [4, [3, 4]],
      [10, [3, 3]],
    ]),
  )
  const times = scratchText(dir, 'times.csv', timesCsv([8.1, 9.2, 10.4, 12, 9.8]))
  const pass46 = scratchText(dir, 's01a-46.csv', csvOfCounts(46, 54))
  const kill40 = scratchText(dir, 's01a-40.csv', csvOfCounts(40, 54))
  const counts = ['--criterion', 'S-01.a', '--counts']
  return [
    acceptCheck(golden, 'counts file at the acceptance count', [...counts, pass46], 'band', 'PASS'),
    acceptCheck(golden, 'counts file hits are counted', [...counts, pass46], 'x', 46),
    acceptCheck(golden, 'counts file trials are counted', [...counts, pass46], 'n', 54),
    acceptCheck(golden, 'counts file below the severe line', [...counts, kill40], 'band', 'KILL'),
    acceptCheck(golden, 'counts file below the severe line is counted', [...counts, kill40], 'x', 40),
    acceptCheck(golden, 'share counts items rated 4+ by both raters', [...share, '--ratings', edge], 'x', 40),
    acceptCheck(golden, 'share at the threshold is scored', [...share, '--ratings', edge], 'band', 'PASS'),
    acceptCheck(golden, 'bare ratings file counts 4s', ['--ratings', edge], 'rated_at_least_4', 40),
    acceptCheck(
      golden,
      'mean of one rater needs no kappa',
      ['--criterion', 'G-05.3', '--ratings', times],
      'band',
      'PASS',
    ),
    reasonCheck(golden, 'share on noisy raters cannot be decided', [...share, '--ratings', noisy], 'kappa-below-floor'),
    exitCheck('process exits 0 on a counts file at the acceptance count', [...counts, pass46], 0, 'PASS'),
    exitCheck('process exits 1 on a counts file below the severe line', [...counts, kill40], 1, 'KILL'),
    exitCheck('process exits 3 on noisy raters for the share', [...share, '--ratings', noisy], 3, null),
    exitCheck('process exits 0 on one rater for a mean', ['--criterion', 'G-05.3', '--ratings', times], 0, 'PASS'),
    acceptCheck(golden, 'composite on sound ratings', [...composite, '--ratings', sound], 'band', 'PASS'),
    acceptCheck(golden, 'composite with a failing share', [...composite, '--ratings', either], 'band', 'REMEDIAL'),
    acceptCheck(
      golden,
      'composite with a failing share on re-run',
      [...composite, '--ratings', either, '--retry'],
      'band',
      'KILL',
    ),
    acceptCheck(golden, 'bare ratings file is described', ['--ratings', sound], 'items', 54),
    acceptCheck(golden, 'bare ratings file shares', ['--ratings', either], 'rated_at_least_4', 38),
    reasonCheck(
      golden,
      'composite on noisy raters cannot be decided',
      [...composite, '--ratings', noisy],
      'kappa-below-floor',
    ),
    reasonCheck(golden, 'mean on noisy raters cannot be decided', [...mean, '--ratings', noisy], 'kappa-below-floor'),
    {
      name: 'option --golden is read',
      ok: parseOptions(['--golden', missing]).golden === missing,
      detail: missing,
    },
    exitCheck('process exits 0 on sound ratings', [...composite, '--ratings', sound], 0, 'PASS'),
    exitCheck('process exits 1 on a failing share', [...composite, '--ratings', either], 1, 'REMEDIAL'),
    exitCheck(
      'process exits 1 on a failing share on re-run',
      [...composite, '--ratings', either, '--retry'],
      1,
      'KILL',
    ),
    exitCheck('process exits 3 on noisy raters', [...composite, '--ratings', noisy], 3, null),
    exitCheck('process exits 3 on noisy raters for the mean', [...mean, '--ratings', noisy], 3, null),
    exitCheck('process exits 0 on a bare ratings file', ['--ratings', sound], 0, null),
    exitCheck(
      'process exits 2 on an unreadable golden file',
      ['--criterion', 'S-01.a', '--x', '46', '--n', '54', '--golden', missing],
      2,
      null,
      'missing-golden.json',
    ),
  ]
}

function scratchChecks(golden: Golden): Check[] {
  const dir = mkdtempSync(join(tmpdir(), 'score-self-test-'))
  try {
    return fileCliChecks(golden, dir)
  } finally {
    rmSync(dir, {recursive: true, force: true})
  }
}

function ratingRows(groups: [number, [number, number]][]): [number, number][] {
  return groups.flatMap(([count, pair]) => Array.from({length: count}, (): [number, number] => pair))
}

function tableOf(groups: [number, [number, number]][]): RatingsTable {
  return parseRatings(csvOfRatings(ratingRows(groups)), 'self-test')
}

function near(actual: number | null, expected: number): boolean {
  return actual !== null && Math.abs(actual - expected) < TOLERANCE
}

function asymmetricKappaChecks(): Check[] {
  const table = tableOf([
    [28, [4, 4]],
    [13, [4, 5]],
    [13, [5, 5]],
  ])
  const kappa = requireKappa('S-01.c', table)
  const pE = (41 * 28 + 13 * 26) / 54 ** 2
  const pO = 41 / 54
  const expected = (pO - pE) / (1 - pE)
  const gate = kappaGate('S-01.c', kappa)?.reason ?? null
  return [
    {
      name: 'kappa chance agreement uses both raters marginals',
      ok: Math.abs(kappa.pE - pE) < TOLERANCE,
      detail: `${kappa.pE}, hand value ${pE}`,
    },
    {
      name: 'kappa under unequal marginals',
      ok: near(kappa.kappa, expected),
      detail: `${kappa.kappa}, hand value ${expected}`,
    },
    {name: 'kappa gate passes at kappa 0.509', ok: gate === null, detail: `${gate}`},
  ]
}

function compositeChecks(golden: Golden): Check[] {
  const id = 'S-01.c'
  const parts = golden.composites[id] ?? []
  const decide = (table: RatingsTable): Decision => decideRatingsTable(golden, id, parts, table, false, 'self-test')
  const split = tableOf([
    [27, [3, 3]],
    [27, [5, 5]],
  ])
  const discordant = tableOf([
    [38, [5, 5]],
    [1, [3, 5]],
    [15, [3, 3]],
  ])
  const noisy = ratingsTable(noisyRow)
  return [
    {
      name: 'share counts items rated 4+ by both raters',
      ok: sharesOf(discordant, 4, 'self-test') === 38,
      detail: '38 of 54',
    },
    expectBand('failing share with passing mean is the verdict', decide(split), 'fail', 'kill'),
    expectBand('discordant raters leave the share remedial', decide(discordant), 'fail', 'remedial'),
    expectBand('ratings path gates on kappa', decide(noisy), 'cannot-decide', 'kappa-below-floor'),
    expectBand('ratings path passes sound raters', decide(ratingsTable(soundRow)), 'pass', null),
  ]
}

function selfTest(golden: Golden): Decision {
  const groups: [string, () => Check[]][] = [
    ['count rows', () => golden.counts.flatMap(checkCountRow)],
    ['mean rows', () => golden.means.flatMap(checkMeanRow)],
    ['headline rows', () => golden.headline.flatMap((h) => checkHeadline(golden, h))],
    ['t quantiles', () => checkT(golden)],
    ['confidence intervals', () => checkCi(golden)],
    ['normal tail', () => checkNormal()],
    ['mirror rows', () => checkMirror(golden)],
    ['count rules', () => checkCountRules()],
    ['kappa', () => checkKappa(golden)],
    ['bands', () => bandChecks(golden)],
    ['ratings', () => ratingsChecks(golden)],
    ['parsing', () => parsingChecks()],
    ['summary line', () => summaryChecks()],
    ['asymmetric kappa', () => asymmetricKappaChecks()],
    ['composite', () => compositeChecks(golden)],
    ['options', () => optionChecks(golden)],
    ['valid boundary inputs', () => boundaryChecks(golden)],
    ['invalid inputs', () => invalidInputChecks(golden)],
    ['file inputs', () => scratchChecks(golden)],
    ['exit codes', () => exitCodeChecks()],
  ]
  const checks = groups.flatMap(([label, build]) => guarded(label, build))
  const failed = checks.filter((check) => !check.ok)
  const criteria = golden.counts.length + golden.means.length
  const summary = `${RIG} self-test criteria=${criteria} checks=${checks.length} failed=${failed.length}`
  return {
    status: failed.length === 0 ? 'pass' : 'fail',
    reason: failed.length === 0 ? null : SELF_TEST_FAILED,
    lines: [
      ...golden.headline.map((h) => headlineLine(golden, h)),
      summary,
      ...failed.map((check) => `FAIL ${check.name}: ${check.detail}`),
    ],
    metrics: {checks: checks.length, failed: failed.length, criteria},
    thresholds: {failed: 0},
  }
}

const NUMBER_TEXT = /^[+-]?(\d+\.?\d*|\.\d+)(e[+-]?\d+)?$/i

function parseNumberText(value: string): number | null {
  const parsed = Number(value)
  return NUMBER_TEXT.test(value.trim()) && Number.isFinite(parsed) ? parsed : null
}

function readNonNegative(value: string | undefined, name: string): number | null {
  if (value === undefined) return null
  const parsed = parseNumberText(value)
  if (parsed === null || parsed < 0) {
    throw new Error(`--${name} must be a non-negative number, got '${value}'`)
  }
  return parsed
}

function readInteger(value: string | undefined, name: string): number | null {
  const parsed = readNonNegative(value, name)
  if (parsed !== null && !Number.isInteger(parsed)) throw new Error(`--${name} must be an integer, got '${value}'`)
  return parsed
}

function readPositiveInteger(value: string | undefined, name: string): number | null {
  const parsed = readInteger(value, name)
  if (parsed !== null && parsed < 1) throw new Error(`--${name} must be at least 1, got '${value}'`)
  return parsed
}

function readFraction(value: string | undefined, name: string): number | null {
  const parsed = readNonNegative(value, name)
  if (parsed !== null && parsed > 1) throw new Error(`--${name} must be between 0 and 1, got '${value}'`)
  return parsed
}

function readAlpha(value: string | undefined): number {
  const parsed = readFraction(value, 'alpha')
  if (parsed === null) return CONFIDENCE_ALPHA
  if (parsed === 0 || parsed === 1) throw new Error(`--alpha must be strictly between 0 and 1, got '${value}'`)
  return parsed
}

function defaultGoldenPath(): string {
  return join(dirname(fileURLToPath(import.meta.url)), 'score-golden.json')
}

function parseOptions(argv: string[]): Options {
  const {values} = parseArgs({
    args: argv,
    options: {
      'self-test': {type: 'boolean'},
      criterion: {type: 'string'},
      ratings: {type: 'string'},
      counts: {type: 'string'},
      golden: {type: 'string'},
      x: {type: 'string'},
      n: {type: 'string'},
      rate: {type: 'string'},
      alpha: {type: 'string'},
      bad: {type: 'string'},
      upper: {type: 'boolean'},
      retry: {type: 'boolean'},
    },
    strict: true,
  })
  return {
    selfTest: values['self-test'] === true,
    criterion: values.criterion,
    ratings: values.ratings,
    counts: values.counts,
    golden: values.golden ?? defaultGoldenPath(),
    x: readInteger(values.x, 'x'),
    n: readPositiveInteger(values.n, 'n'),
    rate: readFraction(values.rate, 'rate'),
    alpha: readAlpha(values.alpha),
    bad: readFraction(values.bad, 'bad'),
    upper: values.upper === true,
    retry: values.retry === true,
  }
}

function readRatingsFile(path: string): RatingsTable {
  return parseRatings(readFileSync(path, 'utf8'), path)
}

function countsFromFile(c: CountCriterion, path: string, retry: boolean): Decision {
  const outcomes = parseCounts(readFileSync(path, 'utf8'), path)
  return decideCount(c, outcomes.filter((o) => o.hit).length, outcomes.length, retry)
}

function countsFromRatings(c: CountCriterion, path: string, retry: boolean): Decision {
  if (c.ratingsMin === null) throw new Error(`${c.id}: takes a counts CSV (item,outcome), not ratings`)
  const table = readRatingsFile(path)
  return decideCount(c, sharesOf(table, c.ratingsMin, path), table.items.length, retry)
}

function requireWithin(x: number | null, n: number): void {
  if (x !== null && x > n) throw new Error(`--x ${x} exceeds the number of trials n=${n}`)
}

function planOrObserved(c: CountCriterion, options: Options): Decision {
  const n = options.n ?? c.n
  requireWithin(options.x, n)
  return options.x === null ? describePlan(c, n) : decideCount(c, options.x, n, options.retry)
}

function decideFromCounts(c: CountCriterion, options: Options): Decision {
  if (options.counts !== undefined) return countsFromFile(c, options.counts, options.retry)
  if (options.ratings !== undefined) return countsFromRatings(c, options.ratings, options.retry)
  return planOrObserved(c, options)
}

function needsKappaFor(golden: Golden, id: string): boolean {
  return golden.composites[id] !== undefined || golden.means.some((m) => m.id === id && m.needsKappa)
}

function requireRatingsPath(options: Options, id: string): string {
  if (options.ratings === undefined) throw new Error(`${id}: needs --ratings <csv> with header item,rater,value`)
  return options.ratings
}

function decideRatingsTable(
  golden: Golden,
  id: string,
  parts: string[],
  table: RatingsTable,
  retry: boolean,
  where: string,
): Decision {
  const kappa = needsKappaFor(golden, id) ? requireKappa(id, table) : null
  const gate = kappa === null ? null : kappaGate(id, kappa)
  return gate ?? ratingsDecision(id, parts, golden, table, retry, kappa, where)
}

function decideRatingsCriterion(golden: Golden, options: Options, id: string, parts: string[]): Decision {
  const path = requireRatingsPath(options, id)
  return decideRatingsTable(golden, id, parts, readRatingsFile(path), options.retry, path)
}

function kappaTableFor(c: CountCriterion, options: Options): RatingsTable | null {
  return c.needsKappa && options.ratings !== undefined ? readRatingsFile(options.ratings) : null
}

function decideCountCriterion(c: CountCriterion, options: Options): Decision {
  const table = kappaTableFor(c, options)
  const gate = table === null ? null : kappaGate(c.id, requireKappa(c.id, table))
  return gate ?? decideFromCounts(c, options)
}

function ratingsParts(golden: Golden, id: string): string[] | null {
  return golden.composites[id] ?? (golden.means.some((m) => m.id === id) ? [id] : null)
}

function decideCriterion(golden: Golden, options: Options, id: string): Decision {
  const parts = ratingsParts(golden, id)
  if (parts !== null) return decideRatingsCriterion(golden, options, id, parts)
  return decideCountCriterion(findCount(golden, id), options)
}

function decideAdHoc(options: Options): Decision {
  if (options.n === null || options.rate === null) {
    throw new Error('give --self-test, --criterion <id>, --ratings <csv>, or --n <int> with --rate <p>')
  }
  const c = adHocCriterion(options.n, options.rate, options.alpha, options.bad, options.upper)
  return planOrObserved(c, options)
}

function decideOptions(golden: () => Golden, options: Options): Decision {
  if (options.criterion !== undefined) return decideCriterion(golden(), options, options.criterion)
  if (options.ratings !== undefined) return describeRatings(readRatingsFile(options.ratings), options.ratings)
  return decideAdHoc(options)
}

function run(argv: string[]): Decision {
  const options = parseOptions(argv)
  const golden = (): Golden => loadGolden(options.golden)
  return options.selfTest ? selfTest(golden()) : decideOptions(golden, options)
}

function main(): number {
  try {
    const decision = run(process.argv.slice(2))
    process.stdout.write(`${[...decision.lines, summaryLine(decision)].join('\n')}\n`)
    return decision.reason === SELF_TEST_FAILED ? 1 : EXIT_CODES[decision.status]
  } catch (error) {
    process.stderr.write(`${RIG} usage error: ${error instanceof Error ? error.message : String(error)}\n`)
    return EXIT_CODES.usage
  }
}

process.exitCode = main()
