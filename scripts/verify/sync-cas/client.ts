import {existsSync, readFileSync} from 'node:fs'
import {join} from 'node:path'
import process from 'node:process'
import {commitHead, readHeadFile, recoverCheckout, switchBranch} from './git.ts'
import {
  appendLine,
  asStringArray,
  errorText,
  isRecord,
  isString,
  needNumber,
  needObject,
  needString,
  needStringArray,
  parseJson,
  sha256,
  sleep,
  walkAncestors,
  writeAtomic,
} from './util.ts'
import {
  casRef,
  fixtures,
  getObject,
  makeEnvelope,
  missingObjects,
  putObject,
  readRef,
  seqAfter,
  statusOf,
  strictBody,
  verifiedBody,
  type CasOutcome,
  type Endpoint,
  type ObjectBody,
} from './wire.ts'

type Spec = {
  id: string
  project: string
  base: string
  dir: string
  logFile: string
  mode: 'cycle' | 'converge'
  cycle: number
  timeoutMs: number
  deadlineMs: number
  plan: string[]
  refs: string[]
}

type Ctx = {
  spec: Spec
  endpoint: Endpoint
  deadline: number
  bodies: Map<string, ObjectBody>
  pushed: Set<string>
  fsckErrors: string[]
  seq: number
}

type Step<T> = {done: true; value: T} | {done: false; why: string}

type PushResult = {kind: 'ok'} | {kind: 'conflict'; current: string | null}

type Plan =
  | {action: 'done'}
  | {action: 'pull'; to: string}
  | {action: 'push'; expected: string | null; next: string}
  | {action: 'merge'; local: string; hosted: string}

const BRANCH_PREFIX = 'branches/'
const CAS_ATTEMPT_LIMIT = 60
const DONE: Plan = {action: 'done'}

function needMode(raw: Record<string, unknown>): 'cycle' | 'converge' {
  const mode = raw['mode']
  if (mode === 'cycle' || mode === 'converge') return mode
  throw new Error('fatal:mode is neither cycle nor converge')
}

function parseSpec(file: string): Spec {
  const raw = needObject(parseJson(readFileSync(file, 'utf8')), 'fatal:spec')
  return {
    id: needString(raw, 'id'),
    project: needString(raw, 'project'),
    base: needString(raw, 'base'),
    dir: needString(raw, 'dir'),
    logFile: needString(raw, 'logFile'),
    mode: needMode(raw),
    cycle: needNumber(raw, 'cycle'),
    timeoutMs: needNumber(raw, 'timeoutMs'),
    deadlineMs: needNumber(raw, 'deadlineMs'),
    plan: needStringArray(raw, 'plan'),
    refs: needStringArray(raw, 'refs'),
  }
}

function logEvent(ctx: Ctx, event: Record<string, unknown>): void {
  appendLine(ctx.spec.logFile, {
    ...event,
    t: Date.now(),
    client: ctx.spec.id,
    project: ctx.spec.project,
    cycle: ctx.spec.cycle,
    mode: ctx.spec.mode,
  })
}

function nextRequestId(ctx: Ctx): string {
  ctx.seq += 1
  return `rig-${ctx.spec.id}-${ctx.spec.cycle}-${ctx.spec.mode}-${process.pid}-${ctx.seq}`
}

async function until<T>(ctx: Ctx, what: string, attempt: () => Promise<Step<T>>): Promise<T> {
  let tries = 0
  let lastWhy = ''
  while (Date.now() < ctx.deadline) {
    const step = await attempt()
    if (step.done) return step.value
    lastWhy = step.why
    tries += 1
    await sleep(Math.min(500, 60 * tries))
  }
  throw new Error(`deadline:${what}: ${lastWhy}`)
}

function objectFile(ctx: Ctx, name: string): string {
  return join(ctx.spec.dir, '.napl', 'objects', name)
}

function hasLocal(ctx: Ctx, name: string): boolean {
  return ctx.bodies.has(name) || existsSync(objectFile(ctx, name))
}

function readLocal(ctx: Ctx, name: string): ObjectBody | null {
  const cached = ctx.bodies.get(name)
  if (cached !== undefined) return cached
  const file = objectFile(ctx, name)
  const body = existsSync(file) ? verifiedBody(name, readFileSync(file, 'utf8')) : null
  if (body !== null) ctx.bodies.set(name, body)
  return body
}

function localParents(ctx: Ctx, name: string): string[] {
  return readLocal(ctx, name)?.parents ?? []
}

