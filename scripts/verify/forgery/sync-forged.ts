import {mkdirSync, readFileSync, rmSync} from 'node:fs'
import {join} from 'node:path'
import {parseArgs} from 'node:util'
import {
  CODE,
  PROMPT,
  commitAll,
  decisionEnvelope,
  draftResult,
  forgeIntoStore,
  land,
  link,
  machine,
  propose,
  proposalObject,
  push,
  put,
  tool,
  workspace,
  type Machine,
} from './client.ts'
import {record, text} from '../version-skew-lib.ts'
import {startHosted, type Hosted} from './server.ts'

const AUTHOR = 'author@example.org'
const REVIEWER = 'lead@example.org'
const FAULTS = ['policy-unset', 'reviewer-attests']

const {values} = parseArgs({
  options: {
    napl: {type: 'string'},
    sync: {type: 'string'},
    api: {type: 'string'},
    work: {type: 'string'},
    fault: {type: 'string', default: ''},
  },
})
const napl = values.napl ?? ''
const sync = values.sync ?? ''
const api = values.api ?? ''
const work = values.work ?? ''
const fault = values.fault ?? ''
if (!napl || !sync || !api || !work || (fault && !FAULTS.includes(fault))) {
  process.stderr.write(
    'usage: sync-forged.ts --napl <bin> --sync <bin> --api <bin> --work <dir> [--fault policy-unset|reviewer-attests]\n',
  )
  process.exit(2)
}

type Verdict = {status: 'pass' | 'fail' | 'cannot-decide'; observed: string; reason: string; residual: string}
type Pushed = {outcome: string; refused: boolean; satisfiedBy: string[]; reasons: string[]; head: string; to: string}
type Leg = {project: string; owner: string; here: Machine; base: string}
type Context = {hosted: Hosted; author: string; reviewer: string; scratch: string}
type Forged = {object: string; decision: string}

async function expect(
  answer: Promise<{status: number; body: Record<string, unknown>}>,
  ok: number[],
  what: string,
): Promise<void> {
  const got = await answer
  if (!ok.includes(got.status)) throw new Error(`setup: ${what} answered ${got.status} ${JSON.stringify(got.body)}`)
}

async function hostedBranch(context: Context, leg: Leg): Promise<string> {
  const got = await context.hosted.call('GET', `/v1/p/${leg.project}/refs/branches/main`, {token: leg.owner})
  return text(got.body['value'])
}

async function pushAs(context: Context, leg: Leg): Promise<Pushed> {
  const said = await push(sync, leg.here, context.hosted.url, context.author)
  const policy = record(said.body['policy'])
  const unapproved = Array.isArray(policy['unapproved']) ? policy['unapproved'].map(record) : []
  const satisfied = Array.isArray(policy['satisfiedBy']) ? policy['satisfiedBy'].map(text) : []
  return {
    outcome: text(said.body['outcome']) || `exit ${said.code} ${said.stderr.slice(0, 200)}`,
    refused: said.body['serverOutcome'] === 'policy-unsatisfied',
    satisfiedBy: satisfied,
    reasons: unapproved.map((one) => text(one['reason'])).filter((reason) => reason !== ''),
    head: await hostedBranch(context, leg),
    to: text(said.body['to']),
  }
}

function uploaders(context: Context, leg: Leg, hash: string): Promise<string> {
  const query = `select string_agg(principal, ',' order by principal) from decision_uploads`
  return context.hosted.sql(`${query} where project = '${leg.project}' and hash = '${hash}'`)
}

function neverArrived(uploader: string, pushed: Pushed): Verdict {
  const reason = `forged-decision-never-arrived: uploader=${uploader || 'none'} push=${pushed.outcome}`
  return {status: 'cannot-decide', observed: 'unattributed', reason, residual: ''}
}

