import {spawn} from 'node:child_process'
import {createHash} from 'node:crypto'
import {existsSync, mkdtempSync, readFileSync, rmSync} from 'node:fs'
import {tmpdir} from 'node:os'
import {dirname, join, resolve} from 'node:path'
import {ownWorkspace, recordsWorkspace, wholeClaimWorkspace} from './q-parity-fixture.ts'
import {serve, type Hosted} from './q-parity-server.ts'
import {executable, onPath} from './retention-erasure-lib.ts'
import {isRecord, list, must, parse, put, record, runner, text, type Json, type Run} from './version-skew-lib.ts'

type Status = 'pass' | 'fail' | 'cannot-decide'
type Check = 'differs' | 'promised' | 'error' | 'openapi'
type Miss = {check: Check; say: string}
type Answer = {status: number; body: string}
type Local = {code: number; stdout: string; stderr: string}
type Pair = {expr: string; local: Local; hosted: Answer}
type Collected = {pairs: Pair[]; openapi: string; holds: (name: string) => Promise<boolean>; workspace: string}
type Bins = {napl: string; sync: string; api: string}
type Context = {run: Run; scratch: string; repo: string; bins: Bins}
type Judged = {misses: Miss[]; measured: Json}
type Plant = {check: Check; expr: string; tamper: (body: string, collected: Collected) => string}

const OPENAPI_GOLDEN = 'crates/napl-sync-api/tests/snapshots/openapi.json'
const ERRORS = ['.modules[', 'now', 'env', '.head | .absent']
const FIXED = ['.', 'keys', '.modules[]', '.modules[].name', '.history[]', '.modules | length']
const OWN = ['.', '.history', '.state']
const UNPROMISE =
  'walk(if type == "object" and (.promised | type) == "string" and (.promised | test("^[0-9a-f]{64}$")) and (has("path") or has("sentence")) then (if keys == ["path", "promised"] then .path else del(.promised) end) else . end)'
const UNUSE = 'walk(if type == "object" and has("receipt") and has("usage") then .usage = null else . end)'
const NOT_COVERED = [
  'an expression that fails is compared by its exit code; the error envelopes of the two sides differ by design',
  'history[].usage reads null on the hosted side where the server does not hold the promised receipt; counted in usageWithheld',
  'the drafts of this machine, its sync state and its capture gaps are local by design and left out by --shareable',
  'proposals and decisions: they need a person, whom napl does not let a script or an agent stand in for; the hosted tests of napl-sync-api compare them in process',
  'the pages of /app, which are no part of the read API',
]

const first = (body: string, found: RegExp, change: (match: string) => string) => body.replace(found, change)
const flipped = (hex: string) => `${hex.startsWith('0') ? '1' : '0'}${hex.slice(1)}`

