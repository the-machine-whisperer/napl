import {createServer} from 'node:net'
import {join} from 'node:path'
import process from 'node:process'
import {runCampaign, type CampaignResult} from './campaign.ts'
import {
  checkAfterConvergence,
  checkBeforeConvergence,
  type ClientReport,
  type Observation,
  type Probe,
  type Snapshot,
  type Violation,
} from './checker.ts'
import {auditRows} from './compose.ts'
import {makeApiControl, waitForHttp, type ApiControl} from './faults.ts'
import {CRASH_KINDS, type CrashKind, type Invariant, type LossyKind} from './kinds.ts'
import {ensureDir, errorText, isRecord, parseJson, sleep} from './util.ts'
import type {AuditRow} from './wire.ts'

const FAKE_FILE = new URL('./fake-server.ts', import.meta.url).pathname

export type SelfTestOptions = {workDir: string; seed: number; log: (message: string) => void}

export type SelfTestReport = {
  passed: boolean
  reason: string | null
  metrics: Record<string, unknown>
}

const A = 'a'.repeat(64)
const B = 'b'.repeat(64)
const C = 'c'.repeat(64)
const PROJECT = 'rig-p1'
const MAIN = 'branches/main'

function snapshot(head: string): Snapshot {
  return {refs: {[MAIN]: head}, moves: 2, audit: 2}
}

function baseObservation(): Observation {
  return {
    projects: {
      [PROJECT]: {
        refs: {[MAIN]: B},
        moves: [
          {version: 1, ref: MAIN, before: null, after: A},
          {version: 2, ref: MAIN, before: A, after: B},
        ],
        audit: [
          {action: 'ref.cas', target: MAIN, before: null, after: A, requestId: 'rig-1'},
          {action: 'ref.cas', target: MAIN, before: A, after: B, requestId: 'rig-2'},
        ],
      },
    },
    graph: new Map([
      [A, {parents: [], tx: 't1'}],
      [B, {parents: [A], tx: 't2'}],
    ]),
    unreadable: [],
    acks: [
      {project: PROJECT, ref: MAIN, requestId: 'rig-1', expected: null, next: A, tx: 't1', via: 'status'},
      {project: PROJECT, ref: MAIN, requestId: 'rig-2', expected: A, next: B, tx: 't2', via: 'status'},
    ],
    losers: new Set(['rig-9']),
    gitValues: {[PROJECT]: {[MAIN]: new Set([A, B])}},
  }
}

function baseReports(): ClientReport[] {
  return [{id: 'c0', project: PROJECT, refs: {[MAIN]: {head: B, tids: ['t1', 't2']}}, fsck: []}]
}

function baseProbes(): Probe[] {
  return [
    {
      project: PROJECT,
      ref: MAIN,
      kind: 'stale',
      status: 409,
      current: B,
      hosted: B,
      before: snapshot(B),
      after: snapshot(B),
    },
    {
      project: PROJECT,
      ref: MAIN,
      kind: 'non-fast-forward',
      status: 409,
      current: B,
      hosted: B,
      before: snapshot(B),
      after: snapshot(B),
    },
  ]
}

type Case = {name: string; expect: Invariant | null; run: () => Violation | null}

function after(mutate: (obs: Observation, reports: ClientReport[], probes: Probe[]) => void): () => Violation | null {
  return () => {
    const obs = baseObservation()
    const reports = baseReports()
    const probes = baseProbes()
    mutate(obs, reports, probes)
    return checkAfterConvergence(obs, reports, probes)
  }
}

function before(mutate: (obs: Observation) => void): () => Violation | null {
  return () => {
    const obs = baseObservation()
    mutate(obs)
    return checkBeforeConvergence(obs)
  }
}

function view(obs: Observation) {
  const found = obs.projects[PROJECT]
  if (found === undefined) throw new Error('the base observation has no project')
  return found
}

