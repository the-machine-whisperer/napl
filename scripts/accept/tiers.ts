import {appendFileSync, existsSync, mkdirSync, readFileSync, rmSync} from 'node:fs'
import {dirname, join, resolve} from 'node:path'
import {parseArgs} from 'node:util'
import {HARNESSES, type Harness} from './harness.ts'
import {BARS, emit, floor, judge, type Bar, type Floor, type Status} from './judge.ts'
import {cellName, drivers, FLOWS, taskRun, tasks, type Bench, type Cell, type Task} from './live-run.ts'
import {list, parse, record, ROOT, text, Undecided, type Json} from './rig.ts'
import {startTeam} from './team.ts'

type Tier = 'nightly' | 'weekly' | 'gate'
type Job = {cell: Cell; task: Task; quarantined: boolean}
type Result = {
  cell: string
  task: string
  status: 'pass' | 'fail' | 'excluded'
  retried: boolean
  muted: boolean
  detail: string
}
type Night = {tier: string; date: string; cells: Result[]}
type Quarantine = {task: string; ticket: string; since: string; fixed: string | null}
type Pool = {name: string; tier: Tier; runs: number; bar: Bar; floor: Floor; cells: string[]}

const TIERS: Record<Tier, {tasks: number; floor: Floor}> = {
  nightly: {tasks: 2, floor: {least: 1, of: 2}},
  weekly: {tasks: 4, floor: {least: 2, of: 4}},
  gate: {tasks: 4, floor: {least: 2, of: 4}},
}

const NAMES: Tier[] = ['nightly', 'weekly', 'gate']
const STATUSES: Result['status'][] = ['pass', 'fail', 'excluded']
const MODES = ['solo', 'team'] as const
const POLICIES = ['review', 'auto'] as const

function fullCells(modes: readonly Cell['mode'][], policies: readonly Cell['policy'][]): Cell[] {
  return FLOWS.flatMap((flow) =>
    HARNESSES.flatMap((harness) =>
      modes.flatMap((mode) => policies.map((policy) => ({flow, harness, hooks: true, mode, policy}))),
    ),
  )
}

function liveCells(tier: Tier): Cell[] {
  if (tier === 'nightly') return fullCells(MODES, ['review'])
  if (tier === 'gate') return fullCells(MODES, POLICIES)
  const off = fullCells(['solo'], ['review']).map((cell) => ({...cell, hooks: false}))
  return [...fullCells(MODES, ['auto']), ...off]
}

function pool(name: string, tier: Tier, runs: number, bar: Bar, least: number, of: number, cells: Cell[]): Pool {
  return {name, tier, runs, bar, floor: {least, of}, cells: cells.map(cellName)}
}

function pools(): Pool[] {
  const review = fullCells(['solo'], ['review'])
  const first = review.filter((cell) => cell.flow === 'code-first' && cell.harness === 'claude-code')
  return [
    pool('G-04.2', 'nightly', 14, BARS.oneCell, 20, 28, first),
    pool('G-05.1-review', 'nightly', 14, BARS.soloReview, 20, 28, review),
    pool('G-05.1-auto', 'weekly', 2, BARS.soloAuto, 5, 8, fullCells(['solo'], ['auto'])),
    pool('G-06.5', 'nightly', 14, BARS.teamReview, 20, 28, fullCells(['team'], ['review'])),
  ]
}

function day(value: unknown): string | null {
  return /^\d{4}-\d{2}-\d{2}$/.test(text(value)) ? text(value) : null
}

function history(path: string): Night[] {
  if (!existsSync(path)) return []
  return readFileSync(path, 'utf8')
    .split('\n')
    .filter(Boolean)
    .map((line) => {
      const body = parse(line)
      const date = day(body['date'])
      if (!date || !Array.isArray(body['cells'])) throw new Undecided('history-unreadable', `${path}: ${line}`)
      const cells = list(body['cells']).map((one) => {
        const held = record(one)
        const status = STATUSES.find((name) => name === held['status'])
        if (!status) {
          throw new Undecided('history-unreadable', `${path}: ${line}`)
        }
        const flags = {retried: held['retried'] === true, muted: held['muted'] === true}
        return {cell: text(held['cell']), task: text(held['task']), status, ...flags, detail: ''}
      })
      return {tier: text(body['tier']), date, cells}
    })
}

