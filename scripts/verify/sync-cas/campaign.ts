import {spawn, type ChildProcess} from 'node:child_process'
import {rmSync} from 'node:fs'
import {join} from 'node:path'
import process from 'node:process'
import {
  checkAfterConvergence,
  checkBeforeConvergence,
  type Ack,
  type ClientReport,
  type GraphNode,
  type Observation,
  type Probe,
  type ProjectView,
  type Snapshot,
  type Violation,
} from './checker.ts'
import {makeInjector, type ApiControl, type Fired, type Injector} from './faults.ts'
import {BRANCHES, historyValues, initCheckout} from './git.ts'
import type {CrashKind, Invariant} from './kinds.ts'
import {startProxy, type Proxy, type RequestMeta} from './proxy.ts'
import {
  asNumber,
  asString,
  ensureDir,
  errorText,
  isRecord,
  makeRng,
  needNullableString,
  needObject,
  needString,
  needStringArray,
  parseJson,
  percentile,
  readJsonl,
  sleep,
  writeAtomic,
  type Rng,
} from './util.ts'
import {
  casRef,
  fixtures,
  getObject,
  makeEnvelope,
  putObject,
  readEvents,
  readRefs,
  statusOf,
  strictBody,
  type AuditRow,
  type CasOutcome,
  type Endpoint,
  type Result,
} from './wire.ts'

export type CampaignConfig = {
  label: string
  api: string
  projects: string[]
  clientsPerProject: number
  cycles: number
  seed: number
  probes: boolean
  crashKinds: CrashKind[]
  blackholeMs: number
  timeoutMs: number
  deadlineMs: number
  workDir: string
  apiControl: ApiControl | null
  restartDb: () => Promise<void>
  readAudit: (project: string) => Promise<AuditRow[]>
  log: (message: string) => void
}

export type CampaignResult = {
  status: 'pass' | 'fail' | 'cannot-decide'
  reason: string | null
  violation: Violation | null
  cyclesRun: number
  metrics: Record<string, number | null | Record<string, number>>
}

type ClientInfo = {id: string; project: string; dir: string; logFile: string}

type ClientExit = {id: string; code: number | null; signal: NodeJS.Signals | null; stdout: string; stderr: string}

type Tally = {
  cas: Record<string, number>
  casMs: number[]
  transitions: Set<string>
  merges: number
  retried: number
  retryConverged: number
  abandoned: number
  clientsKilled: number
  injected: Record<string, number>
  midflight: Record<string, number>
  probes: {stale: number; nonFastForward: number}
}

type Ctx = {
  cfg: CampaignConfig
  rng: Rng
  clients: ClientInfo[]
  proxy: Proxy
  graph: Map<string, GraphNode>
  unreadable: Set<string>
  acks: Ack[]
  losers: Set<string>
  offsets: Map<string, number>
  tally: Tally
  injector: Injector | null
}

type CasFields = {requestId: string; ref: string; next: string; expected: string | null; tx: string | null}

type Entry = {head: string | null; tids: string[]}

type ProbeDraft = Omit<Probe, 'after'>

const CLIENT_FILE = new URL('./client.ts', import.meta.url).pathname
const REFS = ['branches/main', 'branches/dev', 'proposals/pr-1']
const INVARIANTS: Invariant[] = [
  'lost-transition',
  'losing-cas-not-409',
  '409-changed-state',
  'head-not-in-git',
  'audit-ref-move-mismatch',
  'store-integrity',
  'q-mismatch',
  'non-fast-forward-move',
  'convergence-failure',
  'hosted-unreadable',
]

function endpointFor(ctx: Ctx, project: string, base: string, client: string): Endpoint {
  return {base, project, client, timeoutMs: Math.max(ctx.cfg.timeoutMs, 4000)}
}

function direct(ctx: Ctx, project: string): Endpoint {
  return endpointFor(ctx, project, ctx.cfg.api, 'rig-driver')
}

export function crashSchedule(kinds: CrashKind[], cycles: number, rng: Rng): CrashKind[] {
  const rotation: CrashKind[] = [...kinds, 'none']
  const offset = rng.int(0, rotation.length - 1)
  return Array.from({length: cycles}, (_, index) => rotation[(index + offset) % rotation.length] ?? 'none')
}

