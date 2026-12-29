import {createHash} from 'node:crypto'
import {
  appendFileSync,
  chmodSync,
  copyFileSync,
  cpSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import {tmpdir} from 'node:os'
import {delimiter, dirname, join} from 'node:path'
import {fileURLToPath} from 'node:url'

import {PLATFORM, RELEASE_TAG} from './ci-action-e2e-standins.ts'
import {
  fieldsOf,
  isFields,
  jobsFor,
  killAll,
  listOf,
  must,
  readYaml,
  run,
  runJob,
  textOf,
  type Event,
  type Fields,
  type JobResult,
  type Runner,
} from './ci-action-e2e-workflow.ts'

type Verdict = 'pass' | 'fail' | 'cannot-decide'
type Status = Verdict
type Variant = {
  label: string
  actionDir: string
  workflow: Fields
  action: Fields
}
type Case = {name: string; problems: string[]; infra: string}
type World = {
  name: string
  dir: string
  ws: string
  remote: string
  variant: Variant
  problems: string[]
  seen: Fields
}
type Scene = {name: string; policy?: string; body: (world: World) => Promise<void>}

const SELF_DIR = dirname(fileURLToPath(import.meta.url))
const ROOT = dirname(dirname(SELF_DIR))
const PARALLEL = 4
const ZEROS_40 = '0'.repeat(40)
const ZEROS_64 = '0'.repeat(64)
const NAPL = process.argv[2] ?? ''
const SCHEMAS = fieldsOf(JSON.parse(readFileSync(join(SELF_DIR, 'ci-action-e2e-schemas.json'), 'utf8')))
const SNAPSHOT = join(SELF_DIR, 'ci-action-e2e-comment.txt')
const MARKER = '<!-- napl:intent-diff -->'
const BRANCH_MARKER = '<!-- napl:update-branch -->'
const PUSH_SECRET = 'push-secret'
const NOT_COVERED = [
  'GitHub only: a push with the default workflow token starts no workflow run, and with the App or fine-grained token the required checks start on the bot commit (E-11)',
  'act and a sandbox GitHub repository; actions/checkout, the runner and GitHub expressions are emulated for what the two files use',
  'a spec change that a person approved passing spec-sync: approving needs napl review at a terminal (crates/napl/tests/ci_action.rs holds it)',
  'the neutral conclusion: a workflow job cannot end neutral, and napl answers success or warning',
  'the judge is a stand-in, never a model',
  'the compare-and-swap of the landing job: napl-sync is a stand-in and there is no hosted server',
]

const PRICING =
  '---\nmodule: pricing\nkind: spec\n---\n# Pricing\n\n## Shipping {#shipping}\n\nShipping is free from 10000 cents.\n\nParcels leave on weekdays.\n'
const RETURNS = '---\nmodule: returns\nkind: spec\n---\n# Returns\n\nReturns are accepted within 30 days.\n'
const REFUNDS =
  '---\nmodule: refunds\nkind: anchored\ncovers: ["app/**"]\n---\n# Refunds\n\nA refund is issued within one day.\n\nAn audit line is written for a refund.\n'
const CODE = 'def refund(total):\n    checked = total\n    return checked\n\n\ndef audit(total):\n    print(total)\n'
const PRICING_PATH = 'crates/pricing/pricing.napl'
const RETURNS_PATH = 'crates/returns/returns.napl'
const CODE_PATH = 'app/refunds.py'

const scratch = mkdtempSync(join(tmpdir(), 'napl-ci-e2e-'))
const release = join(scratch, 'release')
const bin = join(scratch, 'bin')

const expect = (world: World, condition: boolean, problem: string): void => {
  if (!condition) world.problems.push(problem)
}

const cleanEnv = (dir: string, path: string): Record<string, string> => ({
  PATH: path,
  HOME: join(dir, 'home'),
  LANG: 'C.UTF-8',
  LC_ALL: 'C.UTF-8',
  TMPDIR: join(dir, 'tmp'),
  XDG_DATA_HOME: join(dir, 'home/data'),
  XDG_CONFIG_HOME: join(dir, 'home/config'),
  GIT_CONFIG_NOSYSTEM: '1',
  GIT_CONFIG_GLOBAL: '/dev/null',
})

const hostPath = (process.env.PATH ?? '').split(delimiter)

const authorEnv = (dir: string): Record<string, string> => ({
  ...cleanEnv(dir, [dirname(NAPL), ...hostPath].join(delimiter)),
  GIT_AUTHOR_NAME: 'author',
  GIT_AUTHOR_EMAIL: 'author@example.invalid',
  GIT_COMMITTER_NAME: 'author',
  GIT_COMMITTER_EMAIL: 'author@example.invalid',
})

const write = (path: string, text: string): void => {
  mkdirSync(dirname(path), {recursive: true})
  writeFileSync(path, text)
}

const read = (path: string): string => (existsSync(path) ? readFileSync(path, 'utf8') : '')

const git = (world: World, ...args: string[]): Promise<string> =>
  must('git', args, {cwd: world.ws, env: authorEnv(world.dir)})

const napl = (world: World, args: string[], input = ''): Promise<string> =>
  must(NAPL, args, {cwd: world.ws, env: authorEnv(world.dir), input})

const commit = async (world: World, message: string): Promise<string> => {
  await git(world, 'add', '-A')
  await git(world, 'commit', '--quiet', '-m', message)
  return git(world, 'rev-parse', 'HEAD')
}

const land = async (world: World, module: string, extra: string[] = []): Promise<void> => {
  await napl(world, ['add', '--module', module, ...extra])
  await napl(world, ['commit'])
}

const amend = async (world: World, path: string, module: string, from: string, to: string): Promise<void> => {
  write(join(world.ws, path), read(join(world.ws, path)).replace(from, to))
  await land(world, module)
}

const push = async (world: World, ref: string): Promise<void> => {
  await git(world, 'push', '--quiet', 'origin', ref)
}

const tip = (world: World, ref: string): Promise<string> =>
  must('git', ['rev-parse', ref], {cwd: world.remote, env: authorEnv(world.dir)})

const buildTemplate = async (name: string, policy: string | undefined): Promise<string> => {
  const dir = join(scratch, `template-${name}`)
  const world: World = {
    name,
    dir,
    ws: join(dir, 'ws'),
    remote: join(dir, 'remote.git'),
    variant: plain,
    problems: [],
    seen: {},
  }
  mkdirSync(join(dir, 'tmp'), {recursive: true})
  mkdirSync(world.ws)
  await git(world, 'init', '--quiet', '-b', 'main')
  await napl(world, ['init'])
  write(join(world.ws, PRICING_PATH), PRICING)
  write(join(world.ws, RETURNS_PATH), RETURNS)
  write(join(world.ws, 'crates/refunds/refunds.napl'), REFUNDS)
  write(join(world.ws, CODE_PATH), CODE)
  write(join(world.ws, 'notes.txt'), 'notes\n')
  if (policy !== undefined) write(join(world.ws, '.napl/policy.json'), `${policy}\n`)
  const claims = join(dir, 'claims.json')
  write(
    claims,
    JSON.stringify([
      {sentence: {promptLines: [8, 8]}, path: CODE_PATH, lines: [1, 3]},
      {sentence: {promptLines: [10, 10]}, path: CODE_PATH, lines: [6, 7]},
    ]),
  )
  await land(world, 'pricing')
  await land(world, 'returns')
  await land(world, 'refunds', ['--attribution', claims])
  await commit(world, 'base')
  return world.ws
}

const templates = new Map<string, Promise<string>>()

const template = (policy: string | undefined): Promise<string> => {
  const key = policy ?? ''
  const held = templates.get(key) ?? buildTemplate(String(templates.size), policy)
  templates.set(key, held)
  return held
}

const worldOf = async (scene: Scene, variant: Variant): Promise<World> => {
  const dir = join(scratch, `${variant.label}-${scene.name}`)
  const world: World = {
    name: scene.name,
    dir,
    ws: join(dir, 'ws'),
    remote: join(dir, 'remote.git'),
    variant,
    problems: [],
    seen: {},
  }
  mkdirSync(join(dir, 'tmp'), {recursive: true})
  mkdirSync(join(dir, 'standins'))
  cpSync(await template(scene.policy), world.ws, {recursive: true})
  await must('git', ['init', '--quiet', '--bare', '-b', 'main', 'remote.git'], {cwd: dir, env: authorEnv(dir)})
  await git(world, 'remote', 'add', 'origin', `file://${world.remote}`)
  await push(world, 'main')
  write(join(dir, 'standins/github.json'), JSON.stringify({comments: [], pulls: []}))
  write(join(dir, 'standins/tokens'), '')
  cpSync(release, join(dir, 'standins/release'), {recursive: true})
  return world
}

const standins = (world: World, file: string): string => read(join(world.dir, 'standins', file))

const comments = (world: World): Fields[] =>
  listOf(fieldsOf(JSON.parse(standins(world, 'github.json'))).comments).map(fieldsOf)

const setPulls = (world: World, pulls: {number: number; ref: string; repo?: string}[]): void => {
  const state = fieldsOf(JSON.parse(standins(world, 'github.json')))
  const listed = pulls.map((pull) => ({
    number: pull.number,
    base: {ref: 'main'},
    head: {ref: pull.ref, repo: {full_name: pull.repo ?? 'o/r'}},
  }))
  write(join(world.dir, 'standins/github.json'), JSON.stringify({...state, pulls: listed}))
}

const runnerOf = (world: World, options: {vars?: Fields; secrets?: Fields; inputs?: Fields} = {}): Runner => ({
  actionDir: world.variant.actionDir,
  workflow: world.variant.workflow,
  action: world.variant.action,
  remote: world.remote,
  dir: join(world.dir, 'jobs'),
  env: {
    ...cleanEnv(world.dir, [bin, ...hostPath].join(delimiter)),
    STANDIN_DIR: join(world.dir, 'standins'),
  },
  vars: options.vars ?? {},
  secrets: {ANTHROPIC_API_KEY: 'the-team-key', NAPL_PUSH_TOKEN: PUSH_SECRET, ...options.secrets},
  inputs: options.inputs,
})

const pullRequest = (base: string, head: string, repo = 'o/r'): Event => ({
  name: 'pull_request',
  sha: head,
  ref: 'refs/pull/7/merge',
  payload: {
    pull_request: {number: 7, base: {sha: base, ref: 'main'}, head: {sha: head, repo: {full_name: repo}}},
    repository: {default_branch: 'main'},
  },
})

const pushed = (before: string, after: string): Event => ({
  name: 'push',
  sha: after,
  ref: 'refs/heads/main',
  payload: {before, after, repository: {default_branch: 'main'}},
})

const reportOf = (job: JobResult): Fields => {
  const lines = job.steps.flatMap((step) => step.stdout.split('\n'))
  const found = lines.find((line) => line.startsWith('{'))
  if (found === undefined) return {}
  const parsed: unknown = JSON.parse(found)
  return fieldsOf(parsed)
}

const typeOf = (value: unknown): string => {
  if (value === null) return 'null'
  if (Array.isArray(value)) return 'array'
  return Number.isInteger(value) ? 'integer' : typeof value
}

const mismatches = (schema: Fields, value: unknown, at: string): string[] => {
  if (schema.const !== undefined && value !== schema.const) return [`${at} is not ${JSON.stringify(schema.const)}`]
  if (schema.enum !== undefined && !listOf(schema.enum).includes(value)) return [`${at} is not in the enum`]
  const types = typeof schema.type === 'string' ? [schema.type] : listOf(schema.type).map(textOf)
  if (types.length > 0 && !types.includes(typeOf(value))) return [`${at} is ${typeOf(value)}`]
  if (Array.isArray(value))
    return schema.items === undefined
      ? []
      : value.flatMap((item, index) => mismatches(fieldsOf(schema.items), item, `${at}[${index}]`))
  if (!isFields(value)) return []
  const properties = fieldsOf(schema.properties)
  const missing = listOf(schema.required)
    .map(textOf)
    .filter((key) => !(key in value))
    .map((key) => `${at} lacks ${key}`)
  const members = Object.entries(value).flatMap(([key, member]) => {
    if (key in properties) return mismatches(fieldsOf(properties[key]), member, `${at}.${key}`)
    return schema.additionalProperties === false ? [`${at}.${key} is not in the schema`] : []
  })
  return [...missing, ...members]
}

const tail = (text: string): string => text.trim().split('\n').slice(-6).join(' | ').slice(-600)

const job = async (
  world: World,
  event: Event,
  name: string,
  label: string,
  options: {vars?: Fields; secrets?: Fields; inputs?: Fields} = {},
): Promise<JobResult> => runJob(runnerOf(world, options), event, name, label)

const checked = (world: World, result: JobResult, name: string, want: JobResult['conclusion']): void =>
  expect(world, result.conclusion === want, `${name} ended ${result.conclusion}, not ${want}: ${tail(result.log)}`)

const conforms = (world: World, result: JobResult, name: string): Fields => {
  const report = reportOf(result)
  const found = mismatches(fieldsOf(SCHEMAS[name]), report, name)
  expect(world, found.length === 0, `the ${name} report does not match its schema: ${found.slice(0, 4).join('; ')}`)
  return report
}

const codesOf = (report: Fields): string[] =>
  listOf(report.findings).map((finding) => `${textOf(fieldsOf(finding).code)}:${textOf(fieldsOf(finding).level)}`)

const specSync = async (world: World, base: string, head: string, label: string) => {
  const result = await job(world, pullRequest(base, head), 'spec-sync', label)
  return {result, report: conforms(world, result, 'spec-sync')}
}

const blocked = (world: World, checks: {result: JobResult; report: Fields}, codes: string[], what: string): void => {
  checked(world, checks.result, `spec-sync on ${what}`, 'failure')
  const found = codesOf(checks.report)
  for (const code of codes)
    expect(world, found.includes(`${code}:fail`), `spec-sync on ${what} lacks ${code}:fail, found ${found.join(' ')}`)
  expect(
    world,
    codes.every((code) => checks.result.log.includes(`::error::napl spec sync: ${code}`)),
    `spec-sync on ${what} annotates no error for ${codes.join(' ')}`,
  )
}

const branch = async (world: World, name: string): Promise<string> => {
  const base = await git(world, 'rev-parse', 'HEAD')
  await git(world, 'switch', '--quiet', '-c', name)
  return base
}

const triggers = async (world: World): Promise<void> => {
  const sorted = (event: Event) => jobsFor(world.variant.workflow, event).toSorted().join(' ')
  const onPull = sorted(pullRequest(ZEROS_40, ZEROS_40))
  const onPush = sorted(pushed(ZEROS_40, ZEROS_40))
  expect(world, onPull === 'drift intent-diff spec-sync', `a pull request runs: ${onPull}`)
  expect(world, onPush === 'land update-branch', `a push to main runs: ${onPush}`)
}

const intentComment = async (world: World): Promise<void> => {
  const base = await branch(world, 'feature')
  await amend(world, PRICING_PATH, 'pricing', 'from 10000 cents', 'from 7500 cents')
  await amend(world, RETURNS_PATH, 'returns', 'within 30 days.\n', 'within 30 days.\n\nA refund names the order.\n')
  write(join(world.ws, CODE_PATH), `${CODE}\n\ndef extra(total):\n    return total + 1\n`)
  write(join(world.ws, 'notes.txt'), 'other notes\n')
  const head = await commit(world, 'feature')
  await push(world, 'feature')
  const first = await job(world, pullRequest(base, head), 'intent-diff', 'first')
  checked(world, first, 'intent-diff', 'success')
  const report = conforms(world, first, 'intent-diff')
  const written = read(first.outputs.report ?? '')
  expect(world, written.trim() === JSON.stringify(report), 'the report output of the action does not name the report')
  const [comment] = comments(world)
  const body = textOf(comment?.body)
  expect(world, body.startsWith(MARKER), `no intent diff comment was posted: ${tail(first.log)}`)
  if (body !== read(SNAPSHOT)) process.stderr.write(`--- the comment posted\n${body}\n---\n`)
  expect(world, body === read(SNAPSHOT), 'the comment differs from ci-action-e2e-comment.txt')
  expect(world, first.summary.includes(MARKER), 'the job summary lacks the intent diff')
  await amend(world, PRICING_PATH, 'pricing', 'on weekdays', 'on Mondays')
  const later = await commit(world, 'more')
  await push(world, 'feature')
  const second = await job(world, pullRequest(base, later), 'intent-diff', 'second')
  checked(world, second, 'intent-diff again', 'success')
  const kept = comments(world)
  expect(world, kept.length === 1, `${kept.length} comments after two runs, not one`)
  expect(world, textOf(kept[0]?.body).includes('on Mondays'), 'the one comment was not brought up to date')
}

const driftWarning = async (world: World): Promise<void> => {
  const base = await branch(world, 'feature')
  write(
    join(world.ws, CODE_PATH),
    `${CODE.replace('checked = total\n', 'checked = total - 0\n')}\n\ndef extra(total):\n    return total\n`,
  )
  const head = await commit(world, 'code')
  await push(world, 'feature')
  const result = await job(world, pullRequest(base, head), 'drift', 'off')
  checked(world, result, 'drift with drift in the pull request', 'success')
  const report = conforms(world, result, 'drift')
  world.seen.conclusion = report.conclusion
  expect(
    world,
    report.conclusion === 'warning' || report.conclusion === 'neutral',
    `drift concluded ${textOf(report.conclusion)}, not warning or neutral`,
  )
  expect(world, result.log.includes('::warning file='), 'drift annotates no warning on a file')
  expect(world, report.judge === 'off', `without the judge the report says judge: ${JSON.stringify(report.judge)}`)
  expect(world, listOf(report.verdicts).length === 0, 'without the judge the report holds verdicts')
  expect(world, result.summary.includes('judge: off'), 'the summary does not say the judge is off')
  const judged = result.steps.find((step) => step.name === 'Judge semantic drift')
  expect(world, judged?.outcome === 'skipped', `the judge step ran without NAPL_JUDGE: ${judged?.outcome}`)
  expect(world, standins(world, 'agent-calls') === '', 'an agent was called without NAPL_JUDGE')
}

const driftJudge = async (world: World): Promise<void> => {
  const base = await branch(world, 'feature')
  write(join(world.ws, CODE_PATH), CODE.replace('checked = total\n', 'checked = total - 0\n'))
  const head = await commit(world, 'code')
  await push(world, 'feature')
  const vars = {NAPL_JUDGE: 'true'}
  const fork = await job(world, pullRequest(base, head, 'fork/r'), 'drift', 'fork', {vars})
  checked(world, fork, 'drift of a fork', 'success')
  expect(world, standins(world, 'agent-calls') === '', 'the judge ran for a fork and was given the model key')
  const result = await job(world, pullRequest(base, head), 'drift', 'on', {vars})
  checked(world, result, 'drift with the judge', 'success')
  const step = result.steps.find((entry) => entry.name === 'Judge semantic drift')
  expect(world, step?.outcome === 'success', `the judge step ${step?.outcome}: ${tail(step?.log ?? '')}`)
  expect(world, standins(world, 'verdicts').trim() !== '', 'no verdict was recorded')
  const report = conforms(world, result, 'drift')
  const judge = fieldsOf(report.judge)
  expect(world, Number(judge.stand) >= 1, `no verdict stands: ${JSON.stringify(report.judge)}`)
  expect(
    world,
    Number(judge.wait) >= 1,
    `a deviating verdict does not wait for a person: ${JSON.stringify(report.judge)}`,
  )
  expect(world, listOf(report.verdicts).length >= 1, 'the verdict that waits is not listed')
  expect(world, result.summary.includes(`judge: ${String(judge.stand)} stand`), 'the summary does not count the judge')
  const store = (args: string[]) => must('git', args, {cwd: result.checkout, env: authorEnv(world.dir)})
  const changed = await store([
    'status',
    '--porcelain',
    '--',
    '.napl/store/HEAD',
    '.napl/proposals',
    '.napl/policy.json',
  ])
  expect(world, changed === '', `the judge decided something: ${changed}`)
}

const undecided = async (world: World): Promise<void> => {
  const base = await branch(world, 'feature')
  write(join(world.ws, 'notes.txt'), 'other notes\n')
  const code = await commit(world, 'no spec change')
  await push(world, 'feature')
  const clean = await specSync(world, base, code, 'clean')
  checked(world, clean.result, 'spec-sync on a pull request that changes no spec', 'success')
  expect(world, listOf(clean.report.findings).length === 0, 'a pull request with no spec change has findings')
  await amend(world, PRICING_PATH, 'pricing', 'from 10000 cents', 'from 7500 cents')
  const head = await commit(world, 'undecided')
  await push(world, 'feature')
  blocked(world, await specSync(world, base, head, 'undecided'), ['transition-undecided'], 'an undecided transition')
}

const sharedProposal = async (world: World): Promise<string> => {
  const payload = JSON.stringify({session_id: 's1', prompt_id: 't1', cwd: world.ws, prompt: 'gift wrap is free'})
  const hooked = await napl(world, ['hook', 'claude-code', 'prompt'], payload)
  const event = /this prompt is event ([0-9A-HJKMNP-TV-Z]{26})/.exec(hooked)?.[1] ?? ''
  const messages = [
    {
      jsonrpc: '2.0',
      id: 1,
      method: 'initialize',
      params: {protocolVersion: '2025-06-18', capabilities: {}, clientInfo: {name: 'rig', version: '0'}},
    },
    {jsonrpc: '2.0', method: 'notifications/initialized'},
    {
      jsonrpc: '2.0',
      id: 2,
      method: 'tools/call',
      params: {
        name: 'napl_propose',
        arguments: {
          promptEventIds: [event],
          disposition: 'amended',
          module: 'pricing',
          ops: [{op: 'add-sentence', section: 'shipping', text: 'Gift wrap is free.'}],
        },
      },
    },
  ]
  const replies = await napl(world, ['mcp'], messages.map((message) => `${JSON.stringify(message)}\n`).join(''))
  const id = /"proposalId":"(p-[0-9a-f]+)"/.exec(replies)?.[1]
  if (id === undefined) throw new Error(`no proposal was made: ${tail(replies)}`)
  await napl(world, ['proposal', 'share', id])
  return id
}

const pendingProposals = async (world: World): Promise<void> => {
  const base = await branch(world, 'feature')
  await sharedProposal(world)
  const head = await commit(world, 'shared draft')
  await push(world, 'feature')
  blocked(world, await specSync(world, base, head, 'pending'), ['pending-proposals'], 'a shared proposal that waits')
}

const pendingWarns = async (world: World): Promise<void> => {
  const base = await branch(world, 'feature')
  await sharedProposal(world)
  const head = await commit(world, 'shared draft')
  await push(world, 'feature')
  const {result, report} = await specSync(world, base, head, 'warn')
  checked(world, result, 'spec-sync where the base policy sets ci.pendingProposals to warn', 'success')
  expect(world, codesOf(report).includes('pending-proposals:warn'), `no warning: ${codesOf(report).join(' ')}`)
}

const policyChange = async (world: World): Promise<void> => {
  const base = await branch(world, 'feature')
  write(join(world.ws, '.napl/policy.json'), '{"v":1,"mode":"auto"}\n')
  const head = await commit(world, 'policy')
  await push(world, 'feature')
  blocked(world, await specSync(world, base, head, 'policy'), ['policy-changed-undecided'], 'a policy.json change')
}

const fsckFailure = async (world: World): Promise<void> => {
  const base = await branch(world, 'feature')
  write(join(world.ws, `.napl/store/objects/ab/${'c'.repeat(62)}`), 'not an object\n')
  const head = await commit(world, 'damaged')
  await push(world, 'feature')
  blocked(world, await specSync(world, base, head, 'fsck'), ['fsck-failed'], 'a store that fails napl fsck')
}

const relaxedHead = async (world: World): Promise<void> => {
  const base = await branch(world, 'feature')
  write(join(world.ws, '.napl/policy.json'), '{"v":1,"mode":"auto","ci":{"pendingProposals":{"proposed":"warn"}}}\n')
  await amend(world, PRICING_PATH, 'pricing', 'from 10000 cents', 'from 7500 cents')
  await sharedProposal(world)
  const head = await commit(world, 'relaxed policy and an undecided transition')
  await push(world, 'feature')
  const checks = await specSync(world, base, head, 'r084')
  blocked(
    world,
    checks,
    ['transition-undecided', 'policy-changed-undecided', 'pending-proposals'],
    'R-08.4, a relaxed head policy',
  )
  const policy = fieldsOf(checks.report.policy)
  expect(world, policy.source === 'base-commit', `the policy came from ${textOf(policy.source)}`)
  expect(world, fieldsOf(policy.effective).mode === 'review', 'the mode of the head policy was applied')
}

const envelope = (kind: string, value: Fields): {name: string; bytes: string} => {
  const payload = `${JSON.stringify(value)}\n`
  const bytes = `napl-store ${kind} v1 ${Buffer.byteLength(payload)}\n${payload}`
  return {name: createHash('sha256').update(bytes).digest('hex'), bytes}
}

const plant = (world: World, kind: string, value: Fields): string => {
  const made = envelope(kind, value)
  write(join(world.ws, '.napl/store/objects', made.name.slice(0, 2), made.name.slice(2)), made.bytes)
  return made.name
}

const contractRegression = async (world: World): Promise<void> => {
  const base = await branch(world, 'feature')
  const head = read(join(world.ws, '.napl/store/HEAD')).trim()
  const shown = fieldsOf(JSON.parse(await napl(world, ['show', head])))
  const parent = textOf(fieldsOf(shown.body).event)
  const transition = plant(world, 'transition', {contractVersion: 4, module: 'pricing', target: 'rust', writeSet: []})
  plant(world, 'event', {content: transition, parents: [parent]})
  const forged = await commit(world, 'written by a napl from before the migration')
  await push(world, 'feature')
  const checks = await specSync(world, base, forged, 'v49')
  blocked(world, checks, ['fsck-failed'], 'a contract-4 transition on a contract-5 parent')
  const found = listOf(checks.report.findings).flatMap((finding) => listOf(fieldsOf(finding).findings).map(fieldsOf))
  expect(
    world,
    found.some((entry) => entry.kind === 'contract-regression' && entry.transition === transition),
    `the refusal does not name the transition: ${tail(JSON.stringify(found))}`,
  )
}

const ownHunks = async (world: World): Promise<void> => {
  const before = await git(world, 'rev-parse', 'HEAD')
  const earlier = `${CODE}\n\ndef earlier():\n    return 1\n`
  write(join(world.ws, CODE_PATH), earlier)
  const base = await commit(world, 'merged earlier without an amendment')
  await push(world, 'main')
  await branch(world, 'feature')
  write(join(world.ws, CODE_PATH), `${earlier}\n\ndef mine():\n    return 2\n`)
  const head = await commit(world, 'the pull request')
  await push(world, 'feature')
  const linesOf = (report: Fields) =>
    listOf(report.uncoveredHunks).flatMap((hunk) => listOf(fieldsOf(hunk).lines).map(Number))
  const whole = await job(world, pullRequest(before, head), 'intent-diff', 'whole')
  const own = await job(world, pullRequest(base, head), 'intent-diff', 'own')
  checked(world, own, 'intent-diff', 'success')
  const wholeLines = linesOf(reportOf(whole))
  const ownReport = conforms(world, own, 'intent-diff')
  const ownLines = linesOf(ownReport)
  const source = read(join(world.ws, CODE_PATH)).split('\n')
  const earlierLine = source.indexOf('def earlier():') + 1
  const mineLine = source.indexOf('def mine():') + 1
  const spans = (report: Fields, line: number) =>
    listOf(report.uncoveredHunks).some((hunk) => {
      const [first = 0, last = 0] = listOf(fieldsOf(hunk).lines).map(Number)
      return first <= line && line <= last
    })
  expect(
    world,
    spans(reportOf(whole), earlierLine),
    `vacuous: the earlier lines are not uncovered at all (${wholeLines.join(',')})`,
  )
  expect(world, spans(ownReport, mineLine), `the pull request's own hunk is missing (${ownLines.join(',')})`)
  expect(world, !spans(ownReport, earlierLine), `a hunk of the earlier merge is charged (${ownLines.join(',')})`)
}

const header = (token: string): string =>
  `AUTHORIZATION: basic ${Buffer.from(`x-access-token:${token}`).toString('base64')}`

const diverge = async (
  world: World,
  onBranch: () => Promise<void>,
  onMain: () => Promise<void>,
): Promise<{head: string; before: string; main: string}> => {
  const before = await git(world, 'rev-parse', 'HEAD')
  await git(world, 'switch', '--quiet', '-c', 'feature')
  await onBranch()
  const head = await commit(world, 'on the branch')
  await push(world, 'feature')
  await git(world, 'switch', '--quiet', '-c', 'quiet', before)
  write(join(world.ws, 'notes.txt'), 'quiet\n')
  await commit(world, 'no conflict')
  await push(world, 'quiet')
  await git(world, 'switch', '--quiet', 'main')
  await onMain()
  const main = await commit(world, 'on main')
  await push(world, 'main')
  setPulls(world, [
    {number: 7, ref: 'feature'},
    {number: 8, ref: 'feature', repo: 'fork/r'},
    {number: 9, ref: 'quiet'},
  ])
  return {head, before, main}
}

const refs = (world: World): Promise<string> =>
  must('git', ['for-each-ref', '--format=%(refname) %(objectname)'], {cwd: world.remote, env: authorEnv(world.dir)})

const update = (world: World, at: {before: string; main: string}, label: string, secrets?: Fields) =>
  job(world, pushed(at.before, at.main), 'update-branch', label, {secrets})

const spoken = (world: World, number: number): string =>
  comments(world)
    .filter((comment) => comment.issue === number)
    .map((comment) => textOf(comment.body))
    .join('\n')

const repairable = (world: World) =>
  diverge(
    world,
    () => amend(world, PRICING_PATH, 'pricing', 'from 10000 cents', 'from 7500 cents'),
    () => amend(world, RETURNS_PATH, 'returns', 'within 30 days', 'within 14 days'),
  )

const updateWithoutSecret = async (world: World): Promise<void> => {
  const at = await repairable(world)
  const held = await refs(world)
  const result = await update(world, at, 'nosecret', {NAPL_PUSH_TOKEN: ''})
  checked(world, result, 'update-branch without the secret', 'success')
  expect(world, (await refs(world)) === held, 'something was pushed without the secret')
  expect(world, standins(world, 'pushes') === '', 'git push ran without the secret')
  const body = spoken(world, 7)
  expect(world, body.startsWith(BRANCH_MARKER), `the branch was not commented: ${tail(result.log)}`)
  expect(world, body.includes('napl merge --repair-head'), 'the comment does not give the local steps')
  expect(world, spoken(world, 8) === '' && spoken(world, 9) === '', 'a fork or a clean branch was commented')
}

const mergeable = async (world: World, label: string): Promise<boolean> => {
  const clone = join(world.dir, `clone-${label}`)
  const env = authorEnv(world.dir)
  await must('git', ['clone', '--quiet', world.remote, clone], {cwd: world.dir, env})
  await must('git', ['switch', '--quiet', 'feature'], {cwd: clone, env})
  const merged = await run('git', ['merge', '--quiet', '--no-commit', '--no-ff', 'origin/main'], {cwd: clone, env})
  const fsck = await run(NAPL, ['fsck'], {cwd: clone, env})
  return merged.code === 0 && fsck.code === 0
}

const updateRepairs = async (world: World): Promise<void> => {
  const at = await repairable(world)
  const quiet = await tip(world, 'quiet')
  expect(world, !(await mergeable(world, 'before')), 'vacuous: the branch merged cleanly before the job')
  const result = await update(world, at, 'push')
  checked(world, result, 'update-branch', 'success')
  const bot = await tip(world, 'feature')
  expect(world, bot !== at.head, `no bot commit was pushed: ${tail(result.log)}`)
  expect(world, await mergeable(world, 'after'), 'the pull request still conflicts after the bot commit')
  expect(world, (await tip(world, 'main')) === at.main, 'the base branch was pushed to')
  expect(world, (await tip(world, 'quiet')) === quiet, 'a branch without a spec conflict was pushed to')
  const parents = await must('git', ['rev-list', '--parents', '-n', '1', bot], {
    cwd: world.remote,
    env: authorEnv(world.dir),
  })
  expect(world, parents === `${bot} ${at.head} ${at.main}`, `the bot commit is no merge: ${parents}`)
  const used = standins(world, 'pushes').trim()
  expect(world, used === header(PUSH_SECRET), 'the push did not use the configured push token, and only that one')
  expect(world, standins(world, 'gh-leaks') === '', 'gh saw the push token')
  expect(world, !result.log.includes(PUSH_SECRET), 'the job log prints the push token')
  expect(world, spoken(world, 7).startsWith(BRANCH_MARKER), 'the repaired pull request was not commented')
  const again = await update(world, {before: at.before, main: at.main}, 'again')
  checked(world, again, 'update-branch run again', 'success')
  expect(world, (await tip(world, 'feature')) === bot, 'a second run pushed again')
}

const pushesNothing = async (
  world: World,
  at: {head: string; before: string; main: string},
  what: string,
): Promise<void> => {
  const held = await refs(world)
  const result = await update(world, at, 'conflict')
  checked(world, result, `update-branch on ${what}`, 'success')
  expect(world, (await refs(world)) === held, `something was pushed on ${what}`)
  expect(world, spoken(world, 7).startsWith(BRANCH_MARKER), `${what} was not commented: ${tail(result.log)}`)
}

const updateSentenceConflict = async (world: World): Promise<void> => {
  const at = await diverge(
    world,
    () => amend(world, PRICING_PATH, 'pricing', 'from 10000 cents', 'from 7500 cents'),
    () => amend(world, PRICING_PATH, 'pricing', 'from 10000 cents', 'from 5000 cents'),
  )
  await pushesNothing(world, at, 'a sentence conflict')
}

const changeBoth = async (world: World, value: string, path: string, module: string, from: string, to: string) => {
  write(join(world.ws, CODE_PATH), CODE.replace('checked = total\n', `checked = ${value}\n`))
  await amend(world, path, module, from, to)
}

const updateCodeConflict = async (world: World): Promise<void> => {
  const at = await diverge(
    world,
    () => changeBoth(world, 'total - 1', PRICING_PATH, 'pricing', 'from 10000 cents', 'from 7500 cents'),
    () => changeBoth(world, 'total - 2', RETURNS_PATH, 'returns', 'within 30 days', 'within 14 days'),
  )
  await pushesNothing(world, at, 'a code conflict')
}

const unchanged = async (world: World, result: JobResult, what: string): Promise<void> => {
  const env = authorEnv(world.dir)
  const head = await must('git', ['rev-parse', 'HEAD'], {cwd: result.checkout, env})
  const dirty = await must('git', ['status', '--porcelain'], {cwd: result.checkout, env})
  expect(world, head === (await tip(world, 'main')), `${what} committed in its checkout`)
  expect(world, dirty === '', `${what} left changes: ${tail(dirty)}`)
}

const landing = async (world: World): Promise<void> => {
  const before = await git(world, 'rev-parse', 'HEAD')
  await amend(world, PRICING_PATH, 'pricing', 'from 10000 cents', 'from 7500 cents')
  const main = await commit(world, 'merged')
  await push(world, 'main')
  const held = await refs(world)
  const result = await job(world, pushed(before, main), 'land', 'healthy')
  checked(world, result, 'land', 'success')
  const report = conforms(world, result, 'land')
  expect(world, report.outcome === 'success', `land answered ${textOf(report.outcome)}`)
  expect(world, (await refs(world)) === held, 'the landing job moved a ref')
  await unchanged(world, result, 'the landing job')
  expect(world, standins(world, 'sync-calls') === '', 'napl-sync ran without sync: true')
  const sync = {
    sync: 'true',
    'sync-sha256': createHash('sha256')
      .update(read(join(release, `napl-sync-${PLATFORM}`)))
      .digest('hex'),
    'sync-token': '${{ secrets.NAPL_SYNC_TOKEN }}',
    'sync-server': 'https://sync.example.invalid',
  }
  const options = {inputs: sync, secrets: {NAPL_SYNC_TOKEN: 'sync-secret'}}
  const synced = await job(world, pushed(before, main), 'land', 'sync', options)
  checked(world, synced, 'land with sync', 'success')
  const call = standins(world, 'sync-calls').trim()
  expect(world, call === 'push|sync-secret|https://sync.example.invalid', `napl-sync was called as: ${call}`)
  await unchanged(world, synced, 'the landing job with sync')
  write(join(world.ws, '.napl/store/HEAD'), `${ZEROS_64}\n`)
  const broken = await commit(world, 'a head the store does not hold')
  await push(world, 'main')
  write(join(world.dir, 'standins/sync-calls'), '')
  const refused = await job(world, pushed(main, broken), 'land', 'broken', options)
  checked(world, refused, 'land on a broken spec head', 'failure')
  expect(world, standins(world, 'sync-calls') === '', 'napl-sync ran although the landing check failed')
}

const WARN_POLICY = '{"v":1,"ci":{"pendingProposals":{"proposed":"warn"}}}'
const REVIEW_POLICY = '{"v":1,"mode":"review"}'

const SCENES: Scene[] = [
  {name: 'triggers', body: triggers},
  {name: 'intent-diff-comment', body: intentComment},
  {name: 'drift-warning-judge-off', body: driftWarning},
  {name: 'drift-judge-on', body: driftJudge},
  {name: 'spec-sync-undecided', body: undecided},
  {name: 'spec-sync-pending-proposals', body: pendingProposals},
  {name: 'spec-sync-pending-warns', policy: WARN_POLICY, body: pendingWarns},
  {name: 'spec-sync-policy-change', body: policyChange},
  {name: 'spec-sync-fsck', body: fsckFailure},
  {name: 'r-08-4', policy: REVIEW_POLICY, body: relaxedHead},
  {name: 'v-49-contract-regression', body: contractRegression},
  {name: 'own-uncovered-hunks', body: ownHunks},
  {name: 'update-branch-repair', body: updateRepairs},
  {name: 'update-branch-without-secret', body: updateWithoutSecret},
  {name: 'update-branch-sentence-conflict', body: updateSentenceConflict},
  {name: 'update-branch-code-conflict', body: updateCodeConflict},
  {name: 'land', body: landing},
]

const inPool = async <T>(tasks: (() => Promise<T>)[]): Promise<T[]> => {
  const results: T[] = []
  let next = 0
  const worker = async (): Promise<void> => {
    while (next < tasks.length) {
      const at = next++
      const task = tasks[at]
      if (task !== undefined) results[at] = await task()
    }
  }
  await Promise.all(Array.from({length: PARALLEL}, worker))
  return results
}

const perform = async (scene: Scene, variant: Variant): Promise<Case & {seen: Fields}> => {
  const started = Date.now()
  try {
    const world = await worldOf(scene, variant)
    await scene.body(world)
    process.stderr.write(`${variant.label} ${scene.name}: ${((Date.now() - started) / 1000).toFixed(1)}s\n`)
    return {name: scene.name, problems: world.problems, infra: '', seen: world.seen}
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error)
    const infra = message.startsWith('infra:') ? message : ''
    return {name: scene.name, problems: infra === '' ? [tail(message)] : [], infra, seen: {}}
  }
}

