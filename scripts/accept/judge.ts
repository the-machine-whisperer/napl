import {parseArgs} from 'node:util'
import {show} from './secrets.ts'

export type Status = 'pass' | 'fail' | 'cannot-decide'
export type Bar = {claim: number; alpha: number; bad: number; planned: number; severe: number}
export type Floor = {least: number; of: number}
export type Verdict = {
  status: Status
  band: 'accept' | 'fresh-sample' | 'fail' | 'empty'
  x: number
  n: number
  interval: [number, number]
  k: number
  severe: number
  ff: number
  fp: number
}

export const BARS = {
  gate: {claim: 0.95, alpha: 0.1, bad: 0.75, planned: 64, severe: 45},
  oneCell: {claim: 0.95, alpha: 0.1, bad: 0.75, planned: 28, severe: 17},
  soloReview: {claim: 0.95, alpha: 0.045, bad: 0.75, planned: 112, severe: 79},
  teamReview: {claim: 0.95, alpha: 0.1, bad: 0.75, planned: 112, severe: 79},
  soloAuto: {claim: 0.95, alpha: 0.045, bad: 0.75, planned: 32, severe: 23},
  nightlyCapture: {claim: 0.98, alpha: 0.1, bad: 0.93, planned: 280, severe: 252},
  gateCapture: {claim: 0.98, alpha: 0.1, bad: 0.93, planned: 200, severe: 180},
  gateDispositions: {claim: 0.95, alpha: 0.1, bad: 0.85, planned: 200, severe: 170},
} satisfies Record<string, Bar>

function chances(n: number, p: number): number[] {
  let choose = 0
  return Array.from({length: n + 1}, (_, i) => {
    if (i > 0) choose += Math.log(n - i + 1) - Math.log(i)
    return Math.exp(choose + i * Math.log(p) + (n - i) * Math.log1p(-p))
  })
}

export function below(k: number, n: number, p: number): number {
  return chances(n, p)
    .slice(0, k)
    .reduce((sum, one) => sum + one, 0)
}

export function accept(n: number, claim: number, alpha: number): number {
  let sum = 0
  let k = 0
  for (const [i, one] of chances(n, claim).entries()) {
    sum += one
    if (sum > alpha || i === n) break
    k = i + 1
  }
  return k
}

function root(rising: (p: number) => number, target: number): number {
  let low = 0
  let high = 1
  for (let step = 0; step < 50; step += 1) {
    const middle = (low + high) / 2
    if (rising(middle) < target) low = middle
    else high = middle
  }
  return Math.round(low * 10000) / 10000
}

export function interval(x: number, n: number): [number, number] {
  const lower = x === 0 ? 0 : root((p) => 1 - below(x, n, p), 0.05)
  const upper = x === n ? 1 : root((p) => 1 - below(x + 1, n, p), 0.95)
  return [lower, upper]
}

export function judge(x: number, n: number, bar: Bar): Verdict {
  const k = accept(n, bar.claim, bar.alpha)
  const severe = Math.ceil((n * bar.severe) / bar.planned - 1e-9)
  const empty = n === 0
  const band = empty ? 'empty' : x >= k ? 'accept' : x >= severe ? 'fresh-sample' : 'fail'
  const status = band === 'accept' ? 'pass' : band === 'fail' ? 'fail' : 'cannot-decide'
  const round = (value: number) => Math.round(value * 10000) / 10000
  const ff = round(below(k, n, bar.claim))
  const fp = round(1 - below(k, n, bar.bad))
  return {status, band, x, n, interval: interval(x, n), k, severe, ff, fp}
}

export function floor(n: number, bar: Floor): number {
  return Math.ceil((n * bar.least) / bar.of - 1e-9)
}

export function emit(line: {
  rig: string
  status: Status
  reason: string | null
  metrics: Record<string, unknown>
  thresholds: Record<string, unknown>
  bin: string | null
}): number {
  const {bin, ...rest} = line
  const rev = process.env['NAPL_REV'] ?? ''
  const sut = {bin, rev: /^[0-9a-f]{7,40}$/.test(rev) ? rev : null}
  show(JSON.stringify({v: 1, ...rest, sut, seed: null}))
  return line.status === 'pass' ? 0 : line.status === 'fail' ? 1 : 3
}

function selfTest(): number {
  const table: [number, number, number, number][] = [
    [64, 0.95, 0.1, 58],
    [28, 0.95, 0.1, 25],
    [112, 0.95, 0.045, 102],
    [112, 0.95, 0.1, 103],
    [32, 0.95, 0.045, 28],
    [280, 0.98, 0.1, 271],
    [200, 0.98, 0.1, 193],
    [200, 0.95, 0.1, 186],
  ]
  const wrong = table.filter(([n, p, alpha, k]) => accept(n, p, alpha) !== k)
  const checks: [string, boolean][] = [
    ['the counts of the tables of plan 02 section 4.5', wrong.length === 0],
    ['one below k is offered a fresh sample', judge(57, 64, BARS.gate).band === 'fresh-sample'],
    ['below the severe line fails', judge(44, 64, BARS.gate).status === 'fail'],
    ['the count passes', judge(58, 64, BARS.gate).status === 'pass'],
    ['the exact interval of 42 of 48', interval(42, 48).join() === '0.7681,0.9441'],
    ['no run is never a pass', judge(0, 0, BARS.gate).status === 'cannot-decide'],
  ]
  const failed = checks.filter(([, holds]) => !holds).map(([name]) => name)
  return emit({
    rig: 'V-20',
    status: failed.length === 0 ? 'pass' : 'fail',
    reason: failed.length === 0 ? null : failed.join('; '),
    metrics: {checks: checks.length, wrongCounts: wrong},
    thresholds: {},
    bin: null,
  })
}

if (import.meta.filename === process.argv[1]) {
  const {values} = parseArgs({options: {'self-test': {type: 'boolean'}}})
  if (values['self-test']) process.exit(selfTest())
  process.stderr.write('usage: judge.ts --self-test\n')
  process.exit(2)
}