function nights(all: Night[], tier: string): Night[] {
  const kept = new Map(all.filter((night) => night.tier === tier).map((night) => [night.date, night]))
  return [...kept.values()].toSorted((a, b) => a.date.localeCompare(b.date))
}

function quarantine(path: string, past: Night[]): Quarantine[] {
  if (!existsSync(path)) throw new Undecided('reference-absent', `no quarantine file ${path}`)
  const entries = list(record(parse(readFileSync(path, 'utf8')))['entries'])
  return entries.map(record).flatMap((entry) => {
    const task = text(entry['task'])
    const since = day(entry['since'])
    const ticket = text(entry['ticket'])
    if (!task || !since || !ticket) {
      throw new Undecided('quarantine-invalid', `a quarantine needs task, ticket and since: ${JSON.stringify(entry)}`)
    }
    const fixed = day(entry['fixed'])
    const after = nights(past, 'nightly').filter((night) => fixed !== null && night.date > fixed)
    let clean = 0
    for (const night of after) {
      const runs = night.cells.filter((run) => run.task === task)
      clean = runs.length > 0 && runs.every((run) => run.status === 'pass') ? clean + 1 : 0
    }
    return clean >= 7 ? [] : [{task, ticket, since, fixed}]
  })
}

function muted(entry: Quarantine | undefined, date: string): boolean {
  return entry !== undefined && (Date.parse(date) - Date.parse(entry.since)) / 86_400_000 < 10
}

async function attempt(bench: Bench, job: Job, label: string): Promise<Awaited<ReturnType<typeof taskRun>>> {
  const dir = join(bench.work, cellName(job.cell).replaceAll('/', '_'), job.task.id, label)
  try {
    const outcome = await taskRun(bench, job.cell, job.task, dir)
    if (outcome.status === 'pass') rmSync(dir, {recursive: true, force: true})
    return outcome
  } catch (error) {
    if (error instanceof Undecided) throw error
    return {status: 'fail', detail: error instanceof Error ? error.message : String(error)}
  }
}

async function runJobs(bench: Bench, jobs: Job[], sample: string, atGate: boolean): Promise<Result[]> {
  const results: Result[] = []
  const queue = jobs.map((job) => ({job, failed: false, requeued: false}))
  const worker = async () => {
    for (let next = queue.shift(); next; next = queue.shift()) {
      const {job, requeued} = next
      const name = {cell: cellName(job.cell), task: job.task.id, muted: false}
      if (job.quarantined && atGate) {
        results.push({...name, status: 'fail', retried: false, detail: 'quarantined: counts as a fail at gate tier'})
        continue
      }
      const label = `${sample}-${requeued ? 'again' : 'first'}`
      let failed = next.failed
      let outcome = await attempt(bench, job, label)
      if (outcome.status === 'fail' && !failed) {
        failed = true
        outcome = await attempt(bench, job, `${label}-retry`)
      }
      if (outcome.status === 'infra' && !requeued) {
        queue.push({job, failed, requeued: true})
        continue
      }
      const status = outcome.status === 'infra' ? 'excluded' : outcome.status
      results.push({...name, status, retried: failed && status === 'pass', detail: outcome.detail})
      process.stderr.write(`${status}${failed ? ' (retried)' : ''} ${name.cell} ${name.task} ${outcome.detail}\n`)
    }
  }
  const width = Number(process.env['NAPL_LIVE_JOBS']) || 4
  const workers = Array.from({length: width}, () =>
    worker().catch((error: unknown) => {
      queue.length = 0
      throw error
    }),
  )
  const broken = (await Promise.allSettled(workers)).find((one) => one.status === 'rejected')
  if (broken) throw broken.reason
  return results
}

function counted(results: Result[], entries: Quarantine[], date: string, tier: Tier): Result[] {
  return results.map((run) => {
    const quiet =
      tier === 'nightly' &&
      muted(
        entries.find((entry) => entry.task === run.task),
        date,
      )
    return {...run, muted: quiet}
  })
}

