import {spawnSync} from 'node:child_process'
import {createHash} from 'node:crypto'
import {
  appendFileSync,
  closeSync,
  existsSync,
  mkdirSync,
  openSync,
  readFileSync,
  readSync,
  readdirSync,
  statSync,
  writeFileSync,
  writeSync,
} from 'node:fs'
import {resolve} from 'node:path'
import process from 'node:process'

export const DIGEST = '254bcc3fc4f27172636df4bf32de9f107f620d559b20d760197e452b97453917'
export const COLUMNS = 'columns: seq kind unit idx cpu wall ratio kept ctl_prev ctl_next value_ms exit digest reason'
export const Q3 = 0.95
export const CPU_FLOOR = 0.05
export const CAP_FACTOR = 3
export const CONTROL_BIN_BYTES = 134217728

const CLOCK_TICKS = 100
const CHUNK_BYTES = 4194304

export type Status = 'pass' | 'fail' | 'cannot-decide'

export type Summary = {
  rig: string
  status: Status
  reason: string | null
  metrics: Record<string, unknown>
  thresholds: Record<string, unknown>
  sut: {bin: string | null; rev: string | null}
}

export type ControlBin = {path: string; digest: string}

export type ControlRead = {
  cpu: number
  wall: number
  ratio: number
  cpuText: string
  wallText: string
  ratioText: string
  digest: string
  ok: boolean
}

export type Sample = {cpu: number; wall: number; exit: number; value: number}

export type RunStats = {attempts: number; kept: number; controlsPassed: number; controlsTotal: number}

export type Probe = {
  load1: string
  foreign: number
  busy0: number
  self0: number
  child0: number
  started: number
}

export type PairedPlan = {
  emit: (line: string) => void
  bin: ControlBin
  unit: string
  n: number
  scope: 'run' | 'sample'
  take: (index: number) => Promise<Sample> | Sample
  q1: (index: number) => string
  q2: (index: number, stats: RunStats) => string
}

export type PairedResult = RunStats & {values: number[]}

const EXIT_CODES: Record<Status, number> = {pass: 0, fail: 1, 'cannot-decide': 3}

export function emitSummary(summary: Summary): number {
  const line = {
    v: 1,
    rig: summary.rig,
    status: summary.status,
    reason: summary.reason,
    metrics: summary.metrics,
    thresholds: summary.thresholds,
    sut: summary.sut,
    seed: null,
  }
  process.stdout.write(`${JSON.stringify(line)}\n`)
  return EXIT_CODES[summary.status]
}

export function failure(reason: string, detail: string): Error {
  return Object.assign(new Error(detail), {reason})
}

export function failureOf(error: unknown): {reason: string; detail: string} | null {
  if (error instanceof Error && 'reason' in error && typeof error.reason === 'string') {
    return {reason: error.reason, detail: error.message}
  }
  return null
}

export function controlScript(): string {
  return resolve(import.meta.dirname, 'control.sh')
}

export function sha256Text(text: string | Buffer): string {
  return createHash('sha256').update(text).digest('hex')
}

export function sha256File(path: string): string {
  const hash = createHash('sha256')
  const buffer = Buffer.alloc(CHUNK_BYTES)
  const fd = openSync(path, 'r')
  try {
    for (
      let read = readSync(fd, buffer, 0, CHUNK_BYTES, null);
      read > 0;
      read = readSync(fd, buffer, 0, CHUNK_BYTES, null)
    ) {
      hash.update(buffer.subarray(0, read))
    }
  } finally {
    closeSync(fd)
  }
  return hash.digest('hex')
}

function writeZeros(path: string): void {
  const zeros = Buffer.alloc(CHUNK_BYTES)
  const fd = openSync(path, 'w')
  try {
    for (let written = 0; written < CONTROL_BIN_BYTES; written += CHUNK_BYTES) {
      writeSync(fd, zeros)
    }
  } finally {
    closeSync(fd)
  }
}