function runClient(info: ClientInfo, specFile: string, children: Map<string, ChildProcess>): Promise<ClientExit> {
  return new Promise((resolve) => {
    const args = ['--experimental-strip-types', '--no-warnings', CLIENT_FILE, specFile]
    const child = spawn(process.execPath, args, {stdio: ['ignore', 'pipe', 'pipe']})
    children.set(info.id, child)
    let stdout = ''
    let stderr = ''
    child.stdout.on('data', (chunk: Buffer) => (stdout += chunk.toString('utf8')))
    child.stderr.on('data', (chunk: Buffer) => (stderr += chunk.toString('utf8')))
    child.on('error', (error) => resolve({id: info.id, code: -1, signal: null, stdout, stderr: errorText(error)}))
    child.on('close', (code, signal) => resolve({id: info.id, code, signal, stdout, stderr}))
  })
}

function writeSpec(ctx: Ctx, info: ClientInfo, mode: 'cycle' | 'converge', cycle: number, plan: string[]): string {
  const file = join(ctx.cfg.workDir, 'specs', `${info.id}-${cycle}-${mode}.json`)
  const spec = {
    id: info.id,
    project: info.project,
    base: ctx.proxy.url,
    dir: info.dir,
    logFile: info.logFile,
    mode,
    cycle,
    timeoutMs: ctx.cfg.timeoutMs,
    deadlineMs: ctx.cfg.deadlineMs,
    plan,
    refs: REFS,
  }
  writeAtomic(file, JSON.stringify(spec))
  return file
}

const PLAN_CHOICES = [
  {item: 'branches/main', weight: 4},
  {item: 'branches/dev', weight: 2},
  {item: 'proposals/pr-1', weight: 3},
]

export function makePlan(rng: Rng): string[] {
  const length = rng.int(1, 5)
  const plan: string[] = []
  for (let position = 0; position < length; position += 1) {
    const previous = plan[position - 1]
    const allowed = PLAN_CHOICES.filter(
      (choice) => !(previous !== undefined && previous.startsWith('proposals/') && choice.item === previous),
    )
    plan.push(rng.weighted(allowed))
  }
  return plan
}

async function projectsReadable(ctx: Ctx): Promise<boolean> {
  const replies = await Promise.all(ctx.cfg.projects.map((project) => readRefs(direct(ctx, project))))
  return replies.every((reply) => reply.ok)
}

async function ensureApiStarted(control: ApiControl | null): Promise<void> {
  if (control !== null && !control.alive()) await control.start()
}

async function readyApi(ctx: Ctx): Promise<void> {
  await ensureApiStarted(ctx.cfg.apiControl)
  for (let attempt = 0; attempt < 120; attempt += 1) {
    if (await projectsReadable(ctx)) return
    await sleep(500)
  }
  throw new Error('infra: the API did not recover after the injected fault')
}

function casFields(row: Record<string, unknown>): CasFields | null {
  try {
    return {
      requestId: needString(row, 'requestId'),
      ref: needString(row, 'ref'),
      next: needString(row, 'next'),
      expected: needNullableString(row, 'expected'),
      tx: asString(row['tx']),
    }
  } catch {
    return null
  }
}

function countCas(tally: Tally, status: number, elapsed: number | null): void {
  const key = String(status)
  tally.cas[key] = (tally.cas[key] ?? 0) + 1
  if (elapsed !== null && status === 200) tally.casMs.push(elapsed)
}

function addAck(ctx: Ctx, info: ClientInfo, fields: CasFields): void {
  ctx.acks.push({project: info.project, ...fields, via: 'status'})
}

function addLoser(ctx: Ctx, _info: ClientInfo, fields: CasFields): void {
  ctx.losers.add(fields.requestId)
}

const STATUS_EFFECTS: Record<number, (ctx: Ctx, info: ClientInfo, fields: CasFields) => void> = {
  200: addAck,
  409: addLoser,
}

function absorbCas(ctx: Ctx, info: ClientInfo, row: Record<string, unknown>): void {
  const status = asNumber(row['status']) ?? 0
  countCas(ctx.tally, status, asNumber(row['ms']))
  const fields = casFields(row)
  if (fields !== null) STATUS_EFFECTS[status]?.(ctx, info, fields)
}

