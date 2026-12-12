import type {Invariant} from './kinds.ts'
import {isString, walkAncestors} from './util.ts'
import type {AuditRow, Move} from './wire.ts'

export type Violation = {invariant: Invariant; project: string; ref: string | null; detail: string}

export type Ack = {
  project: string
  ref: string
  requestId: string
  expected: string | null
  next: string
  tx: string | null
  via: 'status' | 'ancestry'
}

export type ProjectView = {
  refs: Record<string, string | null>
  moves: Move[]
  audit: AuditRow[]
}

export type GraphNode = {parents: string[]; tx: string | null}

export type Observation = {
  projects: Record<string, ProjectView>
  graph: Map<string, GraphNode>
  unreadable: string[]
  acks: Ack[]
  losers: Set<string>
  gitValues: Record<string, Record<string, Set<string>>>
}

export type ClientReport = {
  id: string
  project: string
  refs: Record<string, {head: string | null; tids: string[]}>
  fsck: string[]
}

export type Snapshot = {refs: Record<string, string | null>; moves: number; audit: number}

export type Probe = {
  project: string
  ref: string
  kind: 'stale' | 'non-fast-forward'
  status: number | null
  current: string | null
  hosted: string | null
  before: Snapshot
  after: Snapshot
}

const BRANCH_PREFIX = 'branches/'

function violation(invariant: Invariant, project: string, ref: string | null, detail: string): Violation {
  return {invariant, project, ref, detail}
}

function parentsIn(graph: Map<string, GraphNode>, name: string): string[] {
  return graph.get(name)?.parents ?? []
}

export function ancestorsOf(graph: Map<string, GraphNode>, head: string): Set<string> {
  return walkAncestors(head, (name) => parentsIn(graph, name))
}

export function hostedTids(graph: Map<string, GraphNode>, head: string): Set<string> {
  return new Set([...ancestorsOf(graph, head)].map((name) => graph.get(name)?.tx).filter(isString))
}

function headOf(obs: Observation, project: string, ref: string): string | null {
  return obs.projects[project]?.refs[ref] ?? null
}

function cached<V>(map: Map<string, V>, key: string, make: () => V): V {
  const hit = map.get(key)
  if (hit !== undefined) return hit
  const made = make()
  map.set(key, made)
  return made
}

export function checkStoreIntegrity(obs: Observation): Violation[] {
  return obs.unreadable.map((name) =>
    violation('store-integrity', '*', null, `hosted object ${name} is absent or corrupt`),
  )
}

function ackLabel(ack: Ack): string {
  return ack.tx ?? ack.next
}

function ackViolation(obs: Observation, ack: Ack, ancestryOf: (head: string) => Set<string>): Violation[] {
  const head = headOf(obs, ack.project, ack.ref)
  if (head === null) {
    return [violation('lost-transition', ack.project, ack.ref, `acknowledged ${ackLabel(ack)} but the ref is empty`)]
  }
  if (ancestryOf(head).has(ack.next)) return []
  const detail = `acknowledged ${ackLabel(ack)} (${ack.requestId}) is not an ancestor of the hosted head`
  return [violation('lost-transition', ack.project, ack.ref, detail)]
}

export function checkAckedPresent(obs: Observation): Violation[] {
  const cache = new Map<string, Set<string>>()
  const ancestryOf = (head: string): Set<string> => cached(cache, head, () => ancestorsOf(obs.graph, head))
  return obs.acks.flatMap((ack) => ackViolation(obs, ack, ancestryOf))
}

function branchHeads(view: ProjectView): [string, string][] {
  return Object.entries(view.refs).flatMap(([ref, value]): [string, string][] =>
    ref.startsWith(BRANCH_PREFIX) && value !== null ? [[ref, value]] : [],
  )
}

function inGit(obs: Observation, project: string, ref: string, value: string): boolean {
  return obs.gitValues[project]?.[ref]?.has(value) === true
}

export function checkHeadsInGit(obs: Observation): Violation[] {
  return Object.entries(obs.projects).flatMap(([project, view]) =>
    branchHeads(view)
      .filter(([ref, value]) => !inGit(obs, project, ref, value))
      .map(([ref, value]) =>
        violation('head-not-in-git', project, ref, `hosted head ${value} is in no client's git history`),
      ),
  )
}

function refReportViolations(
  obs: Observation,
  report: ClientReport,
  ref: string,
  entry: {head: string | null; tids: string[]},
): Violation[] {
  const head = headOf(obs, report.project, ref)
  const hosted = head === null ? new Set<string>() : hostedTids(obs.graph, head)
  const local = new Set(entry.tids)
  const lost = [...local]
    .filter((tid) => !hosted.has(tid))
    .map((tid) =>
      violation('lost-transition', report.project, ref, `client ${report.id} holds ${tid}, hosted does not`),
    )
  const split =
    entry.head === head
      ? []
      : [
          violation(
            'q-mismatch',
            report.project,
            ref,
            `client ${report.id} head ${entry.head} differs from hosted ${head}`,
          ),
        ]
  const behind =
    entry.head === head
      ? [...hosted]
          .filter((tid) => !local.has(tid))
          .map((tid) => violation('q-mismatch', report.project, ref, `client ${report.id} lacks ${tid}`))
      : []
  return [...lost, ...split, ...behind]
}

