import {spawn, spawnSync} from 'node:child_process'
import {appendFileSync, mkdirSync, readFileSync, writeFileSync} from 'node:fs'
import {join} from 'node:path'

export type Fields = Record<string, unknown>
export type Ran = {code: number; stdout: string; stderr: string; timedOut: boolean}
export type Event = {name: 'pull_request' | 'push'; payload: Fields; sha: string; ref: string}
export type StepResult = {name: string; outcome: 'success' | 'failure' | 'skipped'; log: string; stdout: string}
export type JobResult = {
  conclusion: 'success' | 'failure' | 'skipped'
  steps: StepResult[]
  summary: string
  log: string
  outputs: Record<string, string>
  checkout: string
}
export type Runner = {
  actionDir: string
  workflow: Fields
  action: Fields
  remote: string
  dir: string
  env: Record<string, string>
  vars: Fields
  secrets: Fields
  inputs?: Fields
}
type Context = {github: Fields; vars: Fields; secrets: Fields; inputs: Fields; steps: Fields; env: Fields}
type Job = {
  runner: Runner
  event: Event
  github: Fields
  dir: string
  checkout: string
  path: string
  result: JobResult
  failed: boolean
  counter: number
  outputs: Record<string, string>
}

const COMMAND_LIMIT_MS = 100_000
const ACTION_PREFIX = 'conciv-dev/napl/action@'
const CHECKOUT_PREFIX = 'actions/checkout@'
const STEP_KEYS = ['name', 'id', 'if', 'uses', 'with', 'env', 'run', 'shell', 'continue-on-error', 'working-directory']
const JOB_KEYS = ['name', 'if', 'runs-on', 'permissions', 'steps', 'env']
const WORKFLOW_KEYS = ['name', 'on', 'permissions', 'concurrency', 'jobs', 'env']
const CHECKOUT_KEYS = ['ref', 'fetch-depth', 'persist-credentials']
const STATUS_CALL = /\b(success|failure|always|cancelled)\(\)/
const TOKEN = /\s*(==|!=|&&|\|\||!|\(|\)|'(?:[^']|'')*'|[A-Za-z_][\w.-]*|\d+)/y

export const isFields = (value: unknown): value is Fields =>
  typeof value === 'object' && value !== null && !Array.isArray(value)

export const fieldsOf = (value: unknown): Fields => (isFields(value) ? value : {})

export const listOf = (value: unknown): unknown[] => (Array.isArray(value) ? value : [])

export const textOf = (value: unknown): string =>
  typeof value === 'string' ? value : typeof value === 'number' || typeof value === 'boolean' ? String(value) : ''

const live = new Set<number>()

const killGroup = (pid: number): void => {
  try {
    process.kill(-pid, 'SIGKILL')
  } catch {
    live.delete(pid)
  }
}

export const killAll = (): void => {
  for (const pid of live) killGroup(pid)
}

export const run = (
  program: string,
  args: string[],
  options: {cwd: string; env: Record<string, string>; input?: string},
): Promise<Ran> =>
  new Promise((resolve) => {
    const child = spawn(program, args, {cwd: options.cwd, env: options.env, detached: true})
    const out: Buffer[] = []
    const err: Buffer[] = []
    let timedOut = false
    const timer = setTimeout(() => {
      timedOut = true
      if (child.pid !== undefined) killGroup(child.pid)
    }, COMMAND_LIMIT_MS)
    if (child.pid !== undefined) live.add(child.pid)
    const done = (code: number) => {
      clearTimeout(timer)
      if (child.pid !== undefined) live.delete(child.pid)
      resolve({code, stdout: Buffer.concat(out).toString(), stderr: Buffer.concat(err).toString(), timedOut})
    }
    child.stdout.on('data', (chunk: Buffer) => out.push(chunk))
    child.stderr.on('data', (chunk: Buffer) => err.push(chunk))
    child.stdin.on('error', () => {})
    child.on('error', () => done(127))
    child.on('close', (code) => done(code ?? 128))
    child.stdin.end(options.input ?? '')
  })

export const must = async (
  program: string,
  args: string[],
  options: {cwd: string; env: Record<string, string>; input?: string},
): Promise<string> => {
  const ran = await run(program, args, options)
  if (ran.timedOut) throw new Error(`infra: ${program} ${args.join(' ')} did not end in time`)
  if (ran.code !== 0) throw new Error(`${program} ${args.join(' ')} exit ${ran.code}: ${ran.stdout}${ran.stderr}`)
  return ran.stdout.trim()
}