function absorbApplied(ctx: Ctx, info: ClientInfo, row: Record<string, unknown>): void {
  const ref = asString(row['ref'])
  const next = asString(row['next'])
  if (ref === null || next === null) return
  const ack: Ack = {
    project: info.project,
    ref,
    requestId: `applied-${next}`,
    expected: null,
    next,
    tx: asString(row['tx']),
    via: 'ancestry',
  }
  ctx.acks.push(ack)
}

function absorbTx(ctx: Ctx, _info: ClientInfo, row: Record<string, unknown>): void {
  const tx = asString(row['tx'])
  if (tx !== null) ctx.tally.transitions.add(tx)
}

function absorbMerge(ctx: Ctx): void {
  ctx.tally.merges += 1
}

function absorbRetry(ctx: Ctx, _info: ClientInfo, row: Record<string, unknown>): void {
  ctx.tally.retried += 1
  ctx.tally.retryConverged += row['converged'] === true ? 1 : 0
}

function absorbAbandon(ctx: Ctx): void {
  ctx.tally.abandoned += 1
}

const EVENT_HANDLERS: Record<string, (ctx: Ctx, info: ClientInfo, row: Record<string, unknown>) => void> = {
  cas: absorbCas,
  applied: absorbApplied,
  tx: absorbTx,
  merge: absorbMerge,
  retry: absorbRetry,
  abandon: absorbAbandon,
}

function absorbRow(ctx: Ctx, info: ClientInfo, row: Record<string, unknown>): void {
  const handler = EVENT_HANDLERS[asString(row['ev']) ?? '']
  if (handler !== undefined) handler(ctx, info, row)
}

function absorbClient(ctx: Ctx, info: ClientInfo): void {
  const {rows, nextByte} = readJsonl(info.logFile, ctx.offsets.get(info.logFile) ?? 0)
  ctx.offsets.set(info.logFile, nextByte)
  rows.filter(isRecord).forEach((row) => absorbRow(ctx, info, row))
}

function absorbLogs(ctx: Ctx): void {
  ctx.clients.forEach((info) => absorbClient(ctx, info))
}

async function fetchObjectText(endpoint: Endpoint, name: string): Promise<string | null> {
  for (let attempt = 0; attempt < 5; attempt += 1) {
    const reply = await getObject(endpoint, name)
    if (reply.ok) return reply.value
    await sleep(200)
  }
  return null
}

async function learnObject(ctx: Ctx, endpoint: Endpoint, name: string): Promise<string[]> {
  const text = await fetchObjectText(endpoint, name)
  const body = text === null ? null : strictBody(name, text)
  if (body === null) {
    ctx.unreadable.add(name)
    return []
  }
  ctx.graph.set(name, {parents: body.parents, tx: body.tx})
  return body.parents
}

async function growGraph(ctx: Ctx, project: string, head: string): Promise<void> {
  const endpoint = direct(ctx, project)
  const stack = [head]
  for (let name = stack.pop(); name !== undefined; name = stack.pop()) {
    if (ctx.graph.has(name) || ctx.unreadable.has(name)) continue
    stack.push(...(await learnObject(ctx, endpoint, name)))
  }
}

function describeFailure(refs: Result<unknown>, events: Result<unknown>): string {
  return refs.ok ? (events.ok ? 'unknown' : events.error) : refs.error
}

async function readView(ctx: Ctx, project: string): Promise<ProjectView> {
  const endpoint = direct(ctx, project)
  let last = 'no attempt'
  for (let attempt = 0; attempt < 10; attempt += 1) {
    const [refs, events] = await Promise.all([readRefs(endpoint), readEvents(endpoint)])
    if (refs.ok && events.ok) return {refs: refs.value, moves: events.value, audit: await ctx.cfg.readAudit(project)}
    last = describeFailure(refs, events)
    await sleep(300)
  }
  throw new Error(`infra: ${project} is unreadable: ${last}`)
}

function addHistory(values: Record<string, Record<string, Set<string>>>, info: ClientInfo): void {
  const perProject = (values[info.project] ??= {})
  for (const branch of BRANCHES) {
    const slot = (perProject[`branches/${branch}`] ??= new Set<string>())
    historyValues(info.dir, branch).forEach((value) => slot.add(value))
  }
}