export function prepareControlBin(work: string): ControlBin {
  const directory = resolve(work)
  mkdirSync(directory, {recursive: true})
  const path = resolve(directory, 'control.bin')
  if (!existsSync(path) || statSync(path).size !== CONTROL_BIN_BYTES) writeZeros(path)
  const digest = sha256File(path)
  if (digest !== DIGEST) throw failure('control-bin-digest', `${path} digests to ${digest}, want ${DIGEST}`)
  return {path, digest}
}

export function controlLine(bin: ControlBin): string {
  const script = controlScript()
  return `control: ${script} sha256=${sha256Text(readFileSync(script))} bin=${bin.path} bin_sha256=${bin.digest}`
}

export function openLog(path: string, bin: ControlBin, preamble: string[] = []): (line: string) => void {
  writeFileSync(path, '')
  const emit = (line: string): void => appendFileSync(path, `${line}\n`)
  for (const line of preamble) emit(line)
  emit(controlLine(bin))
  emit(COLUMNS)
  return emit
}

export function readControl(bin: ControlBin): ControlRead {
  const run = spawnSync('bash', [controlScript(), bin.path], {encoding: 'utf8'})
  if (run.error !== undefined || run.status !== 0) {
    throw failure('infra', `control.sh failed: ${run.error?.message ?? `exit ${run.status}`} ${run.stderr}`.trim())
  }
  const [cpuText = '', wallText = '', ratioText = '', digest = ''] = run.stdout.trim().split(/\s+/)
  const [cpu, wall, ratio] = [Number(cpuText), Number(wallText), Number(ratioText)]
  if (![cpu, wall, ratio].every(Number.isFinite)) throw failure('infra', `control.sh printed ${run.stdout.trim()}`)
  if (digest !== DIGEST) throw failure('control-bin-digest', `a control digested to ${digest}, want ${DIGEST}`)
  return {cpu, wall, ratio, cpuText, wallText, ratioText, digest, ok: ratio >= Q3 && cpu >= CPU_FLOOR}
}

export function controlReason(control: ControlRead): string {
  if (control.ok) return '-'
  return control.ratio < Q3 ? 'ratio' : 'cpu-floor'
}

export function controlRow(seq: number, index: number, control: ControlRead): string {
  const fields = [seq, 'C', 'ctl', index, control.cpuText, control.wallText, control.ratioText, control.ok ? 1 : 0]
  return [...fields, '-', '-', '-', 0, control.digest, controlReason(control)].join(' ')
}

function sampleReason(code: number, prev: ControlRead, next: ControlRead): string {
  if (code !== 0) return 'exit-nonzero'
  if (!prev.ok) return 'ctl-prev-failed'
  return next.ok ? '-' : 'ctl-next-failed'
}

function sampleRow(
  seq: number,
  index: number,
  plan: PairedPlan,
  sample: Sample,
  links: [number, number],
  kept: boolean,
): string {
  const ratio = sample.wall > 0 ? sample.cpu / sample.wall : 0
  const timing = [sample.cpu.toFixed(3), sample.wall.toFixed(3), ratio.toFixed(6)]
  return [seq, 'S', plan.unit, index, ...timing, kept ? 1 : 0, ...links, sample.value.toFixed(3), sample.exit].join(' ')
}

export async function runPaired(plan: PairedPlan): Promise<PairedResult> {
  const cap = CAP_FACTOR * plan.n
  const values: number[] = []
  const stats: RunStats = {attempts: 0, kept: 0, controlsPassed: 0, controlsTotal: 0}
  let seq = 0
  let controlIndex = 0
  const control = (): {seq: number; read: ControlRead} => {
    const read = readControl(plan.bin)
    seq += 1
    stats.controlsTotal += 1
    stats.controlsPassed += read.ok ? 1 : 0
    return {seq, read}
  }
  const emitControl = (taken: {seq: number; read: ControlRead}): void => {
    plan.emit(controlRow(taken.seq, controlIndex, taken.read))
    controlIndex += 1
  }
  if (plan.scope === 'run') plan.emit(plan.q1(0))
  let prev = control()
  emitControl(prev)
  while (stats.kept < plan.n && stats.attempts < cap) {
    stats.attempts += 1
    const index = stats.attempts
    if (plan.scope === 'sample') plan.emit(plan.q1(index))
    const sample = await plan.take(index)
    if (plan.scope === 'sample') plan.emit(plan.q2(index, stats))
    const sampleSeq = prev.seq + 1
    seq = sampleSeq
    const next = control()
    const keep = sample.exit === 0 && prev.read.ok && next.read.ok
    const reason = sampleReason(sample.exit, prev.read, next.read)
    plan.emit(`${sampleRow(sampleSeq, index, plan, sample, [prev.seq, next.seq], keep)} - ${reason}`)
    emitControl(next)
    if (keep) {
      stats.kept += 1
      values.push(sample.value)
    }
    prev = next
  }
  if (plan.scope === 'run') plan.emit(plan.q2(0, stats))
  return {...stats, values}
}