const verdictOf = (result: Case): Verdict => {
  if (result.problems.length > 0) return 'fail'
  return result.infra === '' ? 'pass' : 'cannot-decide'
}

const copyOfAction = (label: string): string => {
  const dir = join(scratch, `action-${label}`)
  cpSync(join(ROOT, 'action'), dir, {recursive: true})
  return dir
}

const changed = (path: string, from: string, to: string): void => {
  const text = readFileSync(path, 'utf8')
  if (!text.includes(from)) throw new Error(`infra: control not planted, ${path} no longer holds ${from}`)
  writeFileSync(path, text.replace(from, to))
}

const placeholders = (workflow: Fields, sha: string): Fields => {
  const text = JSON.stringify(workflow).replaceAll(ZEROS_64, sha).replaceAll('v0.0.0', RELEASE_TAG)
  return fieldsOf(JSON.parse(text))
}

const variantOf = (label: string, actionDir: string, workflowPath: string, sha: string): Variant => ({
  label,
  actionDir,
  workflow: placeholders(readYaml(workflowPath), sha),
  action: readYaml(join(actionDir, 'action.yml')),
})

const prepare = (): string => {
  mkdirSync(release)
  mkdirSync(bin)
  const standIn = join(SELF_DIR, 'ci-action-e2e-standins.ts')
  const node = `#!/usr/bin/env bash\nexec "${process.execPath}" --experimental-strip-types --disable-warning=ExperimentalWarning "${standIn}" "$(basename "$0")" "$@"\n`
  for (const tool of ['gh', 'curl', 'npm', 'claude']) write(join(bin, tool), node)
  write(join(release, `napl-sync-${PLATFORM}`), node.replace('"$(basename "$0")"', 'napl-sync'))
  const realGit = hostPath.map((dir) => join(dir, 'git')).find((path) => existsSync(path)) ?? 'git'
  write(
    join(bin, 'git'),
    `#!/usr/bin/env bash\ncase " $* " in *" push "*) printf '%s\\n' "\${GIT_CONFIG_VALUE_0-none}" >>"$STANDIN_DIR/pushes" ;; esac\nexec "${realGit}" "$@"\n`,
  )
  const asset = join(release, `napl-${PLATFORM}`)
  copyFileSync(NAPL, asset)
  for (const path of [asset, join(release, `napl-sync-${PLATFORM}`)]) chmodSync(path, 0o755)
  for (const tool of ['gh', 'curl', 'npm', 'claude', 'git']) chmodSync(join(bin, tool), 0o755)
  return createHash('sha256').update(readFileSync(asset)).digest('hex')
}