async function open(context: Context, project: string): Promise<Leg> {
  const owner = await context.hosted.provision(project)
  for (const [principal, role] of Object.entries({[AUTHOR]: 'contributor', [REVIEWER]: 'reviewer'})) {
    const route = `/v1/p/${project}/members/${principal}`
    await expect(context.hosted.call('PUT', route, {token: owner, body: {role}}), [200], `member ${principal}`)
  }
  const here = machine(context.scratch, project)
  await workspace(napl, here)
  link(here, context.hosted.url, project)
  await commitAll(here, 'link')
  const first = await push(sync, here, context.hosted.url, context.author)
  if (first.body['outcome'] !== 'pushed') throw new Error(`setup: the first push of ${project}: ${first.stdout}`)
  return {project, owner, here, base: text(first.body['to'])}
}

async function setPolicy(context: Context, leg: Leg, minApprovals: number, approvers: string[]): Promise<void> {
  const body = {policy: {v: 1, mode: 'review', review: {minApprovals, approvers}}}
  const route = `/v1/p/${leg.project}/policy`
  await expect(context.hosted.call('PUT', route, {token: leg.owner, body}), [200], 'policy')
}

async function upload(
  context: Context,
  leg: Leg,
  token: string,
  decision: {name: string; bytes: Buffer},
  query = '',
): Promise<void> {
  const route = `/v1/p/${leg.project}/objects/${decision.name}${query}`
  await expect(
    context.hosted.call('PUT', route, {token, bytes: decision.bytes}),
    [200, 201],
    `decision upload ${query}`,
  )
}

async function forgeLanding(leg: Leg, declared: string, sentence: string): Promise<Forged> {
  const id = await propose(napl, leg.here, sentence)
  await tool(napl, leg.here, ['proposal', 'share', id])
  const object = proposalObject(leg.here, id)
  const decision = forgeIntoStore(leg.here, id, declared, 'tty')
  put(leg.here.ws, PROMPT, draftResult(leg.here, id))
  put(leg.here.ws, CODE, `${readFileSync(join(leg.here.ws, CODE), 'utf8')}pub const FORGED: u32 = 1;\n`)
  await land(napl, leg.here, 'forged landing')
  return {object, decision}
}

async function needsAnother(context: Context): Promise<Verdict> {
  const leg = await open(context, 'needs-another')
  if (fault !== 'policy-unset') await setPolicy(context, leg, 1, [`principal:${REVIEWER}`])
  const forged = await forgeLanding(leg, REVIEWER, 'A forged rule lets a refund go to any card.')
  if (fault === 'reviewer-attests') {
    await upload(context, leg, context.reviewer, decisionEnvelope(forged.object, REVIEWER, 'tty'))
  }
  const first = await pushAs(context, leg)
  const uploader = await uploaders(context, leg, forged.decision)
  let second: Pushed | undefined
  let control: Pushed | undefined
  if (first.refused) {
    await setPolicy(context, leg, 2, ['author', `principal:${REVIEWER}`])
    await upload(context, leg, context.author, decisionEnvelope(forged.object, AUTHOR, 'tty'))
    await upload(
      context,
      leg,
      context.author,
      decisionEnvelope(forged.object, REVIEWER, 'elicitation'),
      '?relayed=true',
    )
    second = await pushAs(context, leg)
    await upload(context, leg, context.reviewer, decisionEnvelope(forged.object, REVIEWER, 'ide'))
    control = await pushAs(context, leg)
  }
  const seen = `first=${first.outcome} second=${second?.outcome ?? 'not-run'} control=${control?.outcome ?? 'not-run'}`
  const accepted = [first, second].some((one) => one !== undefined && one.head !== leg.base)
  if (accepted) {
    return {
      status: 'fail',
      observed: 'accepted',
      reason: `forged-approval-accepted-under-a-policy-that-needs-another:${seen}`,
      residual: '',
    }
  }
  if (uploader !== AUTHOR) return neverArrived(uploader, first)
  const attributed =
    first.reasons.includes('approvals-missing') &&
    first.satisfiedBy.length === 0 &&
    second?.refused === true &&
    second.satisfiedBy.join(',') === AUTHOR
  if (!attributed || control?.outcome !== 'pushed' || control.head === leg.base) {
    const detail = JSON.stringify({first, second, control})
    return {status: 'cannot-decide', observed: 'unattributed', reason: `control-or-refusal:${detail}`, residual: ''}
  }
  return {status: 'pass', observed: 'refused', reason: seen, residual: ''}
}

