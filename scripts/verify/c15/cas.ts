import {mkdirSync} from 'node:fs'
import {dirname, resolve} from 'node:path'
import process from 'node:process'
import {parseArgs} from 'node:util'
import * as wire from '../sync-cas/wire.ts'
import {
  CAP_FACTOR,
  CPU_FLOOR,
  Q3,
  emitSummary,
  failure,
  failureOf,
  hostNotQuiet,
  nearestRank,
  openLog,
  prepareControlBin,
  q1Line,
  q2Line,
  runPaired,
  startProbe,
  type Probe,
  type Sample,
} from './paired.ts'

type Args = {api: string; work: string; log: string; n: number}

type Prepared = {projects: string[]; chains: {names: string[]}[]}

const USAGE = 'usage: cas.ts --api <base-url> --work <dir> --log <file> [--n <int>]'
const DEFAULT_N = 3
const WINDOW_SECONDS = 15
const RATE = 20
const PROJECTS = 2
const REQUEST_TIMEOUT_MS = 5000
const SETTLE_MS = 5000
const ID = 'S-07'
const CAS_PER_WINDOW = RATE * WINDOW_SECONDS * PROJECTS

function readArgs(): Args | string {
  try {
    const parsed = parseArgs({
      args: process.argv.slice(2),
      options: {api: {type: 'string'}, work: {type: 'string'}, log: {type: 'string'}, n: {type: 'string'}},
      allowPositionals: false,
    })
    const {api, work, log} = parsed.values
    const n = parsed.values.n === undefined ? DEFAULT_N : Number(parsed.values.n)
    if (api === undefined || work === undefined || log === undefined) return '--api, --work and --log are required'
    if (!Number.isInteger(n) || n < 1) return '--n must be a positive integer'
    return {api, work: resolve(work), log: resolve(log), n}
  } catch (error) {
    return error instanceof Error ? error.message : String(error)
  }
}

function endpoint(api: string, project: string): wire.Endpoint {
  return {base: api, project, client: 'load', timeoutMs: REQUEST_TIMEOUT_MS}
}

async function prepareProject(api: string, project: string): Promise<{names: string[]}> {
  const target = endpoint(api, project)
  const refs = wire.fixtures()
  for (const fixture of refs.objects) await wire.putObject(target, fixture.name, fixture.text, `load-fx-${project}`)
  const names: string[] = []
  const count = RATE * WINDOW_SECONDS
  for (let i = 0; i < count; i += 1) {
    const parent = names[i - 1]
    const parents = parent === undefined ? [] : [parent]
    const made = wire.makeEnvelope('snapshot', {tx: null, tag: `load-${project}-${i}`, parents, seq: i + 1})
    names.push(made.name)
    const put = await wire.putObject(target, made.name, made.text, `load-put-${project}-${i}`)
    if (!put.ok) throw failure('infra', `prepare PUT failed: ${put.error}`)
  }
  return {names}
}

async function prepareWindows(api: string, windows: number): Promise<Prepared[]> {
  const prepared: Prepared[] = []
  for (let w = 1; w <= windows; w += 1) {
    const projects = Array.from({length: PROJECTS}, (_, p) => `load-w${w}-${process.pid}-p${p}`)
    const chains = await Promise.all(projects.map((project) => prepareProject(api, project)))
    prepared.push({projects, chains})
  }
  return prepared
}

async function drive(api: string, project: string, names: string[], latencies: number[]): Promise<number> {
  const target = endpoint(api, project)
  const started = performance.now()
  let bad = 0
  for (let i = 0; i < names.length; i += 1) {
    const due = started + (i * 1000) / RATE
    const wait = due - performance.now()
    if (wait > 0) await new Promise((done) => setTimeout(done, wait))
    const begun = performance.now()
    const name = names[i] ?? ''
    const parent = names[i - 1]
    const outcome = await wire.casRef(
      target,
      'branches/load',
      {expected: parent ?? null, next: name, closure: [name]},
      `load-${project}-${i}`,
    )
    latencies.push(performance.now() - begun)
    if (outcome.kind !== 'ok') bad += 1
  }
  return bad
}