export function checkerCases(): Case[] {
  return [
    {name: 'a consistent observation passes before convergence', expect: null, run: before(() => undefined)},
    {name: 'a consistent observation passes after convergence', expect: null, run: after(() => undefined)},
    {
      name: 'an acknowledged transition missing from the hosted ancestry is a lost transition',
      expect: 'lost-transition',
      run: before((obs) => {
        obs.acks.push({project: PROJECT, ref: MAIN, requestId: 'rig-3', expected: B, next: C, tx: 't3', via: 'status'})
      }),
    },
    {
      name: 'a hosted head in no git history is reported',
      expect: 'head-not-in-git',
      run: before((obs) => {
        obs.gitValues[PROJECT] = {[MAIN]: new Set([A])}
      }),
    },
    {
      name: 'an unreadable hosted object is a store integrity failure',
      expect: 'store-integrity',
      run: before((obs) => {
        obs.unreadable.push(C)
      }),
    },
    {
      name: 'a client holding a transition that hosted lacks is a lost transition',
      expect: 'lost-transition',
      run: after((_obs, reports) => {
        reports[0]?.refs[MAIN]?.tids.push('t7')
      }),
    },
    {
      name: 'a client head that differs from hosted is a q mismatch',
      expect: 'q-mismatch',
      run: after((_obs, reports) => {
        const entry = reports[0]?.refs[MAIN]
        if (entry !== undefined) entry.head = A
      }),
    },
    {
      name: 'a client fsck error is a store integrity failure',
      expect: 'store-integrity',
      run: after((_obs, reports) => {
        reports[0]?.fsck.push('object missing')
      }),
    },
    {
      name: 'a stale CAS answered 200 is not a 409',
      expect: 'losing-cas-not-409',
      run: after((_obs, _reports, probes) => {
        const probe = probes[0]
        if (probe !== undefined) probe.status = 200
      }),
    },
    {
      name: 'a 409 whose current is not the hosted head is reported',
      expect: 'losing-cas-not-409',
      run: after((_obs, _reports, probes) => {
        const probe = probes[0]
        if (probe !== undefined) probe.current = A
      }),
    },
    {
      name: 'a 409 that moved the audit count changed state',
      expect: '409-changed-state',
      run: after((_obs, _reports, probes) => {
        const probe = probes[0]
        if (probe !== undefined) probe.after = {...probe.after, audit: 3}
      }),
    },
    {
      name: 'a 409 that moved the ref changed state',
      expect: '409-changed-state',
      run: after((_obs, _reports, probes) => {
        const probe = probes[0]
        if (probe !== undefined) probe.after = snapshot(A)
      }),
    },
    {
      name: 'an audit row carrying the id of a 409 request changed state',
      expect: '409-changed-state',
      run: after((obs) => {
        view(obs).audit.push({action: 'ref.cas', target: MAIN, before: B, after: C, requestId: 'rig-9'})
      }),
    },
    {
      name: 'a ref move without an audit row is a mismatch',
      expect: 'audit-ref-move-mismatch',
      run: after((obs) => {
        view(obs).audit.pop()
      }),
    },
    {
      name: 'an audit row without a ref move is a mismatch',
      expect: 'audit-ref-move-mismatch',
      run: after((obs) => {
        view(obs).audit.push({action: 'ref.cas', target: MAIN, before: B, after: A, requestId: 'rig-8'})
      }),
    },
    {
      name: 'a hosted value that is not the last move is a mismatch',
      expect: 'audit-ref-move-mismatch',
      run: after((obs, reports) => {
        obs.graph.set(C, {parents: [B], tx: 't3'})
        view(obs).refs[MAIN] = C
        reports[0]?.refs[MAIN]?.tids.push('t3')
        const entry = reports[0]?.refs[MAIN]
        if (entry !== undefined) entry.head = C
      }),
    },
    {
      name: 'a move chain that skips a value is a mismatch',
      expect: 'audit-ref-move-mismatch',
      run: after((obs) => {
        const moves = view(obs).moves
        const second = moves[1]
        if (second !== undefined) second.before = C
      }),
    },
    {
      name: 'a branch move that is not a fast-forward is reported',
      expect: 'non-fast-forward-move',
      run: after((obs, reports) => {
        const forked = 'd'.repeat(64)
        obs.graph.set(forked, {parents: [A], tx: 't3'})
        obs.acks.pop()
        const current = view(obs)
        current.refs[MAIN] = forked
        current.moves.push({version: 3, ref: MAIN, before: B, after: forked})
        current.audit.push({action: 'ref.cas', target: MAIN, before: B, after: forked, requestId: 'rig-3'})
        reports[0] = {id: 'c0', project: PROJECT, refs: {[MAIN]: {head: forked, tids: ['t1', 't3']}}, fsck: []}
      }),
    },
    {
      name: 'a non-fast-forward CAS answered 200 moved a branch backwards',
      expect: 'non-fast-forward-move',
      run: after((_obs, _reports, probes) => {
        const probe = probes[1]
        if (probe !== undefined) probe.status = 200
      }),
    },
  ]
}