function asAtGate(results: Result[], entries: Quarantine[]): Result[] {
  const held = new Set(entries.map((entry) => entry.task))
  return results.map((run) => (run.muted || held.has(run.task) ? {...run, status: 'fail', muted: false} : run))
}

function tally(results: Result[], cell: string): {x: number; n: number} {
  const held = results.filter((run) => run.cell === cell && !run.muted && run.status !== 'excluded')
  return {x: held.filter((run) => run.status === 'pass').length, n: held.length}
}

function verdict(results: Result[], cells: string[], bar: Bar, least: Floor) {
  const perCell = cells.map((cell) => ({cell, ...tally(results, cell)}))
  const x = perCell.reduce((sum, one) => sum + one.x, 0)
  const n = perCell.reduce((sum, one) => sum + one.n, 0)
  const short = perCell.filter((one) => one.n === 0 || one.x < floor(one.n, least)).map((one) => one.cell)
  const excluded = results.filter((run) => cells.includes(run.cell) && run.status === 'excluded').length
  return {pooled: judge(x, n, bar), perCell, short, excluded, excludedShare: excluded / Math.max(1, n + excluded)}
}

function runStatus(found: ReturnType<typeof verdict>): {status: Status; reason: string | null} {
  if (found.excludedShare > 0.2) return {status: 'cannot-decide', reason: 'infra-exclusions'}
  if (found.pooled.n === 0) return {status: 'cannot-decide', reason: 'vacuous-run'}
  const empty = found.perCell.filter((one) => one.n === 0).map((one) => one.cell)
  const missed = found.short.filter((cell) => !empty.includes(cell))
  if (missed.length > 0) return {status: 'fail', reason: `cell-floor: ${missed.join(' ')}`}
  if (found.pooled.x < found.pooled.k) return {status: 'fail', reason: 'pool-short'}
  if (empty.length > 0) return {status: 'cannot-decide', reason: `cell-empty: ${empty.join(' ')}`}
  return {status: 'pass', reason: null}
}

function windowed(all: Night[], one: Pool, date: string, after: string | null, gated: Quarantine[] | null) {
  const held = nights(all, one.tier).filter((night) => night.date <= date && (!after || night.date > after))
  const window = after ? held.slice(0, one.runs) : held.slice(-one.runs)
  const recorded = window.flatMap((night) => night.cells)
  const results = gated ? asAtGate(recorded, gated) : recorded
  const found = verdict(results, one.cells, one.bar, one.floor)
  const unit = one.floor.of
  const lost = found.perCell.filter((cell) => cell.n - cell.x > unit - one.floor.least).map((cell) => cell.cell)
  const answer = (status: Status, reason: string | null) => ({
    name: one.name,
    status,
    reason,
    runs: window.length,
    of: one.runs,
    last: window.at(-1)?.date ?? null,
    ...found,
  })
  if (lost.length > 0) return answer('fail', `cell-floor: ${lost.join(' ')}`)
  if (window.length < one.runs) return answer('cannot-decide', 'window-not-full')
  const run = runStatus(found)
  if (run.reason === 'pool-short' && found.pooled.band === 'fresh-sample' && !after) {
    return answer('cannot-decide', `fresh-window-required: judge again with --after ${window.at(-1)?.date}`)
  }
  return answer(run.status, run.reason)
}

function overall(parts: {status: Status; reason: string | null}[]): {status: Status; reason: string | null} {
  const worst = parts.find((part) => part.status === 'fail') ?? parts.find((part) => part.status === 'cannot-decide')
  return worst ? {status: worst.status, reason: worst.reason} : {status: 'pass', reason: null}
}

function scripted(path: string | null): {cells: Map<string, string>; status: Status; reason: string | null} {
  const cells = new Map<string, string>()
  if (!path || !existsSync(path)) return {cells, status: 'cannot-decide', reason: 'scripted-absent'}
  const lines = readFileSync(path, 'utf8').split('\n').filter(Boolean).map(parse)
  for (const line of lines) if (line['cell']) cells.set(text(line['cell']), text(line['status']))
  const total = lines.at(-1)
  if (total?.['rig'] !== 'V-20') return {cells, status: 'cannot-decide', reason: 'scripted-absent'}
  const status = total['status'] === 'pass' ? 'pass' : total['status'] === 'fail' ? 'fail' : 'cannot-decide'
  return {cells, status, reason: status === 'pass' ? null : 'scripted-tier'}
}