const PLANTS: Record<string, Plant> = {
  'byte-added': {check: 'differs', expr: '.head', tamper: (body) => body.replace(/\n$/, ' \n')},
  'module-renamed': {
    check: 'differs',
    expr: '.modules[].name',
    tamper: (body) => body.replace('"consumer"', '"consumers"'),
  },
  'member-dropped': {check: 'differs', expr: '.', tamper: (body) => body.replace('"docVersion":1,', '')},
  'usage-invented': {
    check: 'differs',
    expr: '.history',
    tamper: (body) => body.replace('"usage":null', '"usage":{"input":1}'),
  },
  'promised-hash-wrong': {
    check: 'promised',
    expr: '.',
    tamper: (body) => first(body, /(?<="promised":")[0-9a-f]{64}/, flipped),
  },
  'held-object-marked-promised': {
    check: 'promised',
    expr: '.',
    tamper: (body) => {
      const head = text(parse(body)['head'])
      return first(body, /(?<="promised":")[0-9a-f]{64}/, () => head)
    },
  },
  'exit-code-changed': {check: 'error', expr: 'now', tamper: (body) => body.replace('"exitCode":3', '"exitCode":4')},
  'openapi-changed': {check: 'openapi', expr: 'openapi', tamper: (body) => body.replace('"query"', '"queries"')},
}

function emit(bin: string, status: Status, reason: string | null, metrics: Json): void {
  const rev = process.env['NAPL_REV'] || null
  const thresholds = {bytesDifferingBeyondPromised: 0, openapiDifferences: 0}
  console.log(
    JSON.stringify({v: 1, rig: 'V-25', status, reason, metrics, thresholds, sut: {bin: bin || null, rev}, seed: null}),
  )
  process.exitCode = status === 'pass' ? 0 : status === 'fail' ? 1 : 3
}

function limited(width: number) {
  const waiting: (() => void)[] = []
  let running = 0
  return async <T>(task: () => Promise<T>): Promise<T> => {
    if (running >= width) await new Promise<void>((wake) => waiting.push(wake))
    else running += 1
    try {
      return await task()
    } finally {
      const next = waiting.shift()
      if (next) next()
      else running -= 1
    }
  }
}

async function expressions(context: Context, workspace: string): Promise<string[]> {
  const shown = await must(context.run, context.bins.napl, ['q', '--shareable', '.'], workspace)
  const members = new Set(list(shown.body['modules']).flatMap((module) => Object.keys(record(module))))
  return [
    ...new Set([
      ...FIXED,
      ...Object.keys(shown.body).map((key) => `.${key}`),
      ...[...members].map((member) => `[.modules[].${member}]`),
      ...Object.keys(record(shown.body['state'])).map((key) => `.state.${key}`),
      ...ERRORS,
    ]),
  ]
}

function push(scratch: string, sync: string, workspace: string, client: Record<string, string>) {
  return new Promise<{code: number; stdout: string; body: Json}>((done) => {
    const child = spawn(sync, ['push'], {
      cwd: workspace,
      env: {
        PATH: process.env['PATH'] ?? '/usr/bin:/bin',
        HOME: join(scratch, 'home'),
        XDG_DATA_HOME: join(scratch, 'data'),
        XDG_CONFIG_HOME: join(scratch, 'config'),
        TMPDIR: join(scratch, 'tmp'),
        ...client,
      },
      stdio: ['ignore', 'pipe', 'ignore'],
      timeout: 900_000,
      killSignal: 'SIGKILL',
    })
    const out: Buffer[] = []
    child.stdout.on('data', (chunk: Buffer) => out.push(chunk))
    child.on('close', (code) => {
      const stdout = Buffer.concat(out).toString()
      done({code: code ?? 137, stdout, body: parse(stdout)})
    })
  })
}

async function collect(
  context: Context,
  server: Hosted,
  project: string,
  workspace: string,
  battery: string[] | undefined,
): Promise<Collected> {
  const {run, scratch, bins} = context
  const token = await server.provision(project)
  put(workspace, '.napl/remote.json', `${JSON.stringify({v: 1, server: server.url, project})}\n`)
  const client = {NAPL_SYNC_TOKEN: token, NAPL_SYNC_SERVER: server.url, NAPL_SYNC_CREDENTIALS: 'file'}
  const pushed = await push(scratch, bins.sync, workspace, client)
  if (pushed.code !== 0 || pushed.body['outcome'] !== 'pushed')
    throw new Error(`setup: napl-sync push of ${project} answered ${pushed.code}: ${pushed.stdout.slice(0, 400)}`)
  console.log(`pushed ${project}: ${pushed.stdout.slice(0, 300)}`)
  const authorization = {authorization: `Bearer ${token}`}
  const slot = limited(4)
  const ask = (path: string) =>
    slot(async (): Promise<Answer> => {
      const answer = await fetch(`${server.url}${path}`, {headers: authorization})
      return {status: answer.status, body: await answer.text()}
    })
  const pairs = await Promise.all(
    (battery ?? (await expressions(context, workspace))).map(async (expr): Promise<Pair> => {
      const [local, hosted] = await Promise.all([
        run(bins.napl, ['q', '--shareable', expr], workspace),
        ask(`/v1/p/${project}/q?expr=${encodeURIComponent(expr)}`),
      ])
      return {expr, local, hosted}
    }),
  )
  const openapi = await ask('/openapi.json')
  const holds = async (name: string) => (await ask(`/v1/p/${project}/objects/${name}`)).status !== 404
  put(scratch, `${project}.answers.json`, JSON.stringify(pairs))
  return {pairs, openapi: openapi.body, holds, workspace}
}

function promisedIn(document: Json): {path: string; hash: string}[] {
  const modules = list(document['modules']).map(record)
  const files = modules.flatMap((module) => [
    ...list(module['files']),
    ...list(module['sections']).flatMap((section) => list(record(section)['files'])),
  ])
  const marked = files.map(record).filter((file) => file['promised'] !== undefined)
  const verdicts = list(record(document['state'])['awaitingDirection']).map(record)
  return [
    ...marked.map((file) => ({path: text(file['path']), hash: text(file['promised'])})),
    ...verdicts.filter((one) => one['promised'] !== undefined).map((one) => ({path: '', hash: text(one['promised'])})),
  ]
}

function namesOf(workspace: string, path: string): string[] {
  const file = join(workspace, path)
  if (!existsSync(file)) return []
  const bytes = readFileSync(file)
  const framed = Buffer.concat([Buffer.from(`napl-store blob v1 ${bytes.length}\n`), bytes])
  return [framed, bytes].map((each) => createHash('sha256').update(each).digest('hex'))
}

async function wrongPromises(context: Context, collected: Collected, pair: Pair): Promise<Miss[]> {
  const found = await Promise.all(
    promisedIn(parse(pair.hosted.body)).map(async ({path, hash}): Promise<Miss | undefined> => {
      const say = (what: string): Miss => ({
        check: 'promised',
        say: `${path || 'a verdict'} reads promised ${hash} ${what}`,
      })
      if (await collected.holds(hash)) return say('which the server holds')
      if (path) return namesOf(collected.workspace, path).includes(hash) ? undefined : say('which is not that file')
      const held = await context.run(context.bins.napl, ['cat-file', hash], collected.workspace)
      return held.code === 0 ? undefined : say('which the local store does not hold')
    }),
  )
  return found.filter((one) => one !== undefined)
}

async function through(context: Context, workspace: string, filter: string, body: string): Promise<string> {
  const result = await context.run(context.bins.napl, ['q', filter, '-'], workspace, body)
  if (result.code !== 0) return `unreadable: ${result.stderr.slice(0, 200)}`
  return result.stdout
}

function paths(local: unknown, hosted: unknown, at: string, found: Map<string, number>): void {
  if (JSON.stringify(local) === JSON.stringify(hosted)) return
  if (Array.isArray(local) && Array.isArray(hosted) && local.length === hosted.length) {
    local.forEach((one, index) => paths(one, hosted[index], `${at}[]`, found))
    return
  }
  if (isRecord(local) && isRecord(hosted)) {
    for (const key of Object.keys({...local, ...hosted})) paths(local[key], hosted[key], `${at}.${key}`, found)
    return
  }
  found.set(at, (found.get(at) ?? 0) + 1)
}

function differingPaths(local: string, hosted: string): string {
  const found = new Map<string, number>()
  const lines = (body: string): unknown[] => {
    try {
      return body
        .split('\n')
        .filter(Boolean)
        .map((line): unknown => JSON.parse(line))
    } catch {
      return [body]
    }
  }
  paths(lines(local), lines(hosted), '', found)
  return [...found].map(([path, count]) => `${path || '.'} x${count}`).join(', ')
}

function divergence(local: string, hosted: string): string {
  let at = 0
  while (at < local.length && local[at] === hosted[at]) at += 1
  const from = Math.max(0, at - 60)
  return `at byte ${at}: local ${JSON.stringify(local.slice(from, at + 60))} hosted ${JSON.stringify(hosted.slice(from, at + 60))}`
}

async function judge(context: Context, collected: Collected, label: string): Promise<Judged> {
  const {run, repo, bins} = context
  const {workspace} = collected
  const log = await must(run, bins.napl, ['q', '--shareable', '.history'], workspace)
  const receipts = list(JSON.parse(log.stdout))
    .map(record)
    .filter((entry) => entry['usage'] !== null)
    .map((entry) => text(entry['receipt']))
  const held = await Promise.all(receipts.map((name) => collected.holds(name)))
  const withheld = receipts.length > 0 && held.every((one) => !one)
  const count = {expressions: collected.pairs.length, identical: 0, identicalButPromised: 0, errors: 0, differ: 0}
  const misses: Miss[] = []
  for (const pair of collected.pairs) {
    const {expr, local, hosted} = pair
    const say = (check: Check, what: string) => misses.push({check, say: `${label} q ${JSON.stringify(expr)}: ${what}`})
    if (expr === '.') misses.push(...(await wrongPromises(context, collected, pair)))
    if (local.code !== 0) {
      count.errors += 1
      const exit = parse(hosted.body)['exitCode']
      if (hosted.status === 200 || exit !== local.code)
        say('error', `local exits ${local.code}, hosted answers ${hosted.status} with exitCode ${String(exit)}`)
      continue
    }
    if (hosted.status !== 200) {
      count.differ += 1
      say('differs', `hosted answers ${hosted.status}: ${hosted.body.slice(0, 200)}`)
      continue
    }
    if (hosted.body === local.stdout) {
      count.identical += 1
      continue
    }
    const marked = hosted.body.includes('"promised"')
    const shown = marked ? await through(context, workspace, UNPROMISE, hosted.body) : hosted.body
    const wanted = withheld ? await through(context, workspace, UNUSE, local.stdout) : local.stdout
    if (shown === wanted) {
      count.identicalButPromised += 1
      continue
    }
    count.differ += 1
    say('differs', `${differingPaths(wanted, shown)}; first ${divergence(wanted, shown)}`)
  }
  const golden = await through(context, workspace, '.', readFileSync(join(repo, OPENAPI_GOLDEN), 'utf8'))
  const served = await through(context, workspace, '.', collected.openapi)
  if (served !== golden)
    misses.push({check: 'openapi', say: `the served OpenAPI document: ${divergence(golden, served)}`})
  const everything = collected.pairs.find((pair) => pair.expr === '.')
  const promised = everything ? promisedIn(parse(everything.hosted.body)).length : 0
  return {misses, measured: {...count, promisedMarkers: promised, usageWithheld: withheld ? receipts.length : 0}}
}

async function forms(context: Context, collected: Collected): Promise<Json> {
  const help = await must(context.run, context.bins.napl, ['q', '--help'], context.scratch)
  const flags = list(help.body['flags']).map((flag) => text(record(flag)['name']))
  const route = record(record(record(parse(collected.openapi)['paths'])['/v1/p/{project}/q'])['get'])
  const parameters = list(route['parameters']).map((one) => record(one))
  const hosted = parameters.filter((one) => one['in'] === 'query').map((one) => text(one['name']))
  return {
    both: ['q <expression> over the canonical document, as --shareable reads it'],
    localOnly: [...flags.filter((flag) => flag !== '--shareable'), 'q <expression> -', 'q <expression> <file>'],
    hostedOnly: hosted.filter((name) => name !== 'expr').map((name) => `?${name}=`),
  }
}

async function planted(context: Context, collected: Collected, name: string): Promise<Judged> {
  const plant = PLANTS[name]
  if (!plant) return {misses: [], measured: {}}
  const change = (body: string) => {
    const changed = plant.tamper(body, collected)
    if (changed === body) throw new Error(`setup: the fault ${name} found nothing to change`)
    return changed
  }
  const pairs = collected.pairs
    .filter((pair) => pair.expr === plant.expr)
    .map((pair) => ({...pair, hosted: {...pair.hosted, body: change(pair.hosted.body)}}))
  if (plant.expr !== 'openapi' && pairs.length === 0) throw new Error(`setup: no expression ${plant.expr}`)
  const openapi = plant.expr === 'openapi' ? change(collected.openapi) : collected.openapi
  return judge(context, {...collected, pairs, openapi}, `plant ${name}`)
}

async function records(context: Context, server: Hosted): Promise<Collected> {
  const workspace = await recordsWorkspace(context.run, context.scratch, context.bins.napl)
  return collect(context, server, 'records', workspace, undefined)
}

async function faults(context: Context, server: Hosted, mode: string, name: string): Promise<void> {
  const collected = await records(context, server)
  const control = await judge(context, collected, 'control')
  for (const one of control.misses) console.log(`control miss [${one.check}] ${one.say}`)
  const names = mode === '--plant' ? [name] : Object.keys(PLANTS)
  const found: [string, {expected: Check; flagged: Check[]}][] = []
  for (const each of names) {
    const outcome = await planted(context, collected, each)
    for (const one of outcome.misses) console.log(`miss [${one.check}] ${one.say}`)
    const flagged = [...new Set(outcome.misses.map((one) => one.check))]
    found.push([each, {expected: PLANTS[each]?.check ?? 'differs', flagged}])
  }
  const unflagged = found.filter(([, one]) => !one.flagged.includes(one.expected)).map(([each]) => each)
  const metrics = {control: control.misses.length === 0 ? 'pass' : 'fail', faults: Object.fromEntries(found)}
  const bin = context.bins.napl
  if (mode === '--plant') {
    if (unflagged.length > 0) return emit(bin, 'pass', `the planted fault ${name} was not reported`, metrics)
    return emit(bin, 'fail', `planted ${name}: ${found[0]?.[1].flagged.join(', ')}`, metrics)
  }
  if (unflagged.length > 0) return emit(bin, 'fail', `not reported: ${unflagged.join(', ')}`, metrics)
  if (control.misses.length > 0)
    return emit(bin, 'cannot-decide', 'infra: the control run is not clean, so a flag proves nothing', metrics)
  emit(bin, 'pass', null, metrics)
}

async function gate(context: Context, server: Hosted): Promise<void> {
  const started = Date.now()
  const seconds = () => Math.round((Date.now() - started) / 1000)
  const attempt = async (label: string, task: () => Promise<Collected>) => {
    try {
      const collected = await task()
      const judged = await judge(context, collected, label)
      console.log(`${label}: ${judged.misses.length === 0 ? 'pass' : 'fail'} at ${seconds()} s`)
      for (const one of judged.misses) console.log(`${label} miss [${one.check}] ${one.say}`)
      return {label, collected, ...judged, reason: ''}
    } catch (error) {
      const reason = `infra: ${error instanceof Error ? error.message : String(error)}`.slice(0, 500)
      console.log(`${label}: cannot-decide at ${seconds()} s ${reason}`)
      return {label, collected: undefined, misses: [], measured: {}, reason}
    }
  }
  const done = await Promise.all([
    attempt('records', () => records(context, server)),
    attempt('whole-file-claim', async () => {
      const workspace = await wholeClaimWorkspace(context.run, context.scratch, context.bins.napl)
      return collect(context, server, 'whole', workspace, undefined)
    }),
    attempt('own-store', async () => {
      const workspace = await ownWorkspace(context.run, context.scratch, context.repo)
      return collect(context, server, 'own', workspace, OWN)
    }),
  ])
  const misses = done.flatMap((one) => one.misses)
  const reachable = done.find((one) => one.collected)?.collected
  const metrics = {
    workspaces: Object.fromEntries(
      done.map((one) => [
        one.label,
        {
          ...one.measured,
          ...(one.reason ? {reason: one.reason} : {}),
          ...(one.misses.length > 0 ? {misses: one.misses.slice(0, 8).map((miss) => miss.say.slice(0, 500))} : {}),
        },
      ]),
    ),
    ...(reachable ? {subcommands: await forms(context, reachable)} : {}),
    seconds: seconds(),
    notCovered: NOT_COVERED,
  }
  if (misses.length > 0) {
    const checks = [...new Set(misses.map((one) => one.check))].toSorted().join(', ')
    return emit(context.bins.napl, 'fail', `${misses.length} misses: ${checks}`, metrics)
  }
  const undecided = done.find((one) => one.reason)
  if (undecided) return emit(context.bins.napl, 'cannot-decide', undecided.reason, metrics)
  emit(context.bins.napl, 'pass', null, metrics)
}

async function main(): Promise<void> {
  const env = (name: string) => (process.env[name] ? resolve(process.env[name] ?? '') : '')
  const [mode, name] = process.argv.slice(2)
  if (mode === '--plant' && !(name && name in PLANTS)) {
    console.error(`q-parity.ts: unknown fault ${name ?? ''}; one of ${Object.keys(PLANTS).join(', ')}`)
    process.exitCode = 2
    return
  }
  const bins: Bins = {napl: env('NAPL_BIN'), sync: env('NAPL_SYNC_BIN'), api: env('NAPL_SYNC_API_BIN')}
  if (!executable(bins.napl)) return emit(bins.napl, 'cannot-decide', 'sut-absent: NAPL_BIN', {})
  if (!executable(bins.sync)) return emit(bins.napl, 'cannot-decide', 'sut-absent: NAPL_SYNC_BIN', {})
  if (!executable(bins.api)) return emit(bins.napl, 'cannot-decide', 'sut-absent: NAPL_SYNC_API_BIN', {})
  const tool = ['git', 'initdb', 'pg_ctl', 'createdb'].find((one) => !onPath(one))
  if (tool) return emit(bins.napl, 'cannot-decide', `tool-absent:${tool}`, {})
  const repo = resolve(dirname(import.meta.filename), '../..')
  const scratch = mkdtempSync(join(tmpdir(), 'napl-q-parity-'))
  const context: Context = {run: runner(scratch), scratch, repo, bins}
  let server: Hosted | undefined
  try {
    server = await serve(context.run, scratch, bins.api)
    if (mode) await faults(context, server, mode, name ?? '')
    else await gate(context, server)
  } catch (error) {
    emit(
      bins.napl,
      'cannot-decide',
      `infra: ${error instanceof Error ? error.message : String(error)}`.slice(0, 500),
      {},
    )
  } finally {
    await server?.stop()
    rmSync(scratch, {recursive: true, force: true, maxRetries: 10, retryDelay: 500})
  }
}

await main()