const sha = prepare()
const exampleWorkflow = join(ROOT, 'action/example-workflow.yml')
const plain: Variant = variantOf('plain', join(ROOT, 'action'), exampleWorkflow, sha)

const plantedWrongIf = (): {variant: Variant; scene: string} => {
  const dir = copyOfAction('wrong-if')
  changed(join(dir, 'action.yml'), "if: inputs.mode == 'spec-sync'", "if: inputs.mode == 'spec-synk'")
  return {variant: variantOf('wrong-if', dir, exampleWorkflow, sha), scene: 'spec-sync-undecided'}
}

const plantedDroppedEnv = (): {variant: Variant; scene: string} => {
  const dir = copyOfAction('dropped-env')
  changed(join(dir, 'action.yml'), '        PUSH_TOKEN: ${{ inputs.push-token }}\n', '')
  return {variant: variantOf('dropped-env', dir, exampleWorkflow, sha), scene: 'update-branch-repair'}
}

const plantedCommit = (): {variant: Variant; scene: string} => {
  const dir = copyOfAction('commit')
  appendFileSync(
    join(dir, 'scripts/land.sh'),
    'git -c user.name=planted -c user.email=planted@example.invalid commit --allow-empty --quiet -m planted\n',
  )
  return {variant: variantOf('commit', dir, exampleWorkflow, sha), scene: 'land'}
}