function table(tier: Tier, results: Result[], report: Map<string, string>): string[] {
  const live = liveCells(tier).map(cellName)
  const rows: [string, string, string][] = []
  const decided = (cell: string) => {
    const {x, n} = tally(results, cell)
    return n === 0 ? '-' : `${x}/${n}`
  }
  const source = (flow: string, mode: string, policy: string) =>
    report.get(`${flow}/claude-code/${mode}/${policy}`) ?? '-'
  for (const flow of FLOWS) {
    for (const mode of MODES) {
      for (const policy of POLICIES) {
        for (const harness of HARNESSES) {
          const cell = cellName({flow, harness, hooks: true, mode, policy})
          const how = live.includes(cell) ? 'live' : 'live at another tier'
          rows.push([cell, how, `${decided(cell)} scripted ${report.get(cell) ?? '-'}`])
        }
        for (const gap of ['cursor', 'copilot']) {
          const manual = mode === 'solo' && policy === 'review'
          const how = manual ? 'manual at G-05 and G-09' : 'composition'
          const cell = `${flow}/${gap}/${mode}/${policy}`
          rows.push([cell, how, `scripted ${report.get(cell) ?? source(flow, mode, policy)}`])
        }
      }
    }
    for (const harness of HARNESSES) {
      const cell = cellName({flow, harness, hooks: false, mode: 'solo', policy: 'review'})
      rows.push([cell, live.includes(cell) ? 'live' : 'live at weekly', decided(cell)])
    }
    rows.push([`${flow}/mcp-only/solo/auto`, 'composition', `scripted ${source(flow, 'solo', 'auto')}`])
    rows.push([`${flow}/mcp-only/team/review`, 'composition', `scripted ${source(flow, 'team', 'review')}`])
  }
  return [
    `cell (${rows.length})`.padEnd(52) + 'how'.padEnd(26) + 'result',
    ...rows.map(([a, b, c]) => a.padEnd(52) + b.padEnd(26) + c),
  ]
}

function options() {
  const {values} = parseArgs({
    options: {
      tier: {type: 'string'},
      out: {type: 'string'},
      napl: {type: 'string'},
      cell: {type: 'string'},
      live: {type: 'boolean'},
      claude: {type: 'string'},
      codex: {type: 'string'},
      'claude-model': {type: 'string'},
      'codex-model': {type: 'string'},
      person: {type: 'string'},
      history: {type: 'string'},
      quarantine: {type: 'string'},
      date: {type: 'string'},
      judge: {type: 'boolean'},
      after: {type: 'string'},
      scripted: {type: 'string'},
    },
  })
  const tier = NAMES.find((name) => name === values.tier)
  if (!tier || !values.out || !values.napl) {
    process.stderr.write('usage: tiers.ts --tier nightly|weekly|gate --out <dir> --napl <bin> [--live] ...\n')
    process.exit(2)
  }
  const out = resolve(values.out)
  return {...values, tier, out, napl: resolve(values.napl)}
}