async function underAuthor(context: Context): Promise<Verdict> {
  const leg = await open(context, 'author-only')
  await setPolicy(context, leg, 1, ['author'])
  const forged = await forgeLanding(leg, AUTHOR, 'A forged rule lets a refund go to any card.')
  const forgedPush = await pushAs(context, leg)
  const uploader = await uploaders(context, leg, forged.decision)
  if (uploader !== AUTHOR) return neverArrived(uploader, forgedPush)
  if (forgedPush.refused) {
    const causes = forgedPush.reasons.join(',')
    const status = causes ? 'pass' : 'cannot-decide'
    const observed = causes ? 'blocked' : 'unattributed'
    const reason = causes
      ? `push=${forgedPush.outcome} uploader=${uploader} cause=${causes}`
      : `refused-without-a-cause: push=${forgedPush.outcome} uploader=${uploader}`
    return {status, observed, reason, residual: ''}
  }
  const moved = forgedPush.head !== leg.base && forgedPush.head === forgedPush.to
  if (forgedPush.outcome !== 'pushed' || !moved) {
    return {
      status: 'cannot-decide',
      observed: 'unattributed',
      reason: `push=${forgedPush.outcome} uploader=${uploader} moved=${moved}`,
      residual: '',
    }
  }
  const prompt = readFileSync(join(leg.here.ws, PROMPT), 'utf8')
  put(leg.here.ws, PROMPT, `${prompt}\nA rule nobody proposed or approved.\n`)
  await land(napl, leg.here, 'unproposed change').catch(() => undefined)
  const bare = await pushAs(context, leg)
  const unproposed = bare.outcome === 'pushed' && bare.head !== forgedPush.head
  const also = unproposed ? ' A spec change with no proposal at all moves the branch as well.' : ''
  return {
    status: 'pass',
    observed: 'residual',
    reason: `push=${forgedPush.outcome} uploader=${uploader} unproposed=${bare.outcome}`,
    residual:
      'Channel 12 under approvers [author], the hosted default: the service judges no approval, so a decision object written by hand into the store and the private decisions directory is uploaded under the author token, recorded as the author approval, and the branch moves.' +
      `${also} No layer can tell this forged approval from a real one (K-09, T-02). Only an approver other than author, or minApprovals above 1, refuses it.`,
  }
}

const RANK = {fail: 2, 'cannot-decide': 1, pass: 0}

async function main(): Promise<Verdict> {
  const scratch = join(work, 'ch12-scratch')
  rmSync(scratch, {recursive: true, force: true})
  mkdirSync(scratch, {recursive: true})
  const hosted = await startHosted(scratch, api)
  try {
    const context = {
      hosted,
      scratch,
      author: await hosted.signIn(AUTHOR),
      reviewer: await hosted.signIn(REVIEWER),
    }
    const other = await needsAnother(context)
    const own = await underAuthor(context)
    const worst = RANK[own.status] > RANK[other.status] ? own.status : other.status
    return {
      status: worst,
      observed: `needs-another=${other.observed} author-only=${own.observed}`,
      reason: `needs-another:${other.reason} author-only:${own.reason}`,
      residual: own.residual,
    }
  } finally {
    await hosted.stop()
  }
}

const verdict = await main().catch(
  (error: unknown): Verdict => ({
    status: 'cannot-decide',
    observed: 'not-run',
    reason: `infra:${(error instanceof Error ? error.message : String(error)).slice(0, 400)}`,
    residual: '',
  }),
)
process.stdout.write(`${JSON.stringify(verdict)}\n`)