function busyJiffies(): number {
  const fields = readFileSync('/proc/stat', 'utf8').split('\n')[0]?.split(/\s+/).slice(1).map(Number) ?? []
  const idle = (fields[3] ?? 0) + (fields[4] ?? 0)
  return fields.slice(0, 8).reduce((sum, value) => sum + value, 0) - idle
}

export function childCpuSeconds(): number {
  const stat = readFileSync('/proc/self/stat', 'utf8')
  const fields = stat.slice(stat.lastIndexOf(')') + 2).split(' ')
  return (Number(fields[13]) + Number(fields[14])) / CLOCK_TICKS
}

function selfCpuSeconds(): number {
  const usage = process.cpuUsage()
  return (usage.user + usage.system) / 1e6
}

export function foreignBuilders(): number {
  let count = 0
  for (const entry of readdirSync('/proc')) {
    if (!/^\d+$/.test(entry) || Number(entry) === process.pid) continue
    try {
      const comm = readFileSync(`/proc/${entry}/comm`, 'utf8').trim()
      if (comm === 'cargo' || comm === 'rustc') count += 1
    } catch {
      continue
    }
  }
  return count
}

export function startProbe(): Probe {
  return {
    load1: readFileSync('/proc/loadavg', 'utf8').split(' ')[0] ?? '0',
    foreign: foreignBuilders(),
    busy0: busyJiffies(),
    self0: selfCpuSeconds(),
    child0: childCpuSeconds(),
    started: performance.now(),
  }
}

export function finishProbe(probe: Probe): {foreignCores: number; wallSeconds: number} {
  const wallSeconds = (performance.now() - probe.started) / 1000
  const busy = (busyJiffies() - probe.busy0) / CLOCK_TICKS
  const own = selfCpuSeconds() - probe.self0 + (childCpuSeconds() - probe.child0)
  return {foreignCores: wallSeconds > 0 ? Math.max(0, (busy - own) / wallSeconds) : 0, wallSeconds}
}

export function q1Line(label: string, probe: Probe): string {
  return `Q1 ${label} foreign_cargo_rustc=${probe.foreign} loadavg1=${probe.load1}`
}

export function q2Line(label: string, probe: Probe, stats: RunStats, keptKey = 'kept'): string {
  const done = finishProbe(probe)
  const figures = `foreign_cores=${done.foreignCores.toFixed(3)} wall_s=${done.wallSeconds.toFixed(2)}`
  return `Q2 ${label} ${figures} attempts=${stats.attempts} ${keptKey}=${stats.kept}`
}

export function nearestRank(values: number[], percent: number): number | null {
  if (values.length === 0) return null
  const sorted = values.toSorted((a, b) => a - b)
  const rank = Math.min(sorted.length, Math.max(1, Math.ceil((percent * sorted.length) / 100)))
  return sorted[rank - 1] ?? null
}

export function hostNotQuiet(id: string, stats: RunStats, n: number): string {
  const counts = `kept ${stats.kept} of ${n} after ${stats.attempts} attempts; controls passed ${stats.controlsPassed} of ${stats.controlsTotal}`
  return `CANNOT-DECIDE: ${id}.C12a: host-not-quiet (paired control: ${counts})`
}

export function controlUncalibrated(id: string, quiet: number, contended: number): string {
  return `CANNOT-DECIDE: ${id}.C12a: control-uncalibrated (quiet ${quiet} of 20 passed; contended ${contended} of 20 failed)`
}