function writeLocal(ctx: Ctx, name: string, text: string): void {
  const body = verifiedBody(name, text)
  if (body === null) throw new Error(`corrupt:refusing to store ${name}`)
  writeAtomic(objectFile(ctx, name), text)
  ctx.bodies.set(name, body)
}

function parentsChecked(ctx: Ctx, name: string): string[] {
  const body = readLocal(ctx, name)
  if (body !== null) return body.parents
  ctx.fsckErrors.push(`object ${name} is missing or does not hash to its name`)
  return []
}

function ancestors(ctx: Ctx, head: string): Set<string> {
  return walkAncestors(head, (name) => parentsChecked(ctx, name))
}

function parentsFirst(names: Iterable<string>, parentsOf: (name: string) => string[]): string[] {
  const wanted = new Set(names)
  const done = new Set<string>()
  const order: string[] = []
  const visit = (name: string): void => {
    if (done.has(name) || !wanted.has(name)) return
    done.add(name)
    parentsOf(name).forEach(visit)
    order.push(name)
  }
  wanted.forEach(visit)
  return order
}

async function objectText(ctx: Ctx, name: string): Promise<Step<string>> {
  const reply = await getObject(ctx.endpoint, name)
  if (!reply.ok) return {done: false, why: reply.error}
  if (reply.value === null) throw new Error(`corrupt:hosted object ${name} is absent`)
  return {done: true, value: reply.value}
}

async function downloadObject(ctx: Ctx, name: string): Promise<{text: string; body: ObjectBody}> {
  const text = await until(ctx, `get object ${name}`, () => objectText(ctx, name))
  const body = strictBody(name, text)
  if (body === null) throw new Error(`corrupt:hosted object ${name} does not hash to its name`)
  return {text, body}
}

async function downloadClosure(ctx: Ctx, head: string): Promise<Map<string, {text: string; body: ObjectBody}>> {
  const fetched = new Map<string, {text: string; body: ObjectBody}>()
  const queue = [head]
  for (let name = queue.pop(); name !== undefined; name = queue.pop()) {
    if (fetched.has(name) || hasLocal(ctx, name)) continue
    const entry = await downloadObject(ctx, name)
    fetched.set(name, entry)
    queue.push(...entry.body.parents)
  }
  return fetched
}

function storeFetched(ctx: Ctx, name: string, entry: {text: string} | undefined): void {
  if (entry === undefined) return
  writeLocal(ctx, name, entry.text)
  ctx.pushed.add(name)
}

async function fetchClosure(ctx: Ctx, head: string): Promise<void> {
  const fetched = await downloadClosure(ctx, head)
  const order = parentsFirst(fetched.keys(), (name) => fetched.get(name)?.body.parents ?? [])
  order.forEach((name) => storeFetched(ctx, name, fetched.get(name)))
}

function unpushed(ctx: Ctx, head: string): string[] {
  const names: string[] = []
  const seen = new Set<string>()
  const stack = [head]
  for (let name = stack.pop(); name !== undefined; name = stack.pop()) {
    if (seen.has(name) || ctx.pushed.has(name)) continue
    seen.add(name)
    names.push(name)
    stack.push(...localParents(ctx, name))
  }
  return parentsFirst(names, (name) => localParents(ctx, name))
}

async function putOne(ctx: Ctx, name: string): Promise<void> {
  const text = readFileSync(objectFile(ctx, name), 'utf8')
  await until(ctx, `put object ${name}`, async () => {
    const reply = await putObject(ctx.endpoint, name, text, nextRequestId(ctx))
    return reply.ok ? {done: true, value: true} : {done: false, why: reply.error}
  })
  ctx.pushed.add(name)
}

async function uploadObjects(ctx: Ctx, names: string[]): Promise<void> {
  for (const name of names) await putOne(ctx, name)
}

function pendingFixtures(ctx: Ctx): string[] {
  const pending = fixtures().objects.filter((entry) => !ctx.pushed.has(entry.name))
  for (const entry of pending) {
    if (!existsSync(objectFile(ctx, entry.name))) writeAtomic(objectFile(ctx, entry.name), entry.text)
  }
  return pending.map((entry) => entry.name)
}