function collectGit(ctx: Ctx): Record<string, Record<string, Set<string>>> {
  const values: Record<string, Record<string, Set<string>>> = {}
  ctx.clients.forEach((info) => addHistory(values, info))
  return values
}

async function growFrom(ctx: Ctx, project: string, view: ProjectView): Promise<void> {
  for (const head of Object.values(view.refs)) {
    if (head !== null) await growGraph(ctx, project, head)
  }
}

async function observe(ctx: Ctx, withGit: boolean): Promise<Observation> {
  absorbLogs(ctx)
  const projects: Record<string, ProjectView> = {}
  for (const project of ctx.cfg.projects) {
    const view = await readView(ctx, project)
    projects[project] = view
    await growFrom(ctx, project, view)
  }
  const gitValues = withGit ? collectGit(ctx) : {}
  return {projects, graph: ctx.graph, unreadable: [...ctx.unreadable], acks: ctx.acks, losers: ctx.losers, gitValues}
}

function lastLine(text: string): string {
  const lines = text.trim().split('\n')
  return lines[lines.length - 1] ?? ''
}

function reportEntry(entry: unknown): Entry {
  const record = needObject(entry, 'report entry')
  return {head: needNullableString(record, 'head'), tids: needStringArray(record, 'tids')}
}

function parseReport(exit: ClientExit, project: string): ClientReport | null {
  try {
    const raw = needObject(parseJson(lastLine(exit.stdout)), 'client report')
    const refs = Object.entries(needObject(raw['refs'], 'report refs')).map(([ref, entry]): [string, Entry] => [
      ref,
      reportEntry(entry),
    ])
    return {id: exit.id, project, refs: Object.fromEntries(refs), fsck: needStringArray(raw, 'fsck')}
  } catch {
    return null
  }
}

async function convergeClient(ctx: Ctx, info: ClientInfo, cycle: number, pass: number): Promise<ClientReport> {
  const exit = await runClient(info, writeSpec(ctx, info, 'converge', cycle * 10 + pass, []), new Map())
  if (exit.code !== 0) {
    throw new Error(
      `${info.id} converge pass ${pass} exited ${exit.code ?? exit.signal}: ${exit.stderr.trim().slice(-300)}`,
    )
  }
  const report = parseReport(exit, info.project)
  if (report === null) throw new Error(`${info.id} printed no converge report`)
  return report
}

function projectClients(ctx: Ctx, project: string, only: Set<string> | null): ClientInfo[] {
  return ctx.clients.filter((info) => info.project === project && (only === null || only.has(info.id)))
}

async function convergeProject(
  ctx: Ctx,
  cycle: number,
  project: string,
  pass: number,
  only: Set<string> | null,
): Promise<ClientReport[]> {
  const reports: ClientReport[] = []
  for (const info of projectClients(ctx, project, only)) reports.push(await convergeClient(ctx, info, cycle, pass))
  return reports
}

async function convergePass(
  ctx: Ctx,
  cycle: number,
  pass: number,
  only: Set<string> | null,
  latest: Map<string, ClientReport>,
): Promise<void> {
  const groups = await Promise.all(ctx.cfg.projects.map((project) => convergeProject(ctx, cycle, project, pass, only)))
  groups.flat().forEach((report) => latest.set(report.id, report))
}

async function hostedRefs(ctx: Ctx): Promise<Record<string, Record<string, string | null>>> {
  const out: Record<string, Record<string, string | null>> = {}
  for (const project of ctx.cfg.projects) {
    const reply = await readRefs(direct(ctx, project))
    if (!reply.ok) throw new Error(`cannot read ${project} refs after converge: ${reply.error}`)
    out[project] = reply.value
  }
  return out
}

function isUnsettled(report: ClientReport, hosted: Record<string, string | null>): boolean {
  return Object.entries(report.refs).some(([ref, entry]) => entry.head !== (hosted[ref] ?? null))
}

async function unsettledClients(ctx: Ctx, latest: Map<string, ClientReport>): Promise<Set<string>> {
  const hosted = await hostedRefs(ctx)
  const behind = [...latest.values()].filter((report) => isUnsettled(report, hosted[report.project] ?? {}))
  return new Set(behind.map((report) => report.id))
}

