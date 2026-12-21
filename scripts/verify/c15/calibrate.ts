import {spawn, type ChildProcess} from 'node:child_process'
import {copyFileSync, mkdirSync, readFileSync, rmSync} from 'node:fs'
import {availableParallelism} from 'node:os'
import {dirname, join} from 'node:path'
import process from 'node:process'
import {parseArgs} from 'node:util'
import {
  CPU_FLOOR,
  Q3,
  controlRow,
  controlUncalibrated,
  emitSummary,
  failure,
  failureOf,
  openLog,
  prepareControlBin,
  readControl,
  sha256File,
  type ControlBin,
} from './paired.ts'

type Args = {work: string; log: string}

type Loop = {child: ChildProcess; pid: number; exited: Promise<void>}

const USAGE = 'usage: calibrate.ts --work <dir> --log <file>'
const CONTROLS_PER_BLOCK = 20
const BAR = 18
const QUIET_FIRST_SEQ = 1
const CONTENDED_FIRST_SEQ = 101
const SETTLE_MS = 1000
const REAP_GRACE_MS = 5000
const MAX_ATTEMPTS = 2
const RETRY_DELAY_MS = 20000
const ID = 'C15'

function loadavg(): string {
  return readFileSync('/proc/loadavg', 'utf8').trim()
}

function readArgs(): Args | string {
  try {
    const parsed = parseArgs({
      args: process.argv.slice(2),
      options: {work: {type: 'string'}, log: {type: 'string'}},
      allowPositionals: false,
    })
    const {work, log} = parsed.values
    if (work === undefined || log === undefined) return '--work and --log are required'
    return {work, log}
  } catch (error) {
    return error instanceof Error ? error.message : String(error)
  }
}

function runBlock(emit: (line: string) => void, bin: ControlBin, firstSeq: number): number[] {
  const rows: number[] = []
  for (let index = 0; index < CONTROLS_PER_BLOCK; index += 1) {
    const read = readControl(bin)
    emit(controlRow(firstSeq + index, index, read))
    rows.push(read.ok ? 1 : 0)
  }
  return rows
}

function startLoop(): Loop {
  const child = spawn('timeout', ['30', 'sh', '-c', 'while :; do :; done'], {stdio: 'ignore', detached: true})
  const pid = child.pid
  if (pid === undefined) throw failure('tool-absent:timeout', 'timeout could not be started')
  const exited = new Promise<void>((done) => {
    child.once('exit', () => done())
    child.once('error', () => done())
  })
  return {child, pid, exited}
}

function signalGroup(loop: Loop, signal: NodeJS.Signals): void {
  try {
    process.kill(-loop.pid, signal)
  } catch {
    return
  }
}

async function reap(loops: Loop[]): Promise<void> {
  for (const loop of loops) signalGroup(loop, 'SIGTERM')
  const grace = new Promise<void>((done) => setTimeout(done, REAP_GRACE_MS))
  await Promise.race([Promise.all(loops.map((loop) => loop.exited)), grace])
  for (const loop of loops) signalGroup(loop, 'SIGKILL')
  await Promise.all(loops.map((loop) => loop.exited))
}

function alive(pid: number): boolean {
  try {
    process.kill(pid, 0)
    return true
  } catch (error) {
    return !(error instanceof Error && 'code' in error && error.code === 'ESRCH')
  }
}

function sum(values: number[]): number {
  return values.reduce((total, value) => total + value, 0)
}

type Attempt = {number: number; path: string; quiet: number; contended: number; survivors: number[]; loops: number}