function reportViolations(obs: Observation, report: ClientReport): Violation[] {
  const broken = report.fsck.map((message) =>
    violation('store-integrity', report.project, null, `client ${report.id}: ${message}`),
  )
  const refs = Object.entries(report.refs).flatMap(([ref, entry]) => refReportViolations(obs, report, ref, entry))
  return [...broken, ...refs]
}

export function checkClientReports(obs: Observation, reports: ClientReport[]): Violation[] {
  return reports.flatMap((report) => reportViolations(obs, report))
}

function staleViolation(probe: Probe): Violation[] {
  const said = probe.status ?? 'no reply'
  if (probe.status !== 409) {
    return [violation('losing-cas-not-409', probe.project, probe.ref, `a stale CAS answered ${said}`)]
  }
  if (probe.current === probe.hosted) return []
  const detail = `409 carried current ${probe.current}, hosted is ${probe.hosted}`
  return [violation('losing-cas-not-409', probe.project, probe.ref, detail)]
}

function forcedViolation(probe: Probe): Violation[] {
  const accepted = probe.status === 200 || probe.status === null
  const detail = `a non-fast-forward CAS answered ${probe.status ?? 'no reply'}`
  return accepted ? [violation('non-fast-forward-move', probe.project, probe.ref, detail)] : []
}

function probeViolation(probe: Probe): Violation[] {
  return probe.kind === 'stale' ? staleViolation(probe) : forcedViolation(probe)
}

export function checkLosingCas(probes: Probe[]): Violation[] {
  return probes.flatMap(probeViolation)
}

function sameSnapshot(a: Snapshot, b: Snapshot): boolean {
  if (a.moves !== b.moves || a.audit !== b.audit) return false
  return JSON.stringify(Object.entries(a.refs).toSorted()) === JSON.stringify(Object.entries(b.refs).toSorted())
}

function isLoser(obs: Observation, row: AuditRow): boolean {
  return row.requestId !== null && obs.losers.has(row.requestId)
}

function changedViolation(probe: Probe): Violation {
  const said = probe.status ?? 'no reply'
  return violation(
    '409-changed-state',
    probe.project,
    probe.ref,
    `a ${probe.kind} CAS answered ${said} and changed hosted state`,
  )
}

function loserRows(obs: Observation): Violation[] {
  return Object.entries(obs.projects).flatMap(([project, view]) =>
    view.audit
      .filter((row) => isLoser(obs, row))
      .map((row) =>
        violation(
          '409-changed-state',
          project,
          row.target,
          `request ${row.requestId} answered 409 yet has an audit row`,
        ),
      ),
  )
}

export function checkNoStateChange(obs: Observation, probes: Probe[]): Violation[] {
  const changed = probes.filter((probe) => !sameSnapshot(probe.before, probe.after)).map(changedViolation)
  return [...changed, ...loserRows(obs)]
}

function tupleKey(ref: string, before: string | null, after: string | null): string {
  return `${ref}|${before ?? '-'}|${after ?? '-'}`
}

function tally(keys: string[]): Map<string, number> {
  const counts = new Map<string, number>()
  for (const key of keys) counts.set(key, (counts.get(key) ?? 0) + 1)
  return counts
}

function surplus(left: Map<string, number>, right: Map<string, number>): string[] {
  return [...left].filter(([key, count]) => count > (right.get(key) ?? 0)).map(([key]) => key)
}

function tupleViolations(project: string, view: ProjectView): Violation[] {
  const rows = view.audit.filter((row) => row.action === 'ref.cas')
  const moveCounts = tally(view.moves.map((move) => tupleKey(move.ref, move.before, move.after)))
  const auditCounts = tally(rows.map((row) => tupleKey(row.target, row.before, row.after)))
  const bare = surplus(moveCounts, auditCounts).map((key) =>
    violation('audit-ref-move-mismatch', project, null, `ref move without an audit row: ${key}`),
  )
  const orphaned = surplus(auditCounts, moveCounts).map((key) =>
    violation('audit-ref-move-mismatch', project, null, `audit row without a ref move: ${key}`),
  )
  return [...bare, ...orphaned]
}

function groupMoves(moves: Move[]): Map<string, Move[]> {
  const byRef = new Map<string, Move[]>()
  for (const move of moves) byRef.set(move.ref, [...(byRef.get(move.ref) ?? []), move])
  return byRef
}