function runCheckerCases(): {run: number; failed: string[]} {
  const failed: string[] = []
  const cases = checkerCases()
  for (const item of cases) {
    const found = item.run()
    const got = found === null ? null : found.invariant
    if (got !== item.expect) failed.push(`${item.name}: expected ${item.expect}, got ${got}`)
  }
  return {run: cases.length, failed}
}

function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const probe = createServer()
    probe.on('error', reject)
    probe.listen(0, '127.0.0.1', () => {
      const address = probe.address()
      const port = typeof address === 'object' && address !== null ? address.port : 0
      probe.close(() => resolve(port))
    })
  })
}

type Fake = {
  api: string
  control: ApiControl
  readAudit: (project: string) => Promise<AuditRow[]>
  restartDb: () => Promise<void>
}

export async function startFake(dir: string, kind: LossyKind | null): Promise<Fake> {
  ensureDir(dir)
  const port = await freePort()
  const api = `http://127.0.0.1:${port}`
  const args = [
    '--experimental-strip-types',
    '--no-warnings',
    FAKE_FILE,
    '--mode',
    kind === null ? 'correct' : 'lossy',
    '--port',
    String(port),
    '--state',
    join(dir, 'state'),
  ]
  if (kind !== null) args.push('--kind', kind)
  const control = makeApiControl({
    command: process.execPath,
    args,
    shell: false,
    env: process.env,
    logFile: join(dir, 'fake.log'),
    readyUrl: `${api}/_rig/health`,
    readyTimeoutMs: 20000,
  })
  await control.start()
  const readAudit = async (project: string): Promise<AuditRow[]> => {
    const response = await fetch(`${api}/_rig/audit?project=${project}`, {signal: AbortSignal.timeout(5000)})
    const raw = parseJson(await response.text())
    const rows = isRecord(raw) ? auditRows(JSON.stringify(raw['audit'])) : null
    if (rows === null) throw new Error('the fake returned a malformed audit view')
    return rows
  }
  const restartDb = async (): Promise<void> => {
    await fetch(`${api}/_rig/db-restart?ms=700`, {method: 'POST', signal: AbortSignal.timeout(5000)})
    await sleep(900)
    await waitForHttp(`${api}/v1/p/rig-p1/refs`, 15000)
  }
  return {api, control, readAudit, restartDb}
}

type LossyRun = {
  name: string
  kind: LossyKind
  probes: boolean
  cycles: number
  crashKinds: CrashKind[]
  expected: Invariant[]
}

const LOSSY_RUNS: LossyRun[] = [
  {
    name: 'lww',
    kind: 'lww',
    probes: true,
    cycles: 6,
    crashKinds: [],
    expected: ['lost-transition', 'losing-cas-not-409'],
  },
  {name: 'phantom-409', kind: 'phantom-409', probes: true, cycles: 6, crashKinds: [], expected: ['409-changed-state']},
  {
    name: 'server-merge',
    kind: 'server-merge',
    probes: true,
    cycles: 6,
    crashKinds: [],
    expected: ['head-not-in-git', 'losing-cas-not-409'],
  },
  {
    name: 'audit-skip',
    kind: 'audit-skip',
    probes: true,
    cycles: 6,
    crashKinds: [],
    expected: ['audit-ref-move-mismatch'],
  },
  {
    name: 'ack-early',
    kind: 'ack-early',
    probes: true,
    cycles: 14,
    crashKinds: ['api'],
    expected: ['lost-transition', 'audit-ref-move-mismatch'],
  },
  {
    name: 'lww-contention-only',
    kind: 'lww',
    probes: false,
    cycles: 14,
    crashKinds: [],
    expected: ['lost-transition', 'non-fast-forward-move'],
  },
  {
    name: 'server-merge-contention-only',
    kind: 'server-merge',
    probes: false,
    cycles: 14,
    crashKinds: [],
    expected: ['head-not-in-git'],
  },
]

export const SELF_TEST_CORRECT_CYCLES = 20