async function converge(ctx: Ctx, cycle: number): Promise<ClientReport[]> {
  const latest = new Map<string, ClientReport>()
  let only: Set<string> | null = null
  for (let pass = 1; pass <= 4; pass += 1) {
    await convergePass(ctx, cycle, pass, only, latest)
    only = await unsettledClients(ctx, latest)
    if (only.size === 0) break
  }
  return [...latest.values()]
}

async function safeConverge(ctx: Ctx, cycle: number): Promise<{reports: ClientReport[]} | {failure: string}> {
  try {
    return {reports: await converge(ctx, cycle)}
  } catch (error) {
    return {failure: errorText(error)}
  }
}

async function snapshotOf(ctx: Ctx, project: string): Promise<Snapshot> {
  const view = await readView(ctx, project)
  return {refs: view.refs, moves: view.moves.length, audit: view.audit.length}
}

type Orphan = {next: string; decisions: string[]}

async function putProbeObject(endpoint: Endpoint, item: {name: string; text: string}): Promise<void> {
  const stored = await putObject(endpoint, item.name, item.text, `rig-probe-put-${item.name.slice(0, 8)}`)
  if (!stored.ok) throw new Error(`infra: probe object upload failed: ${stored.error}`)
}

async function storeOrphan(endpoint: Endpoint, ref: string): Promise<Orphan> {
  for (const entry of fixtures().objects) await putProbeObject(endpoint, entry)
  const kind = ref.startsWith('proposals/') ? 'proposal' : 'snapshot'
  const orphan = makeEnvelope(kind, {tx: null, tag: `orphan:${ref}`, parents: []})
  if (kind === 'snapshot') {
    await putProbeObject(endpoint, orphan)
    return {next: orphan.name, decisions: []}
  }
  const subject = {kind: 'proposal', id: orphan.name}
  const decision = makeEnvelope('decision', {
    tx: null,
    tag: `rig-probe:${ref}`,
    parents: [],
    subject,
    outcome: 'approved',
  })
  await putProbeObject(endpoint, decision)
  await putProbeObject(endpoint, orphan)
  return {next: orphan.name, decisions: [decision.name]}
}

function orphanPayload(
  expected: string | null,
  orphan: Orphan,
): {
  expected: string | null
  next: string
  closure: string[]
  decisions?: string[]
} {
  const payload = {expected, next: orphan.next, closure: [orphan.next]}
  return orphan.decisions.length > 0 ? {...payload, decisions: orphan.decisions} : payload
}

function staleExpected(obs: Observation, head: string, ref: string): string {
  const bogus = makeEnvelope('snapshot', {tx: null, tag: `bogus:${ref}`, parents: []})
  return obs.graph.get(head)?.parents[0] ?? bogus.name
}

function probeOf(
  project: string,
  ref: string,
  kind: Probe['kind'],
  outcome: CasOutcome,
  hosted: string,
  before: Snapshot,
): ProbeDraft {
  return {
    project,
    ref,
    kind,
    status: outcome.kind === 'error' ? null : statusOf(outcome),
    current: outcome.kind === 'conflict' ? outcome.current : null,
    hosted,
    before,
  }
}

async function probeRef(
  ctx: Ctx,
  obs: Observation,
  project: string,
  ref: string,
  head: string,
  before: Snapshot,
): Promise<ProbeDraft[]> {
  const endpoint = direct(ctx, project)
  const orphan = await storeOrphan(endpoint, ref)
  const stale = await casRef(
    endpoint,
    ref,
    orphanPayload(staleExpected(obs, head, ref), orphan),
    `rig-probe-stale-${ref}`,
  )
  ctx.tally.probes.stale += 1
  const found = [probeOf(project, ref, 'stale', stale, head, before)]
  if (!ref.startsWith('branches/')) return found
  const forced = await casRef(endpoint, ref, orphanPayload(head, orphan), `rig-probe-nonff-${ref}`)
  ctx.tally.probes.nonFastForward += 1
  return [...found, probeOf(project, ref, 'non-fast-forward', forced, head, before)]
}