async function runAttempt(number: number, args: Args, bin: ControlBin, scriptSha: string): Promise<Attempt> {
  const path = join(dirname(args.log), `calibration.attempt${number}.log`)
  const emit = openLog(path, bin, [`calibrate.ts sha256=${scriptSha} attempt=${number}`])
  emit(`loadavg_before: ${loadavg()}`)
  emit('block quiet')
  const quiet = sum(runBlock(emit, bin, QUIET_FIRST_SEQ))
  const loops = Array.from({length: 2 * availableParallelism()}, startLoop)
  const pids = loops.map((loop) => loop.pid)
  emit('block contended')
  emit(`busy_pids: ${pids.join(' ')}`)
  await new Promise<void>((done) => setTimeout(done, SETTLE_MS))
  emit(`loadavg_during: ${loadavg()}`)
  const contendedRows = runBlock(emit, bin, CONTENDED_FIRST_SEQ)
  await reap(loops)
  const contended = CONTROLS_PER_BLOCK - sum(contendedRows)
  const survivors = pids.filter(alive)
  emit(`busy_reaped: ${loops.length} at ${new Date().toISOString()} alive_after_kill0=${survivors.join(',') || 'none'}`)
  emit(`summary: quiet_passed=${quiet} of ${CONTROLS_PER_BLOCK} contended_failed=${contended} of ${CONTROLS_PER_BLOCK}`)
  return {number, path, quiet, contended, survivors, loops: loops.length}
}

function meetsBars(attempt: Attempt): boolean {
  return attempt.quiet >= BAR && attempt.contended >= BAR
}

async function calibrate(args: Args): Promise<number> {
  const bin = prepareControlBin(args.work)
  mkdirSync(dirname(args.log), {recursive: true})
  rmSync(args.log, {force: true})
  const scriptSha = sha256File(import.meta.filename)
  const attempts: Attempt[] = []
  for (let number = 1; number <= MAX_ATTEMPTS; number += 1) {
    if (number > 1) await new Promise<void>((done) => setTimeout(done, RETRY_DELAY_MS))
    const attempt = await runAttempt(number, args, bin, scriptSha)
    attempts.push(attempt)
    if (attempt.survivors.length > 0 || meetsBars(attempt)) break
  }
  const last = attempts[attempts.length - 1] ?? failureAttempt()
  const passing = attempts.find(meetsBars)
  if (passing !== undefined && last.survivors.length === 0) copyFileSync(passing.path, args.log)
  const metrics = {
    quiet_passed: last.quiet,
    contended_failed: last.contended,
    busy_loops: last.loops,
    alive_after_reap: last.survivors.length,
    attempts: attempts.map(({number, path, quiet, contended}) => ({
      number,
      path,
      quiet_passed: quiet,
      contended_failed: contended,
    })),
    calibration_log: passing === undefined ? null : args.log,
    calibrate_sha256: scriptSha,
  }
  const thresholds = {
    quiet_passed_min: BAR,
    contended_failed_min: BAR,
    max_attempts: MAX_ATTEMPTS,
    q3: Q3,
    cpu_floor: CPU_FLOOR,
  }
  const sut = {bin: null, rev: null}
  const rig = 'C15.calibrate'
  if (last.survivors.length > 0)
    return emitSummary({rig, status: 'fail', reason: 'busy-loop-alive', metrics, thresholds, sut})
  if (passing === undefined) {
    process.stderr.write(`${controlUncalibrated(ID, last.quiet, last.contended)}\n`)
    return emitSummary({rig, status: 'cannot-decide', reason: 'control-uncalibrated', metrics, thresholds, sut})
  }
  return emitSummary({rig, status: 'pass', reason: null, metrics, thresholds, sut})
}

function failureAttempt(): Attempt {
  throw failure('infra', 'no calibration attempt ran')
}

async function main(): Promise<number> {
  const args = readArgs()
  if (typeof args === 'string') {
    process.stderr.write(`calibrate.ts: ${args}\n${USAGE}\n`)
    return 2
  }
  try {
    return await calibrate(args)
  } catch (error) {
    const cause = failureOf(error)
    if (cause === null) throw error
    process.stderr.write(`calibrate.ts: ${cause.reason}: ${cause.detail}\n`)
    const metrics = {detail: cause.detail}
    return emitSummary({
      rig: 'C15.calibrate',
      status: 'cannot-decide',
      reason: cause.reason,
      metrics,
      thresholds: {},
      sut: {bin: null, rev: null},
    })
  }
}

process.exitCode = await main()