export const readYaml = (path: string): Fields => {
  const ran = spawnSync('yq', ['-o=json', '.', path], {encoding: 'utf8'})
  if (ran.status !== 0) throw new Error(`yq cannot read ${path}: ${ran.stderr}`)
  const parsed: unknown = JSON.parse(ran.stdout)
  if (!isFields(parsed)) throw new Error(`${path} is not a mapping`)
  return parsed
}

const unsupported = (what: string): never => {
  throw new Error(`infra: unsupported in the gate: ${what}`)
}

const known = (value: Fields, keys: string[], where: string): void => {
  const extra = Object.keys(value).filter((key) => !keys.includes(key))
  if (extra.length > 0) unsupported(`${where} key ${extra.join(', ')}`)
}

const truthy = (value: unknown): boolean => value !== false && value !== null && value !== '' && value !== 0

const loose = (value: unknown): number => (value === null || value === '' ? 0 : Number(value))

const equal = (left: unknown, right: unknown): boolean =>
  typeof left === 'string' && typeof right === 'string'
    ? left.toLowerCase() === right.toLowerCase()
    : loose(left) === loose(right)

const lookup = (context: Context, path: string): unknown => {
  const [root = '', ...rest] = path.split('.')
  const roots: Fields = context
  if (!(root in roots)) return unsupported(`context ${path}`)
  return rest.reduce<unknown>((value, key) => (isFields(value) && key in value ? value[key] : null), roots[root])
}

const tokensOf = (expression: string): string[] => {
  const tokens: string[] = []
  const text = expression.trim()
  TOKEN.lastIndex = 0
  while (TOKEN.lastIndex < text.length) {
    const from = TOKEN.lastIndex
    const found = TOKEN.exec(text)
    if (found === null) return unsupported(`expression ${text} at ${from}`)
    tokens.push(found[1] ?? '')
  }
  return tokens
}

const evaluate = (expression: string, context: Context, failed: boolean): unknown => {
  const tokens = tokensOf(expression)
  let at = 0
  const next = (): string => tokens[at++] ?? unsupported(`end of expression ${expression}`)
  const peek = (): string => tokens[at] ?? ''
  const call = (name: string): boolean => {
    if (next() !== '(' || next() !== ')') return unsupported(`function ${name} with arguments`)
    if (name === 'success') return !failed
    if (name === 'failure') return failed
    if (name === 'always') return true
    if (name === 'cancelled') return false
    return unsupported(`function ${name}`)
  }
  const primary = (): unknown => {
    const token = next()
    if (token === '!') return !truthy(primary())
    if (token === '(') {
      const inner = either()
      next()
      return inner
    }
    if (token.startsWith("'")) return token.slice(1, -1).replaceAll("''", "'")
    if (/^\d+$/.test(token)) return Number(token)
    if (token === 'true' || token === 'false') return token === 'true'
    if (token === 'null') return null
    return peek() === '(' ? call(token) : lookup(context, token)
  }
  const compared = (): unknown => {
    const left = primary()
    if (peek() !== '==' && peek() !== '!=') return left
    const operator = next()
    return equal(left, primary()) === (operator === '==')
  }
  const both = (): unknown => {
    let value = compared()
    while (peek() === '&&') {
      next()
      const other = compared()
      value = truthy(value) ? other : value
    }
    return value
  }
  const either = (): unknown => {
    let value = both()
    while (peek() === '||') {
      next()
      const other = both()
      value = truthy(value) ? value : other
    }
    return value
  }
  const value = either()
  if (at !== tokens.length) unsupported(`expression ${expression}`)
  return value
}

const holds = (condition: unknown, context: Context, failed: boolean): boolean => {
  if (condition === undefined) return !failed
  const text = textOf(condition)
    .replace(/^\s*\$\{\{(.*)\}\}\s*$/s, '$1')
    .trim()
  return (STATUS_CALL.test(text) || !failed) && truthy(evaluate(text, context, failed))
}

const filled = (template: unknown, context: Context): string =>
  textOf(template).replace(/\$\{\{(.*?)\}\}/g, (_whole, expression: string) =>
    textOf(evaluate(expression, context, false)),
  )

const filledAll = (mapping: unknown, context: Context): Record<string, string> =>
  Object.fromEntries(Object.entries(fieldsOf(mapping)).map(([key, value]) => [key, filled(value, context)]))

const parseOutputs = (text: string): Record<string, string> =>
  Object.fromEntries(
    text
      .split('\n')
      .filter((line) => line.includes('='))
      .map((line) => [line.slice(0, line.indexOf('=')), line.slice(line.indexOf('=') + 1)]),
  )