async function probeProject(ctx: Ctx, obs: Observation, project: string): Promise<Probe[]> {
  const view = obs.projects[project]
  if (view === undefined) return []
  const before = await snapshotOf(ctx, project)
  const batch: ProbeDraft[] = []
  for (const [ref, head] of Object.entries(view.refs)) {
    if (head !== null) batch.push(...(await probeRef(ctx, obs, project, ref, head, before)))
  }
  const after = await snapshotOf(ctx, project)
  return batch.map((probe) => ({...probe, after}))
}

async function runProbes(ctx: Ctx, obs: Observation): Promise<Probe[]> {
  const probes: Probe[] = []
  for (const project of ctx.cfg.projects) probes.push(...(await probeProject(ctx, obs, project)))
  return probes
}

async function runWriters(ctx: Ctx, cycle: number, kind: CrashKind): Promise<{exits: ClientExit[]; fired: Fired}> {
  const children = new Map<string, ChildProcess>()
  const injector = makeInjector(kind, {
    rng: ctx.rng,
    clientIds: ctx.clients.map((info) => info.id),
    clients: children,
    proxy: ctx.proxy,
    api: ctx.cfg.apiControl,
    restartDb: ctx.cfg.restartDb,
    blackholeMs: ctx.cfg.blackholeMs,
  })
  ctx.injector = injector
  const plans = ctx.clients.map(() => makePlan(ctx.rng))
  const running = ctx.clients.map((info, index) =>
    runClient(info, writeSpec(ctx, info, 'cycle', cycle, plans[index] ?? []), children),
  )
  const exits = await Promise.all(running)
  const fired = await injector.finish()
  ctx.injector = null
  return {exits, fired}
}

function count(record: Record<string, number>, key: string): number {
  return record[key] ?? 0
}

function violationCounts(violation: Violation | null): Record<string, number> {
  return Object.fromEntries(INVARIANTS.map((name) => [name, violation?.invariant === name ? 1 : 0]))
}

function metricsOf(ctx: Ctx, cyclesRun: number, violation: Violation | null): CampaignResult['metrics'] {
  const t = ctx.tally
  return {
    cycles: cyclesRun,
    transitions: t.transitions.size,
    acknowledged: ctx.acks.length,
    cas_requests: Object.values(t.cas).reduce((sum, value) => sum + value, 0),
    cas_200: count(t.cas, '200'),
    cas_409: count(t.cas, '409'),
    cas_422: count(t.cas, '422'),
    cas_no_answer: count(t.cas, '0'),
    cas_p95_ms: percentile(t.casMs, 95),
    merges: t.merges,
    proposals_retried: t.retried,
    proposals_retry_converged: t.retryConverged,
    proposals_abandoned: t.abandoned,
    clients_killed: t.clientsKilled,
    probes_stale: t.probes.stale,
    probes_non_fast_forward: t.probes.nonFastForward,
    crash_injected: t.injected,
    crash_midflight: t.midflight,
    violations: violationCounts(violation),
  }
}

function describe(violation: Violation): string {
  return `${violation.invariant}: ${violation.project} ${violation.ref ?? ''} ${violation.detail}`.replace(/\s+/g, ' ')
}

function buildResult(ctx: Ctx, cyclesRun: number, violation: Violation | null, infra: string | null): CampaignResult {
  const metrics = metricsOf(ctx, cyclesRun, violation)
  if (infra !== null) return {status: 'cannot-decide', reason: `infra: ${infra}`, violation: null, cyclesRun, metrics}
  if (violation !== null) return {status: 'fail', reason: describe(violation), violation, cyclesRun, metrics}
  return {status: 'pass', reason: null, violation: null, cyclesRun, metrics}
}

function bump(record: Record<string, number>, key: string): void {
  record[key] = (record[key] ?? 0) + 1
}

function noteInjection(ctx: Ctx, kind: CrashKind, fired: Fired, exits: ClientExit[]): void {
  bump(ctx.tally.injected, kind)
  if (fired.midflight) bump(ctx.tally.midflight, kind)
  ctx.tally.clientsKilled += exits.filter((exit) => exit.signal === 'SIGKILL').length
  if (fired.error !== null) throw new Error(`fault injection ${kind} failed: ${fired.error}`)
}

function isStuck(exit: ClientExit): boolean {
  return exit.code !== 0 && exit.signal !== 'SIGKILL'
}

function ownerOf(ctx: Ctx, id: string): string {
  return ctx.clients.find((info) => info.id === id)?.project ?? '*'
}