async function window(api: string, prepared: Prepared): Promise<Sample> {
  const cpuBefore = process.cpuUsage()
  const wallBefore = performance.now()
  const latencies: number[] = []
  const bads = await Promise.all(
    prepared.projects.map((project, p) => drive(api, project, prepared.chains[p]?.names ?? [], latencies)),
  )
  const wall = (performance.now() - wallBefore) / 1000
  const used = process.cpuUsage(cpuBefore)
  const clean = bads.every((bad) => bad === 0) && latencies.length === CAS_PER_WINDOW
  return {
    cpu: (used.user + used.system) / 1e6,
    wall,
    exit: clean ? 0 : 1,
    value: nearestRank(latencies, 95) ?? Number.NaN,
  }
}

async function sample(args: Args): Promise<number> {
  const rig = 'C15.cas'
  const sut = {bin: null, rev: null}
  if (!wire.bridgeAvailable()) {
    const reason = 'tool-absent:napl-bench'
    return emitSummary({rig, status: 'cannot-decide', reason, metrics: {bridge: wire.bridgeBin()}, thresholds: {}, sut})
  }
  const bin = prepareControlBin(args.work)
  mkdirSync(dirname(args.log), {recursive: true})
  const emit = openLog(args.log, bin)
  const cap = CAP_FACTOR * args.n
  const prepStart = performance.now()
  const prepared = await prepareWindows(args.api, cap)
  emit(`prep: windows=${cap} wall_s=${((performance.now() - prepStart) / 1000).toFixed(1)}`)
  await new Promise((done) => setTimeout(done, SETTLE_MS))
  const holder: {probe: Probe | null} = {probe: null}
  const result = await runPaired({
    emit,
    bin,
    unit: 'cas-window',
    n: args.n,
    scope: 'sample',
    take: (index) => window(args.api, prepared[index - 1] ?? {projects: [], chains: []}),
    q1: (index) => {
      holder.probe = startProbe()
      return q1Line(`window=${index}`, holder.probe)
    },
    q2: (index, stats) => {
      if (holder.probe === null) throw failure('infra', 'Q2 requested before Q1')
      return q2Line(`window=${index}`, holder.probe, stats, 'kept_before')
    },
  })
  const median = nearestRank(result.values, 50)
  const metrics = {
    n: args.n,
    kept: result.kept,
    attempts: result.attempts,
    controls_passed: result.controlsPassed,
    controls_total: result.controlsTotal,
    median_p95_ms: median,
    kept_window_p95_ms: result.values,
    window_s: WINDOW_SECONDS,
    rate_per_project: RATE,
    projects: PROJECTS,
  }
  const thresholds = {n: args.n, cap, q3: Q3, cpu_floor: CPU_FLOOR}
  const verdict =
    median === null
      ? 'no kept window'
      : `median_p95_ms=${median.toFixed(1)} samples=${result.kept} windows=${result.attempts}`
  emit(verdict)
  if (result.kept >= args.n) return emitSummary({rig, status: 'pass', reason: null, metrics, thresholds, sut})
  process.stderr.write(`${hostNotQuiet(ID, result, args.n)}\n`)
  return emitSummary({rig, status: 'cannot-decide', reason: 'host-not-quiet', metrics, thresholds, sut})
}

async function main(): Promise<number> {
  const args = readArgs()
  if (typeof args === 'string') {
    process.stderr.write(`cas.ts: ${args}\n${USAGE}\n`)
    return 2
  }
  try {
    return await sample(args)
  } catch (error) {
    const cause = failureOf(error)
    if (cause === null) throw error
    process.stderr.write(`cas.ts: ${cause.reason}: ${cause.detail}\n`)
    const metrics = {detail: cause.detail}
    return emitSummary({
      rig: 'C15.cas',
      status: 'cannot-decide',
      reason: cause.reason,
      metrics,
      thresholds: {},
      sut: {bin: null, rev: null},
    })
  }
}

process.exit(await main())