function gapViolation(project: string, ref: string, move: Move, previous: string | null): Violation[] {
  const detail = `move ${move.version} starts at ${move.before}, the chain was at ${previous}`
  return move.before === previous ? [] : [violation('audit-ref-move-mismatch', project, ref, detail)]
}

function lastMoveViolation(project: string, view: ProjectView, ref: string, last: string | null): Violation[] {
  const hosted = view.refs[ref] ?? null
  const detail = `hosted value ${hosted} is not the last move ${last}`
  return hosted === last ? [] : [violation('audit-ref-move-mismatch', project, ref, detail)]
}

function chainViolations(project: string, view: ProjectView, ref: string, list: Move[]): Violation[] {
  const sorted = list.toSorted((a, b) => a.version - b.version)
  const gaps = sorted.flatMap((move, index) => gapViolation(project, ref, move, sorted[index - 1]?.after ?? null))
  const last = sorted[sorted.length - 1]?.after ?? null
  return [...gaps, ...lastMoveViolation(project, view, ref, last)]
}

function unrecordedViolations(project: string, view: ProjectView): Violation[] {
  const moved = new Set(view.moves.map((move) => move.ref))
  return Object.entries(view.refs)
    .filter(([ref, value]) => value !== null && !moved.has(ref))
    .map(([ref, value]) =>
      violation('audit-ref-move-mismatch', project, ref, `ref holds ${value} with no recorded move`),
    )
}

function projectAuditViolations(project: string, view: ProjectView): Violation[] {
  const chains = [...groupMoves(view.moves)].flatMap(([ref, list]) => chainViolations(project, view, ref, list))
  return [...tupleViolations(project, view), ...chains, ...unrecordedViolations(project, view)]
}

function ackMatches(row: AuditRow, ack: Ack, echoes: boolean): boolean {
  return echoes ? row.requestId === ack.requestId : row.before === ack.expected && row.after === ack.next
}

function ackAuditViolation(obs: Observation, ack: Ack, echoes: boolean): Violation[] {
  const rows = (obs.projects[ack.project]?.audit ?? []).filter((row) => row.target === ack.ref)
  const detail = `acknowledged ${ack.requestId} has no audit row`
  return rows.some((row) => ackMatches(row, ack, echoes))
    ? []
    : [violation('audit-ref-move-mismatch', ack.project, ack.ref, detail)]
}

function rigEchoes(obs: Observation): boolean {
  return Object.values(obs.projects).some((view) =>
    view.audit.some((row) => row.requestId?.startsWith('rig-') === true),
  )
}

export function checkAuditMatchesMoves(obs: Observation): Violation[] {
  const perProject = Object.entries(obs.projects).flatMap(([project, view]) => projectAuditViolations(project, view))
  const echoes = rigEchoes(obs)
  const acked = obs.acks.filter((ack) => ack.via === 'status').flatMap((ack) => ackAuditViolation(obs, ack, echoes))
  return [...perProject, ...acked]
}

function moveEnds(move: Move): [string, string] | null {
  const startsAtBranch = move.ref.startsWith(BRANCH_PREFIX)
  return startsAtBranch && move.before !== null && move.after !== null ? [move.before, move.after] : null
}

function isFastForward(graph: Map<string, GraphNode>, before: string, after: string): boolean {
  return before !== after && ancestorsOf(graph, after).has(before)
}

function moveViolation(graph: Map<string, GraphNode>, project: string, move: Move): Violation[] {
  const ends = moveEnds(move)
  if (ends === null || isFastForward(graph, ends[0], ends[1])) return []
  const detail = `move ${move.version} from ${move.before} to ${move.after} is not a fast-forward`
  return [violation('non-fast-forward-move', project, move.ref, detail)]
}

export function checkFastForward(obs: Observation): Violation[] {
  return Object.entries(obs.projects).flatMap(([project, view]) =>
    view.moves.flatMap((move) => moveViolation(obs.graph, project, move)),
  )
}

export function firstViolation(groups: Violation[][]): Violation | null {
  for (const group of groups) {
    const first = group[0]
    if (first !== undefined) return first
  }
  return null
}

export function checkBeforeConvergence(obs: Observation): Violation | null {
  return firstViolation([checkStoreIntegrity(obs), checkAckedPresent(obs), checkHeadsInGit(obs)])
}

export function checkAfterConvergence(obs: Observation, reports: ClientReport[], probes: Probe[]): Violation | null {
  return firstViolation([
    checkStoreIntegrity(obs),
    checkAckedPresent(obs),
    checkClientReports(obs, reports),
    checkLosingCas(probes.filter((probe) => probe.kind === 'stale')),
    checkNoStateChange(obs, probes),
    checkAuditMatchesMoves(obs),
    checkFastForward(obs),
    checkLosingCas(probes.filter((probe) => probe.kind === 'non-fast-forward')),
  ])
}