function stuckViolation(ctx: Ctx, exits: ClientExit[]): Violation | null {
  const stuck = exits.find(isStuck)
  if (stuck === undefined) return null
  const detail = `${stuck.id} exited ${stuck.code ?? stuck.signal}: ${stuck.stderr.trim().slice(-240)}`
  return {invariant: 'convergence-failure', project: ownerOf(ctx, stuck.id), ref: null, detail}
}

async function afterConvergence(ctx: Ctx, cycle: number): Promise<Violation | null> {
  const merged = await safeConverge(ctx, cycle)
  if ('failure' in merged) return {invariant: 'convergence-failure', project: '*', ref: null, detail: merged.failure}
  const after = await observe(ctx, false)
  const probes = ctx.cfg.probes ? await runProbes(ctx, after) : []
  return checkAfterConvergence(after, merged.reports, probes)
}

async function oneCycle(ctx: Ctx, cycle: number, kind: CrashKind): Promise<Violation | null> {
  const {exits, fired} = await runWriters(ctx, cycle, kind)
  noteInjection(ctx, kind, fired, exits)
  await readyApi(ctx)
  const early = checkBeforeConvergence(await observe(ctx, true))
  if (early !== null) return early
  const stuck = stuckViolation(ctx, exits)
  if (stuck !== null) return stuck
  return afterConvergence(ctx, cycle)
}

function logProgress(ctx: Ctx, completed: number): void {
  if (completed % 5 !== 0 && completed !== ctx.cfg.cycles) return
  ctx.cfg.log(
    `${ctx.cfg.label}: ${completed}/${ctx.cfg.cycles} cycles, ${ctx.tally.transitions.size} transitions, ${ctx.acks.length} acknowledged`,
  )
}

async function runCycles(ctx: Ctx, schedule: CrashKind[], progress: {completed: number}): Promise<Violation | null> {
  for (const [cycle, kind] of schedule.entries()) {
    const violation = await oneCycle(ctx, cycle, kind)
    progress.completed = cycle + 1
    if (violation !== null) return violation
    logProgress(ctx, progress.completed)
  }
  return null
}

function makeClients(cfg: CampaignConfig): ClientInfo[] {
  return Array.from({length: cfg.projects.length * cfg.clientsPerProject}, (_, index) => {
    const id = `c${index}`
    const dir = join(cfg.workDir, 'clients', id)
    initCheckout(dir)
    return {
      id,
      project: cfg.projects[index % cfg.projects.length] ?? '',
      dir,
      logFile: join(cfg.workDir, 'logs', `${id}.jsonl`),
    }
  })
}

function emptyTally(): Tally {
  return {
    cas: {},
    casMs: [],
    transitions: new Set(),
    merges: 0,
    retried: 0,
    retryConverged: 0,
    abandoned: 0,
    clientsKilled: 0,
    injected: {},
    midflight: {},
    probes: {stale: 0, nonFastForward: 0},
  }
}

async function makeCtx(cfg: CampaignConfig, rng: Rng): Promise<Ctx> {
  rmSync(cfg.workDir, {recursive: true, force: true})
  ensureDir(join(cfg.workDir, 'specs'))
  const ctx: Ctx = {
    cfg,
    rng,
    clients: makeClients(cfg),
    proxy: await startProxy(cfg.api),
    graph: new Map(),
    unreadable: new Set(),
    acks: [],
    losers: new Set(),
    offsets: new Map(),
    tally: emptyTally(),
    injector: null,
  }
  ctx.proxy.onRequest((meta: RequestMeta) => ctx.injector?.onRequest(meta))
  return ctx
}

export async function runCampaign(cfg: CampaignConfig): Promise<CampaignResult> {
  const rng = makeRng(cfg.seed)
  const ctx = await makeCtx(cfg, rng)
  const schedule = crashSchedule(cfg.crashKinds, cfg.cycles, rng)
  const progress = {completed: 0}
  try {
    await readyApi(ctx)
    const violation = await runCycles(ctx, schedule, progress)
    return buildResult(ctx, progress.completed, violation, null)
  } catch (error) {
    return buildResult(ctx, progress.completed, null, errorText(error).replace(/^infra: /, ''))
  } finally {
    await ctx.proxy.close()
  }
}
