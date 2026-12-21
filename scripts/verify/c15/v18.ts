import {spawnSync} from 'node:child_process'
import {
  accessSync,
  appendFileSync,
  closeSync,
  constants,
  existsSync,
  mkdirSync,
  openSync,
  readdirSync,
  statSync,
} from 'node:fs'
import {dirname, join, resolve} from 'node:path'
import process from 'node:process'
import {parseArgs} from 'node:util'
import {
  CAP_FACTOR,
  CPU_FLOOR,
  Q3,
  childCpuSeconds,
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
  type RunStats,
  type Sample,
} from './paired.ts'

type Args = {
  sut: string
  fixtures: string
  scratch: string
  work: string
  log: string
  n: number
  harness: string
  runIndex: number
}

type Payload = {event: string; path: string}

type Dirs = {workspace: string; home: string; xdg: string}

const EVENTS = [
  'session-start',
  'prompt',
  'pre-tool',
  'post-tool',
  'subagent-start',
  'subagent-stop',
  'stop',
  'session-end',
]
const HARNESSES = ['claude-code', 'codex', 'cursor', 'copilot', 'generic']
const USAGE =
  'usage: v18.ts --sut <bin> --fixtures <dir> --scratch <dir> --log <file> --harness <name> --run-index <int> [--n <int>] [--work <dir>]'
const DEFAULT_N = 1000
const SUT_TIMEOUT_MS = 60000
const ID = 'V-18'
const ENTRY = /^(.+)-(\d+)\.json$/

function positiveInt(text: string | undefined, fallback: number | null): number | null {
  if (text === undefined) return fallback
  const value = Number(text)
  return Number.isInteger(value) && value >= 1 ? value : null
}

function readArgs(): Args | string {
  try {
    const parsed = parseArgs({
      args: process.argv.slice(2),
      options: {
        sut: {type: 'string'},
        fixtures: {type: 'string'},
        scratch: {type: 'string'},
        work: {type: 'string'},
        log: {type: 'string'},
        n: {type: 'string'},
        harness: {type: 'string'},
        'run-index': {type: 'string'},
      },
      allowPositionals: false,
    })
    const {sut, fixtures, scratch, work, log, harness} = parsed.values
    const n = positiveInt(parsed.values.n, DEFAULT_N)
    const runIndex = positiveInt(parsed.values['run-index'], null)
    if (sut === undefined || fixtures === undefined || scratch === undefined || log === undefined) {
      return '--sut, --fixtures, --scratch, --log, --harness and --run-index are required'
    }
    if (harness === undefined || !HARNESSES.includes(harness)) return `--harness must be one of ${HARNESSES.join(', ')}`
    if (n === null || runIndex === null) return '--n and --run-index must be positive integers'
    return {
      sut: resolve(sut),
      fixtures: resolve(fixtures),
      scratch: resolve(scratch),
      work: resolve(work ?? scratch),
      log: resolve(log),
      n,
      harness,
      runIndex,
    }
  } catch (error) {
    return error instanceof Error ? error.message : String(error)
  }
}

function eventEntries(directory: string): {order: number; number: number; event: string; path: string}[] {
  const found: {order: number; number: number; event: string; path: string}[] = []
  for (const name of readdirSync(directory)) {
    const match = ENTRY.exec(name)
    const event = match?.[1] ?? ''
    if (match !== null && EVENTS.includes(event)) {
      found.push({order: EVENTS.indexOf(event), number: Number(match[2]), event, path: join(directory, name)})
    }
  }
  return found.toSorted((a, b) => a.order - b.order || a.number - b.number)
}

function corpus(fixtures: string, harness: string): Payload[] {
  const directory = join(fixtures, harness)
  if (!existsSync(directory)) return []
  const versions = readdirSync(directory)
    .filter((name) => statSync(join(directory, name)).isDirectory())
    .toSorted()
  return versions.flatMap((version) => eventEntries(join(directory, version)).map(({event, path}) => ({event, path})))
}

function prepareDirs(scratch: string): Dirs {
  const dirs = {workspace: join(scratch, 'workspace'), home: join(scratch, 'home'), xdg: join(scratch, 'xdg')}
  for (const path of Object.values(dirs)) mkdirSync(path, {recursive: true})
  return dirs
}