async function uploadClosure(ctx: Ctx, head: string): Promise<string[]> {
  await uploadObjects(ctx, pendingFixtures(ctx))
  const candidates = unpushed(ctx, head)
  if (candidates.length === 0) return []
  const missing = await until(ctx, 'objects missing', async () => {
    const reply = await missingObjects(ctx.endpoint, candidates)
    return reply.ok ? {done: true, value: reply.value} : {done: false, why: reply.error}
  })
  await uploadObjects(
    ctx,
    parentsFirst(missing, (name) => localParents(ctx, name)),
  )
  candidates.forEach((name) => ctx.pushed.add(name))
  return candidates
}

type CasRequest = {
  ref: string
  expected: string | null
  next: string
  tx: string | null
  closure: string[]
  decisions: string[]
}

async function attemptCas(ctx: Ctx, request: CasRequest): Promise<CasOutcome> {
  const requestId = nextRequestId(ctx)
  const started = Date.now()
  const closure = request.closure.length > 0 ? request.closure : [request.next]
  const payload = {
    expected: request.expected,
    next: request.next,
    closure,
    ...(request.decisions.length > 0 ? {decisions: request.decisions} : {}),
  }
  const outcome = await casRef(ctx.endpoint, request.ref, payload, requestId)
  const {ref, expected, next, tx} = request
  logEvent(ctx, {ev: 'cas', ref, requestId, expected, next, tx, status: statusOf(outcome), ms: Date.now() - started})
  return outcome
}

function settle(outcome: CasOutcome): PushResult | null {
  if (outcome.kind === 'ok') return {kind: 'ok'}
  if (outcome.kind === 'conflict') return {kind: 'conflict', current: outcome.current}
  if (outcome.kind === 'rejected') throw new Error(`rejected:cas answered ${outcome.status}`)
  return null
}

async function recoverCas(ctx: Ctx, outcome: CasOutcome): Promise<void> {
  if (outcome.kind !== 'missing') return
  const known = outcome.names.filter((name) => hasLocal(ctx, name))
  await uploadObjects(
    ctx,
    parentsFirst(known, (name) => localParents(ctx, name)),
  )
}

async function pushRef(
  ctx: Ctx,
  ref: string,
  expected: string | null,
  next: string,
  tx: string | null,
  decisions: string[] = [],
): Promise<PushResult> {
  const closure = await uploadClosure(ctx, next)
  for (let attempt = 0; attempt < CAS_ATTEMPT_LIMIT && Date.now() < ctx.deadline; attempt += 1) {
    const outcome = await attemptCas(ctx, {ref, expected, next, tx, closure, decisions})
    const result = settle(outcome)
    if (result !== null) return result
    await recoverCas(ctx, outcome)
    await sleep(Math.min(500, 80 * (attempt + 1)))
  }
  throw new Error(`deadline:cas on ${ref} did not complete`)
}

async function hostedHead(ctx: Ctx, ref: string): Promise<string | null> {
  const head = await until(ctx, `read ${ref}`, async () => {
    const reply = await readRef(ctx.endpoint, ref)
    return reply.ok ? {done: true, value: reply.value} : {done: false, why: reply.error}
  })
  if (head !== null) await fetchClosure(ctx, head)
  return head
}

async function noteConflict(
  ctx: Ctx,
  ref: string,
  next: string,
  tx: string | null,
  current: string | null,
): Promise<void> {
  if (current === null) return
  await fetchClosure(ctx, current)
  if (ancestors(ctx, current).has(next)) logEvent(ctx, {ev: 'applied', ref, next, tx})
}

function branchOf(ref: string): string {
  return ref.slice(BRANCH_PREFIX.length)
}

function txOf(ctx: Ctx, name: string): string | null {
  return readLocal(ctx, name)?.tx ?? null
}

function pullOrDone(hosted: string | null): Plan {
  return hosted === null ? DONE : {action: 'pull', to: hosted}
}

function planDivergence(ctx: Ctx, hosted: string, local: string): Plan {
  if (ancestors(ctx, hosted).has(local)) return {action: 'pull', to: hosted}
  if (ancestors(ctx, local).has(hosted)) return {action: 'push', expected: hosted, next: local}
  return {action: 'merge', local, hosted}
}

function planBranch(ctx: Ctx, hosted: string | null, local: string | null): Plan {
  if (hosted === local) return DONE
  if (local === null) return pullOrDone(hosted)
  if (hosted === null) return {action: 'push', expected: null, next: local}
  return planDivergence(ctx, hosted, local)
}