async function runOne(
  options: SelfTestOptions,
  name: string,
  kind: LossyKind | null,
  cycles: number,
  crashKinds: CrashKind[],
  probes: boolean,
): Promise<CampaignResult> {
  const dir = join(options.workDir, 'self-test', name)
  const fake = await startFake(dir, kind)
  try {
    return await runCampaign({
      label: name,
      api: fake.api,
      projects: ['rig-p1', 'rig-p2'],
      clientsPerProject: 2,
      cycles,
      seed: options.seed,
      probes,
      crashKinds,
      blackholeMs: 1500,
      timeoutMs: 700,
      deadlineMs: 45000,
      workDir: join(dir, 'work'),
      apiControl: fake.control,
      restartDb: fake.restartDb,
      readAudit: fake.readAudit,
      log: options.log,
    })
  } finally {
    await fake.control.stop()
  }
}

type LossyEntry = {name: string; entry: Record<string, unknown> | null; problems: string[]}

async function runLossy(options: SelfTestOptions, run: LossyRun): Promise<LossyEntry> {
  try {
    const outcome = await runOne(options, `lossy-${run.name}`, run.kind, run.cycles, run.crashKinds, run.probes)
    return judgeLossy(options, run, outcome)
  } catch (error) {
    return {name: run.name, entry: null, problems: [`lossy ${run.name}: could not run: ${errorText(error)}`]}
  }
}

function invariantOf(outcome: CampaignResult): Invariant | null {
  return outcome.violation === null ? null : outcome.violation.invariant
}

function isCaught(run: LossyRun, outcome: CampaignResult): boolean {
  const invariant = invariantOf(outcome)
  return outcome.status === 'fail' && invariant !== null && run.expected.includes(invariant)
}

function describeOutcome(outcome: CampaignResult): string {
  return `${outcome.status} ${invariantOf(outcome) ?? ''} ${outcome.reason ?? ''}`.trim()
}

function judgeLossy(options: SelfTestOptions, run: LossyRun, outcome: CampaignResult): LossyEntry {
  const entry = {
    status: outcome.status,
    invariant: invariantOf(outcome),
    cycles: outcome.cyclesRun,
    reason: outcome.reason,
  }
  options.log(`self-test: lossy ${run.name} -> ${describeOutcome(outcome)} after ${outcome.cyclesRun} cycle(s)`)
  const miss = `lossy ${run.name}: expected a fail on ${run.expected.join(' or ')}, got ${describeOutcome(outcome)}`
  return {name: run.name, entry, problems: isCaught(run, outcome) ? [] : [miss]}
}

function injectedAtLeastOnce(injected: unknown, kind: CrashKind): boolean {
  const count = isRecord(injected) ? injected[kind] : undefined
  return typeof count === 'number' && count >= 1
}

function judgeCorrect(correct: CampaignResult): string[] {
  const failed = correct.status === 'pass' ? [] : [`correct fake: ${correct.status}: ${correct.reason ?? ''}`]
  const injected = correct.metrics['crash_injected']
  const missing = CRASH_KINDS.filter((kind) => !injectedAtLeastOnce(injected, kind))
  return [...failed, ...missing.map((kind) => `correct fake: crash kind ${kind} was never injected`)]
}

async function runCorrect(options: SelfTestOptions): Promise<{metrics: unknown; problems: string[]}> {
  try {
    const correct = await runOne(options, 'correct', null, SELF_TEST_CORRECT_CYCLES, [...CRASH_KINDS], true)
    options.log(`self-test: correct fake -> ${correct.status} after ${correct.cyclesRun} cycle(s)`)
    const metrics = {status: correct.status, cycles: correct.cyclesRun, reason: correct.reason, run: correct.metrics}
    return {metrics, problems: judgeCorrect(correct)}
  } catch (error) {
    return {metrics: null, problems: [`correct fake: could not run: ${errorText(error)}`]}
  }
}

export async function runSelfTest(options: SelfTestOptions): Promise<SelfTestReport> {
  const cases = runCheckerCases()
  options.log(`self-test: ${cases.run - cases.failed.length}/${cases.run} checker cases behave`)
  const lossy: LossyEntry[] = []
  for (const run of LOSSY_RUNS) lossy.push(await runLossy(options, run))
  const correct = await runCorrect(options)
  const problems = [
    ...cases.failed.map((line) => `checker case: ${line}`),
    ...lossy.flatMap((item) => item.problems),
    ...correct.problems,
  ]
  const metrics = {
    checker_cases: {run: cases.run, failed: cases.failed.length},
    lossy: Object.fromEntries(lossy.map((item) => [item.name, item.entry])),
    correct: correct.metrics,
  }
  return {passed: problems.length === 0, reason: problems.length === 0 ? null : problems.join('; '), metrics}
}