const note = (job: Job, name: string, outcome: StepResult['outcome'], log: string, stdout = ''): void => {
  job.result.steps.push({name, outcome, log, stdout})
  job.result.log += `--- ${name}: ${outcome}\n${log}`
}

const shellStep = async (job: Job, step: Fields, context: Context, extra: Record<string, string>, name: string) => {
  job.counter += 1
  const base = join(job.dir, `step-${job.counter}`)
  const [script, output, path] = [`${base}.sh`, `${base}.output`, `${base}.path`]
  writeFileSync(script, textOf(step.run))
  writeFileSync(output, '')
  writeFileSync(path, '')
  const shell = textOf(step.shell)
  if (shell !== '' && shell !== 'bash') unsupported(`shell ${shell}`)
  const flags = shell === 'bash' ? ['--noprofile', '--norc', '-eo', 'pipefail'] : ['-e']
  const directory = filled(step['working-directory'], context)
  const ran = await run('bash', [...flags, script], {
    cwd: join(job.checkout, directory),
    env: {
      ...job.runner.env,
      ...extra,
      ...filledAll(step.env, context),
      PATH: job.path,
      GITHUB_OUTPUT: output,
      GITHUB_PATH: path,
      GITHUB_STEP_SUMMARY: join(job.dir, 'summary.md'),
      GITHUB_WORKSPACE: job.checkout,
      GITHUB_REPOSITORY: textOf(job.github.repository),
      GITHUB_SERVER_URL: textOf(job.github.server_url),
      GITHUB_EVENT_NAME: job.event.name,
      RUNNER_TEMP: join(job.dir, 'runner-temp'),
    },
  })
  if (ran.timedOut) throw new Error(`infra: the step ${name} did not end in time`)
  for (const added of readFileSync(path, 'utf8').split('\n').filter(Boolean)) job.path = `${added}:${job.path}`
  return {ran, outputs: parseOutputs(readFileSync(output, 'utf8'))}
}

const checkoutStep = async (job: Job, step: Fields, context: Context): Promise<void> => {
  const given = fieldsOf(step.with)
  known(given, CHECKOUT_KEYS, 'checkout')
  const full = textOf(given['fetch-depth']) === '0'
  const options = {cwd: job.checkout, env: job.runner.env}
  const git = (...args: string[]) => must('git', args, options)
  await git('init', '--quiet')
  await git('remote', 'add', 'origin', `file://${job.runner.remote}`)
  const pull = fieldsOf(job.event.payload.pull_request)
  const ref = filled(given.ref, context)
  const wanted = ref === '' ? job.event.sha : ref
  if (full) await git('fetch', '--quiet', 'origin', '+refs/heads/*:refs/remotes/origin/*')
  else await git('fetch', '--quiet', '--depth=1', 'origin', wanted)
  if (job.event.name === 'push') await git('checkout', '--quiet', '-B', 'main', wanted)
  else if (ref !== '') await git('checkout', '--quiet', '--detach', wanted)
  else {
    const merged = await must(
      'git',
      [
        '-c',
        'user.name=forge',
        '-c',
        'user.email=forge@example.invalid',
        'commit-tree',
        `${textOf(fieldsOf(pull.head).sha)}^{tree}`,
        '-p',
        textOf(fieldsOf(pull.base).sha),
        '-p',
        textOf(fieldsOf(pull.head).sha),
        '-m',
        'merge',
      ],
      options,
    )
    await git('checkout', '--quiet', '--detach', merged)
  }
}

const actionInputs = (job: Job, given: Record<string, string>, context: Context): Fields => {
  const declared = fieldsOf(job.runner.action.inputs)
  const unknown = Object.keys(given).filter((key) => !(key in declared))
  if (unknown.length > 0) throw new Error(`the workflow gives the action undeclared inputs: ${unknown.join(', ')}`)
  return Object.fromEntries(
    Object.entries(declared).map(([key, spec]) => {
      const fallback = filled(fieldsOf(spec).default, context)
      return [key, key in given ? given[key] : fallback]
    }),
  )
}