function mergeBranch(ctx: Ctx, ref: string, local: string, hosted: string): void {
  const parents = [local, hosted]
  const seq = seqAfter(parents.map((name) => readLocal(ctx, name)))
  const merge = makeEnvelope('snapshot', {tx: null, tag: `merge:${ref}:${ctx.spec.id}`, parents, seq})
  writeLocal(ctx, merge.name, merge.text)
  commitHead(ctx.spec.dir, merge.name, `merge ${local} ${hosted}`)
  logEvent(ctx, {ev: 'merge', ref, name: merge.name, parents: [local, hosted]})
}

async function pushPlanned(ctx: Ctx, ref: string, expected: string | null, next: string): Promise<boolean> {
  const tx = txOf(ctx, next)
  const pushed = await pushRef(ctx, ref, expected, next, tx)
  if (pushed.kind === 'ok') return true
  await noteConflict(ctx, ref, next, tx, pushed.current)
  return false
}

async function applyPlan(ctx: Ctx, ref: string, plan: Plan): Promise<boolean> {
  if (plan.action === 'done') return true
  if (plan.action === 'pull') {
    commitHead(ctx.spec.dir, plan.to, `pull ${plan.to}`)
    return true
  }
  if (plan.action === 'merge') {
    mergeBranch(ctx, ref, plan.local, plan.hosted)
    return false
  }
  return pushPlanned(ctx, ref, plan.expected, plan.next)
}

async function reconcileBranch(ctx: Ctx, ref: string): Promise<void> {
  switchBranch(ctx.spec.dir, branchOf(ref))
  for (let round = 0; round < CAS_ATTEMPT_LIMIT; round += 1) {
    const hosted = await hostedHead(ctx, ref)
    const plan = planBranch(ctx, hosted, readHeadFile(ctx.spec.dir))
    if (await applyPlan(ctx, ref, plan)) return
  }
  throw new Error(`deadline:${ref} did not converge in ${CAS_ATTEMPT_LIMIT} rounds`)
}

async function branchTransition(ctx: Ctx, ref: string, tx: string): Promise<void> {
  await reconcileBranch(ctx, ref)
  const parent = readHeadFile(ctx.spec.dir)
  const parents = parent === null ? [] : [parent]
  const seq = seqAfter(parents.map((name) => readLocal(ctx, name)))
  const envelope = makeEnvelope('snapshot', {tx, tag: `transition:${ref}`, parents, seq})
  writeLocal(ctx, envelope.name, envelope.text)
  commitHead(ctx.spec.dir, envelope.name, `tx ${tx}`)
  logEvent(ctx, {ev: 'tx', ref, tx, name: envelope.name})
  await reconcileBranch(ctx, ref)
}

function createProposal(ctx: Ctx, ref: string, tx: string, base: string | null, note: string): string {
  const parents = base === null ? [] : [base]
  const envelope = makeEnvelope('proposal', {tx, tag: `${note}:${ref}`, parents})
  writeLocal(ctx, envelope.name, envelope.text)
  logEvent(ctx, {ev: 'tx', ref, tx, name: envelope.name})
  return envelope.name
}

function approveProposal(ctx: Ctx, ref: string, tx: string, proposal: string): string {
  const subject = {kind: 'proposal', id: proposal}
  const envelope = makeEnvelope('decision', {tx, tag: ctx.spec.id, parents: [], subject, outcome: 'approved'})
  writeLocal(ctx, envelope.name, envelope.text)
  return envelope.name
}

async function pushProposal(
  ctx: Ctx,
  ref: string,
  expected: string | null,
  tx: string,
  note: string,
): Promise<{name: string; pushed: PushResult}> {
  const name = createProposal(ctx, ref, tx, expected, note)
  const decision = approveProposal(ctx, ref, tx, name)
  await putOne(ctx, decision)
  return {name, pushed: await pushRef(ctx, ref, expected, name, tx, [decision])}
}

async function wasApplied(ctx: Ctx, ref: string, next: string, tx: string, current: string | null): Promise<boolean> {
  await noteConflict(ctx, ref, next, tx, current)
  return current !== null && ancestors(ctx, current).has(next)
}

async function retryOnce(ctx: Ctx, ref: string, tx: string, current: string | null): Promise<void> {
  const {name, pushed} = await pushProposal(ctx, ref, current, tx, 'retry')
  const converged = pushed.kind === 'ok' || (await wasApplied(ctx, ref, name, tx, pushed.current))
  logEvent(ctx, {ev: 'retry', ref, tx, converged})
  if (!converged) logEvent(ctx, {ev: 'abandon', ref, tx})
}