function runHook(args: Args, dirs: Dirs, payload: Payload): Sample {
  const env = {
    PATH: process.env['PATH'] ?? '',
    HOME: dirs.home,
    XDG_DATA_HOME: dirs.xdg,
    NAPL_BENCH_HARNESS: args.harness,
    NAPL_BENCH_EVENT: payload.event,
  }
  const fd = openSync(payload.path, 'r')
  const cpuBefore = childCpuSeconds()
  const started = process.hrtime.bigint()
  const run = spawnSync(args.sut, ['hook', args.harness, payload.event], {
    stdio: [fd, 'ignore', 'ignore'],
    env,
    cwd: dirs.workspace,
    timeout: SUT_TIMEOUT_MS,
    killSignal: 'SIGKILL',
  })
  const wall = Number(process.hrtime.bigint() - started) / 1e9
  const cpu = childCpuSeconds() - cpuBefore
  closeSync(fd)
  if (run.error !== undefined && !('code' in run.error && run.error.code === 'ETIMEDOUT')) {
    throw failure('sut-absent', `${args.sut}: ${run.error.message}`)
  }
  return {cpu, wall, exit: run.status ?? 1, value: wall * 1000}
}

function windowLines(label: string): {q1: () => string; q2: (index: number, stats: RunStats) => string} {
  const holder: {probe: Probe | null} = {probe: null}
  return {
    q1: () => {
      holder.probe = startProbe()
      return q1Line(label, holder.probe)
    },
    q2: (_index, stats) => {
      if (holder.probe === null) throw failure('infra', 'Q2 requested before Q1')
      return q2Line(label, holder.probe, stats)
    },
  }
}

function figures(values: number[]): Record<string, number | null> {
  return {
    p50_ms: nearestRank(values, 50),
    p95_ms: nearestRank(values, 95),
    p99_ms: nearestRank(values, 99),
    max_ms: nearestRank(values, 100),
  }
}

async function sample(args: Args): Promise<number> {
  const sut = {bin: args.sut, rev: null}
  const rig = 'C15.v18'
  try {
    accessSync(args.sut, constants.X_OK)
  } catch {
    return emitSummary({
      rig,
      status: 'cannot-decide',
      reason: 'sut-absent',
      metrics: {harness: args.harness},
      thresholds: {},
      sut,
    })
  }
  const payloads = corpus(args.fixtures, args.harness)
  if (payloads.length === 0) {
    return emitSummary({
      rig,
      status: 'cannot-decide',
      reason: 'corpus-undersized',
      metrics: {payloads: 0},
      thresholds: {},
      sut,
    })
  }
  const dirs = prepareDirs(args.scratch)
  const bin = prepareControlBin(args.work)
  mkdirSync(dirname(args.log), {recursive: true})
  const emit = openLog(args.log, bin)
  const label = `${args.harness}#${args.runIndex}`
  const lines = windowLines(label)
  const result = await runPaired({
    emit,
    bin,
    unit: 'hook',
    n: args.n,
    scope: 'run',
    take: (index) => runHook(args, dirs, payloads[(index - 1) % payloads.length] ?? {event: '', path: ''}),
    q1: lines.q1,
    q2: lines.q2,
  })
  const measured = figures(result.values)
  const metrics = {
    harness: args.harness,
    run: args.runIndex,
    n: args.n,
    kept: result.kept,
    attempts: result.attempts,
    controls_passed: result.controlsPassed,
    controls_total: result.controlsTotal,
    payloads: payloads.length,
    ...measured,
  }
  const complete = result.kept >= args.n
  appendFileSync(args.log, `RESULT ${JSON.stringify({window: label, complete, ...metrics})}\n`)
  const thresholds = {n: args.n, cap: CAP_FACTOR * args.n, q3: Q3, cpu_floor: CPU_FLOOR}
  if (complete) return emitSummary({rig, status: 'pass', reason: null, metrics, thresholds, sut})
  process.stderr.write(`${hostNotQuiet(ID, result, args.n)}\n`)
  return emitSummary({rig, status: 'cannot-decide', reason: 'host-not-quiet', metrics, thresholds, sut})
}

async function main(): Promise<number> {
  const args = readArgs()
  if (typeof args === 'string') {
    process.stderr.write(`v18.ts: ${args}\n${USAGE}\n`)
    return 2
  }
  try {
    return await sample(args)
  } catch (error) {
    const cause = failureOf(error)
    if (cause === null) throw error
    process.stderr.write(`v18.ts: ${cause.reason}: ${cause.detail}\n`)
    const sut = {bin: args.sut, rev: null}
    return emitSummary({
      rig: 'C15.v18',
      status: 'cannot-decide',
      reason: cause.reason,
      metrics: {detail: cause.detail},
      thresholds: {},
      sut,
    })
  }
}

process.exitCode = await main()