const actionStep = async (job: Job, step: Fields, outer: Context): Promise<void> => {
  const given = {...filledAll(step.with, outer), ...filledAll(job.runner.inputs, outer)}
  const inputs = actionInputs(job, given, {...outer, inputs: {}})
  const context: Context = {...outer, inputs, steps: {}, env: {}}
  const runs = fieldsOf(job.runner.action.runs)
  if (runs.using !== 'composite') unsupported('an action that is not composite')
  const extra = {GITHUB_ACTION_PATH: job.runner.actionDir}
  let failed = false
  for (const inner of listOf(runs.steps).map(fieldsOf)) {
    known(inner, STEP_KEYS, 'action step')
    const name = textOf(inner.name)
    if (!holds(inner.if, context, failed)) {
      note(job, name, 'skipped', '')
      continue
    }
    const {ran, outputs} = await shellStep(job, inner, context, extra, name)
    const outcome = ran.code === 0 ? 'success' : 'failure'
    failed = failed || ran.code !== 0
    note(job, name, outcome, ran.stdout + ran.stderr, ran.stdout)
    if (inner.id !== undefined) context.steps[textOf(inner.id)] = {outputs}
  }
  for (const [key, spec] of Object.entries(fieldsOf(job.runner.action.outputs)))
    job.outputs[key] = filled(fieldsOf(spec).value, context)
  if (failed) job.failed = true
}

const jobStep = async (job: Job, step: Fields, context: Context): Promise<void> => {
  known(step, STEP_KEYS, 'workflow step')
  const uses = textOf(step.uses)
  const name = textOf(step.name) || uses.split('@')[0] || 'run'
  if (!holds(step.if, context, job.failed)) {
    note(job, name, 'skipped', '')
    return
  }
  if (uses.startsWith(CHECKOUT_PREFIX)) return checkoutStep(job, step, context)
  if (uses.startsWith(ACTION_PREFIX)) return actionStep(job, step, context)
  if (uses !== '') return unsupported(`uses ${uses}`)
  const {ran} = await shellStep(job, step, context, {}, name)
  note(job, name, ran.code === 0 ? 'success' : 'failure', ran.stdout + ran.stderr, ran.stdout)
  if (ran.code !== 0 && step['continue-on-error'] !== true) job.failed = true
}

const contextOf = (runner: Runner, github: Fields): Context => ({
  github,
  vars: runner.vars,
  secrets: runner.secrets,
  inputs: {},
  steps: {},
  env: {},
})

const githubOf = (event: Event, token: string): Fields => ({
  event_name: event.name,
  repository: 'o/r',
  server_url: 'https://github.com',
  ref: event.ref,
  sha: event.sha,
  token,
  event: event.payload,
})

export const jobsFor = (workflow: Fields, event: Event): string[] => {
  known(workflow, WORKFLOW_KEYS, 'workflow')
  const trigger = fieldsOf(workflow.on)[event.name]
  const branches = listOf(fieldsOf(trigger).branches)
  if (trigger === undefined || (branches.length > 0 && !branches.includes('main'))) return []
  const runner = {vars: {}, secrets: {}, inputs: {}}
  const context: Context = {...runner, github: githubOf(event, ''), steps: {}, env: {}}
  return Object.entries(fieldsOf(workflow.jobs))
    .filter(([, job]) => holds(fieldsOf(job).if, context, false))
    .map(([name]) => name)
}

export const runJob = async (runner: Runner, event: Event, name: string, label: string): Promise<JobResult> => {
  const dir = join(runner.dir, `${label}-${name}`)
  const checkout = join(dir, 'checkout')
  mkdirSync(checkout, {recursive: true})
  mkdirSync(join(dir, 'runner-temp'))
  writeFileSync(join(dir, 'summary.md'), '')
  const result: JobResult = {conclusion: 'skipped', steps: [], summary: '', log: '', outputs: {}, checkout}
  if (!jobsFor(runner.workflow, event).includes(name)) return result
  const job = fieldsOf(fieldsOf(runner.workflow.jobs)[name])
  known(job, JOB_KEYS, 'job')
  const token = `ghs-${label}-${name}`
  appendFileSync(
    join(runner.env.STANDIN_DIR ?? runner.dir, 'tokens'),
    `${token} ${JSON.stringify(fieldsOf(job.permissions))}\n`,
  )
  const github = githubOf(event, token)
  const state: Job = {
    runner,
    event,
    github,
    dir,
    checkout,
    path: runner.env.PATH ?? '',
    result,
    failed: false,
    counter: 0,
    outputs: {},
  }
  const context = contextOf(runner, github)
  context.env = filledAll({...fieldsOf(runner.workflow.env), ...fieldsOf(job.env)}, context)
  for (const step of listOf(job.steps).map(fieldsOf)) await jobStep(state, step, context)
  result.conclusion = state.failed ? 'failure' : 'success'
  result.summary = readFileSync(join(dir, 'summary.md'), 'utf8')
  result.outputs = state.outputs
  return result
}