const PLANTS: Record<string, () => {variant: Variant; scene: string}> = {
  'wrong-if': plantedWrongIf,
  'dropped-env': plantedDroppedEnv,
  'committing-landing': plantedCommit,
}

const EXPECTED: Record<string, RegExp> = {
  'wrong-if': /spec-sync on an undecided transition ended success/,
  'dropped-env': /no bot commit was pushed|did not use the configured push token/,
  'committing-landing': /committed in its checkout/,
}

const performControl = async (name: string): Promise<[string, string]> => {
  const plantAt = PLANTS[name]
  if (plantAt === undefined) return [name, 'not planted']
  try {
    const {variant, scene: sceneName} = plantAt()
    const scene = SCENES.find((entry) => entry.name === sceneName)
    if (scene === undefined) return [name, 'no such case']
    const result = await perform(scene, variant)
    const wanted = EXPECTED[name]
    const reported = wanted !== undefined && result.problems.some((problem) => wanted.test(problem))
    return [name, reported ? 'reported' : `not reported: ${result.problems.join('; ') || result.infra || 'no finding'}`]
  } catch (error) {
    return [name, `not planted: ${error instanceof Error ? error.message : String(error)}`]
  }
}

const finish = (status: Status, reason: string | null, metrics: Fields): never => {
  rmSync(scratch, {recursive: true, force: true})
  const rev = process.env.NAPL_REV ?? ''
  process.stdout.write(
    `${JSON.stringify({
      v: 1,
      rig: 'V-26',
      status,
      reason,
      metrics: {...metrics, notCovered: NOT_COVERED},
      thresholds: {failedCases: 0, unreportedControls: 0},
      sut: {bin: NAPL, rev: rev === '' ? null : rev},
      seed: null,
    })}\n`,
  )
  process.exit(status === 'pass' ? 0 : status === 'fail' ? 1 : 3)
}