async function proposalTransition(ctx: Ctx, ref: string, tx: string): Promise<void> {
  const base = await hostedHead(ctx, ref)
  const {name, pushed} = await pushProposal(ctx, ref, base, tx, 'transition')
  if (pushed.kind === 'ok') return
  if (await wasApplied(ctx, ref, name, tx, pushed.current)) return
  await retryOnce(ctx, ref, tx, pushed.current)
}

function transactionIds(ctx: Ctx, head: string): string[] {
  return [...ancestors(ctx, head)]
    .map((name) => readLocal(ctx, name)?.tx)
    .filter(isString)
    .toSorted()
}

function verifyStore(ctx: Ctx, head: string): void {
  for (const name of ancestors(ctx, head)) {
    const file = objectFile(ctx, name)
    if (existsSync(file) && sha256(readFileSync(file, 'utf8')) !== name) {
      ctx.fsckErrors.push(`object ${name} does not hash to its name`)
    }
  }
}

async function convergeRef(ctx: Ctx, ref: string): Promise<{head: string | null; tids: string[]}> {
  if (ref.startsWith(BRANCH_PREFIX)) await reconcileBranch(ctx, ref)
  const head = ref.startsWith(BRANCH_PREFIX) ? readHeadFile(ctx.spec.dir) : await hostedHead(ctx, ref)
  if (head === null) return {head: null, tids: []}
  verifyStore(ctx, head)
  return {head, tids: transactionIds(ctx, head)}
}

async function converge(ctx: Ctx): Promise<Record<string, unknown>> {
  const refs: Record<string, unknown> = {}
  for (const ref of ctx.spec.refs) refs[ref] = await convergeRef(ctx, ref)
  return refs
}

function stateFile(ctx: Ctx): string {
  return join(ctx.spec.dir, '.git', 'rig-state.json')
}

function readStringList(raw: unknown, key: string): string[] {
  return (isRecord(raw) ? asStringArray(raw[key]) : null) ?? []
}

function loadPushed(ctx: Ctx): void {
  const file = stateFile(ctx)
  if (!existsSync(file)) return
  readStringList(parseJson(readFileSync(file, 'utf8')), 'pushed').forEach((name) => ctx.pushed.add(name))
}

function savePushed(ctx: Ctx): void {
  writeAtomic(stateFile(ctx), JSON.stringify({pushed: [...ctx.pushed]}))
}

async function transition(ctx: Ctx, ref: string, tx: string): Promise<void> {
  if (ref.startsWith(BRANCH_PREFIX)) await branchTransition(ctx, ref, tx)
  else await proposalTransition(ctx, ref, tx)
}

async function runPlan(ctx: Ctx): Promise<void> {
  for (const [index, ref] of ctx.spec.plan.entries()) {
    await transition(ctx, ref, `${ctx.spec.id}.${ctx.spec.cycle}.${index}`)
    savePushed(ctx)
  }
}

async function runConverge(ctx: Ctx): Promise<void> {
  const refs = await converge(ctx)
  savePushed(ctx)
  const report = `${JSON.stringify({id: ctx.spec.id, refs, fsck: ctx.fsckErrors})}\n`
  await new Promise<void>((resolve) => process.stdout.write(report, () => resolve()))
}

function makeCtx(spec: Spec): Ctx {
  return {
    spec,
    endpoint: {base: spec.base, project: spec.project, client: spec.id, timeoutMs: spec.timeoutMs},
    deadline: Date.now() + spec.deadlineMs,
    bodies: new Map(),
    pushed: new Set(),
    fsckErrors: [],
    seq: 0,
  }
}

async function main(argv: string[]): Promise<void> {
  const specFile = argv[2]
  if (specFile === undefined) throw new Error('fatal:usage: client.ts <spec.json>')
  const ctx = makeCtx(parseSpec(specFile))
  recoverCheckout(ctx.spec.dir)
  loadPushed(ctx)
  await (ctx.spec.mode === 'cycle' ? runPlan(ctx) : runConverge(ctx))
}

const EXIT_CODES: [string, number][] = [
  ['deadline:', 4],
  ['corrupt:', 5],
  ['rejected:', 6],
]

function exitCodeFor(error: unknown): number {
  const message = errorText(error)
  return EXIT_CODES.find(([prefix]) => message.startsWith(prefix))?.[1] ?? 1
}

main(process.argv).then(
  () => process.exit(0),
  (error: unknown) => {
    process.stderr.write(`${errorText(error)}\n`)
    process.exit(exitCodeFor(error))
  },
)