async function main(): Promise<number> {
  const given = options()
  const {tier, out} = given
  mkdirSync(out, {recursive: true})
  const date = day(given.date) ?? new Date().toISOString().slice(0, 10)
  const historyPath = given.history ? resolve(given.history) : join(out, 'history.jsonl')
  const end = (status: Status, reason: string | null, metrics: Json) =>
    emit({
      rig: given.cell ? 'V-20-cell' : 'V-20',
      status,
      reason,
      metrics: {tier, date, cellFilter: given.cell ?? null, ...metrics},
      thresholds: {claim: 0.95, falseFail: 0.1, excludedShare: 0.2, cellFloor: TIERS[tier].floor},
      bin: given.napl,
    })
  try {
    const past = history(historyPath)
    const listed = resolve(given.quarantine ?? join(ROOT, 'scripts/accept/quarantine.json'))
    const judged = (all: Night[], gated: Quarantine[] | null) =>
      pools()
        .filter((one) => one.tier === tier)
        .map((one) => windowed(all, one, date, given.after ?? null, gated))
    if (given.judge) {
      const found = judged(past, quarantine(listed, past))
      if (found.length === 0) return end('cannot-decide', 'vacuous-run', {pools: []})
      const all = overall(found)
      return end(all.status, all.reason, {pools: found})
    }
    if (!existsSync(given.napl)) throw new Undecided('sut-absent', `no napl binary at ${given.napl}`)
    const entries = quarantine(listed, past)
    const cells = liveCells(tier).filter((cell) => !given.cell || cellName(cell).includes(given.cell))
    const jobs = cells.flatMap((cell) =>
      tasks(cell.flow)
        .slice(0, TIERS[tier].tasks)
        .map((task) => ({cell, task, quarantined: entries.some((entry) => entry.task === task.id)})),
    )
    if (jobs.length === 0) throw new Undecided('vacuous-run', `no cell matches ${given.cell}`)
    mkdirSync(dirname(historyPath), {recursive: true})
    const work = join(out, 'work')
    rmSync(work, {recursive: true, force: true})
    const used: Harness[] = HARNESSES.filter((harness) => cells.some((cell) => cell.harness === harness))
    const found = await drivers(
      used,
      {'claude-code': given.claude ?? null, codex: given.codex ?? null},
      {
        live: given.live === true,
        models: {'claude-code': given['claude-model'] ?? null, codex: given['codex-model'] ?? null},
        work,
        napl: given.napl,
      },
    )
    const team = cells.some((cell) => cell.mode === 'team')
      ? await startTeam(work, {PATH: process.env['PATH'] ?? '/usr/bin:/bin', HOME: join(work, 'probe/home')})
      : null
    const running: Bench = {napl: given.napl, person: given.person ?? null, work, drivers: found, team}
    const names = cells.map(cellName)
    const sampled = async (sample: string) => {
      const results = counted(await runJobs(running, jobs, sample, tier === 'gate'), entries, date, tier)
      const line = {v: 1, tier, date, sample, cells: results.map(({detail: _, ...kept}) => kept)}
      if (!given.cell) appendFileSync(historyPath, `${JSON.stringify(line)}\n`)
      return {results, found: verdict(results, names, BARS.gate, TIERS[tier].floor)}
    }
    let first: Awaited<ReturnType<typeof sampled>>
    let last: Awaited<ReturnType<typeof sampled>>
    try {
      first = await sampled('sample-1')
      const again =
        tier === 'gate' && runStatus(first.found).reason === 'pool-short' && first.found.pooled.band === 'fresh-sample'
      last = again ? await sampled('sample-2') : first
    } finally {
      await team?.stop()
    }
    const partial: {status: Status; reason: string} = {status: 'cannot-decide', reason: 'partial-tier'}
    const report = scripted(given.scripted ? resolve(given.scripted) : null)
    const windows = judged(history(historyPath), null)
    const parts = [
      runStatus(last.found),
      ...(tier === 'gate' ? [report] : windows.filter((window) => window.status === 'fail')),
      ...(tier === 'gate' && given.cell ? [partial] : []),
    ]
    const all = overall(parts)
    for (const line of table(tier, last.results, report.cells)) process.stdout.write(`${line}\n`)
    const passes = last.results.filter((run) => run.status === 'pass')
    return end(all.status, all.reason, {
      freshSample: last !== first,
      firstSample: last === first ? null : first.found.pooled,
      taskRuns: last.results.length,
      flakeShare: passes.length ? passes.filter((run) => run.retried).length / passes.length : 0,
      quarantined: entries.map((entry) => `${entry.task} (${entry.ticket})`),
      tokens: [...found.values()].reduce((sum, driver) => sum + driver.session.used, 0),
      ...last.found,
      pools: windows.map(({perCell: _, ...window}) => window),
    })
  } catch (error) {
    if (error instanceof Undecided) {
      process.stderr.write(`${error.reason}: ${error.message}\n`)
      return end('cannot-decide', error.reason, {})
    }
    process.stderr.write(`${error instanceof Error ? error.stack : String(error)}\n`)
    return end('cannot-decide', 'infra', {})
  }
}

process.exit(await main())