const main = async (): Promise<void> => {
  const controlNames = Object.keys(PLANTS)
  const tasks = [
    ...SCENES.map((scene) => async () => ({kind: 'case', result: await perform(scene, plain)}) as const),
    ...controlNames.map((name) => async () => ({kind: 'control', result: await performControl(name)}) as const),
  ]
  const done = await inPool<Awaited<ReturnType<(typeof tasks)[number]>>>(tasks)
  const cases = done.flatMap((entry) => (entry.kind === 'case' ? [entry.result] : []))
  const controls = Object.fromEntries(done.flatMap((entry) => (entry.kind === 'control' ? [entry.result] : [])))
  for (const result of cases)
    for (const problem of result.problems) process.stderr.write(`${result.name}: ${problem}\n`)
  const verdicts = Object.fromEntries(cases.map((result) => [result.name, verdictOf(result)]))
  const metrics = {
    cases: verdicts,
    controls,
    driftConclusion: cases.find((result) => result.name === 'drift-warning-judge-off')?.seen.conclusion ?? null,
    problems: Object.fromEntries(
      cases.filter((result) => result.problems.length > 0).map((result) => [result.name, result.problems]),
    ),
  }
  const failed = cases.filter((result) => verdictOf(result) === 'fail').map((result) => result.name)
  const silent = Object.entries(controls).filter(([, state]) => state !== 'reported')
  const undecidedCases = cases.filter((result) => verdictOf(result) === 'cannot-decide')
  if (failed.length > 0) return finish('fail', `failed cases: ${failed.join(', ')}`, metrics)
  if (cases.length === 0) return finish('cannot-decide', 'vacuous-run: no case ran', metrics)
  if (undecidedCases.length > 0) return finish('cannot-decide', textOf(undecidedCases[0]?.infra), metrics)
  if (silent.length > 0)
    return finish('cannot-decide', `infra: control-unflagged: ${silent.map(([name]) => name).join(', ')}`, metrics)
  return finish('pass', null, metrics)
}

const stop = (code: number) => () => {
  killAll()
  process.exit(code)
}
process.on('SIGINT', stop(130))
process.on('SIGTERM', stop(143))
process.on('exit', () => rmSync(scratch, {recursive: true, force: true}))

await main().catch((error: unknown) => {
  const message = error instanceof Error ? error.message : String(error)
  finish('cannot-decide', message.startsWith('infra:') ? message : `infra: ${message}`, {})
})
