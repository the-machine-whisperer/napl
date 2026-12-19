import {readFileSync} from 'node:fs'
import {join} from 'node:path'
import process from 'node:process'
import {fileURLToPath} from 'node:url'
import {parseArgs, type ParseArgsOptionsConfig} from 'node:util'
import {runCampaign, type CampaignResult} from './campaign.ts'
import {
  S3_BUCKET,
  S3_SECRET,
  S3_USER,
  PG_DB,
  PG_PASSWORD,
  PG_USER,
  compose,
  composePort,
  dockerAvailable,
  minioReady,
  postgresReady,
  readAuditFromPostgres,
  restartPostgres,
} from './compose.ts'
import {makeApiControl, waitForHttp, type ApiControl} from './faults.ts'
import {gitAvailable} from './git.ts'
import {CRASH_KINDS, type CrashKind, type Invariant} from './kinds.ts'
import {runSelfTest, SELF_TEST_CORRECT_CYCLES} from './self-test.ts'
import {emit, type Status, type Summary} from './summary.ts'
import {errorText, ensureDir, isRecord, log} from './util.ts'
import {bridgeAvailable} from './wire.ts'

const REPO_ROOT = fileURLToPath(new URL('../../../', import.meta.url))

const BRIDGE_ABSENT_REASON = 'tool-absent:napl-bench'

const USAGE = `usage: node --experimental-strip-types scripts/verify/sync-cas/run.ts [options]

  --api <url>            base URL of the sync API under test (I-09). Absent: cannot-decide/sut-absent, exit 3
  --api-cmd <command>    shell command that starts the API; the rig owns the process so it can kill -9 and restart it
  --cycles <n>           cycles to run (default 200)
  --clients <n>          clients per project (default 2, so 4 clients over 2 projects)
  --seed <n>             seed of the cycle plans and fault timings (default 1)
  --blackhole-ms <n>     length of the network blackhole (default 10000)
  --timeout-ms <n>       request timeout of a client (default 3000)
  --deadline-ms <n>      time a client may spend on one run before it gives up (default 90000)
  --crashes <list>       comma list of client, api, postgres, blackhole (default all four)
  --work <dir>           scratch directory (default target/rigs/sync-cas under the repository root)
  --compose <up|skip>    start Postgres and MinIO with docker compose (default up)
  --compose-down         run docker compose down -v when the run ends
  --audit-sql <file>     SQL returning one JSON array of audit rows, with {project} as a placeholder
  --sut-bin <path>       recorded in the summary line
  --sut-rev <sha>        recorded in the summary line
  --self-test            run the checker against the in-rig correct and lossy fakes
  --help                 print this text to stderr

The last line of stdout is one JSON summary line (Z-2). Exit codes: 0 pass, 1 fail, 2 usage error, 3 cannot-decide.`

type Options = {
  api: string | null
  apiCmd: string | null
  cycles: number
  clients: number
  seed: number
  blackholeMs: number
  timeoutMs: number
  deadlineMs: number
  crashes: CrashKind[]
  work: string
  compose: 'up' | 'skip'
  composeDown: boolean
  auditSql: string | null
  sutBin: string | null
  sutRev: string | null
  selfTest: boolean
  help: boolean
}

type Services = {pgPort: string; s3Port: string}

type Outcome<T> = {ok: true; value: T} | {ok: false; exit: number}

const PROJECTS = ['rig-p1', 'rig-p2']

const ZERO_THRESHOLDS = {
  lost_transitions: 0,
  losing_cas_not_409: 0,
  changed_state_on_409: 0,
  heads_not_in_git: 0,
  audit_mismatches: 0,
  non_fast_forward_moves: 0,
  store_integrity_failures: 0,
}

const NAMED_METRICS: Record<string, Invariant[]> = {
  lost_transitions: ['lost-transition'],
  losing_cas_not_409: ['losing-cas-not-409'],
  changed_state_on_409: ['409-changed-state'],
  heads_not_in_git: ['head-not-in-git'],
  audit_mismatches: ['audit-ref-move-mismatch'],
  non_fast_forward_moves: ['non-fast-forward-move'],
  store_integrity_failures: ['store-integrity', 'q-mismatch'],
}

const OPTION_SPEC = {
  api: {type: 'string'},
  'api-cmd': {type: 'string'},
  cycles: {type: 'string'},
  clients: {type: 'string'},
  seed: {type: 'string'},
  'blackhole-ms': {type: 'string'},
  'timeout-ms': {type: 'string'},
  'deadline-ms': {type: 'string'},
  crashes: {type: 'string'},
  work: {type: 'string'},
  compose: {type: 'string'},
  'compose-down': {type: 'boolean'},
  'audit-sql': {type: 'string'},
  'sut-bin': {type: 'string'},
  'sut-rev': {type: 'string'},
  'self-test': {type: 'boolean'},
  help: {type: 'boolean'},
} satisfies ParseArgsOptionsConfig

function integerOption(raw: string | undefined, fallback: number, name: string, minimum: number): number {
  const value = raw === undefined ? fallback : Number(raw)
  if (!Number.isInteger(value) || value < minimum) throw new Error(`${name} must be an integer of at least ${minimum}`)
  return value
}

function crashList(text: string | undefined): CrashKind[] {
  const names = (text ?? CRASH_KINDS.join(',')).split(',').map((part) => part.trim())
  return names.map((name) => {
    const kind = CRASH_KINDS.find((candidate) => candidate === name)
    if (kind === undefined) throw new Error(`unknown crash kind ${name}`)
    return kind
  })
}

function composeMode(text: string | undefined): 'up' | 'skip' {
  if (text === undefined || text === 'up') return 'up'
  if (text === 'skip') return 'skip'
  throw new Error('--compose takes up or skip')
}

function orNull(value: string | undefined): string | null {
  return value ?? null
}

function trimUrl(value: string | undefined): string | null {
  return value === undefined ? null : value.replace(/\/+$/, '')
}

function readOptionalFile(file: string | undefined): string | null {
  return file === undefined ? null : readFileSync(file, 'utf8').trim()
}

function parseOptions(argv: string[]): Options {
  const {values} = parseArgs({args: argv, strict: true, options: OPTION_SPEC})
  return {
    api: trimUrl(values['api']),
    apiCmd: orNull(values['api-cmd']),
    cycles: integerOption(values['cycles'], 200, '--cycles', 1),
    clients: integerOption(values['clients'], 2, '--clients', 1),
    seed: integerOption(values['seed'], 1, '--seed', 0),
    blackholeMs: integerOption(values['blackhole-ms'], 10000, '--blackhole-ms', 1),
    timeoutMs: integerOption(values['timeout-ms'], 3000, '--timeout-ms', 1),
    deadlineMs: integerOption(values['deadline-ms'], 90000, '--deadline-ms', 1),
    crashes: crashList(values['crashes']),
    work: values['work'] ?? join(REPO_ROOT, 'target', 'rigs', 'sync-cas'),
    compose: composeMode(values['compose']),
    composeDown: values['compose-down'] === true,
    auditSql: readOptionalFile(values['audit-sql']),
    sutBin: orNull(values['sut-bin']),
    sutRev: orNull(values['sut-rev']),
    selfTest: values['self-test'] === true,
    help: values['help'] === true,
  }
}

function summary(
  options: Options,
  status: Status,
  reason: string | null,
  metrics: Record<string, unknown>,
  thresholds: Record<string, unknown>,
): Summary {
  const lost = status !== 'cannot-decide' && !bridgeAvailable()
  return {
    v: 1,
    rig: 's19',
    status: lost ? 'cannot-decide' : status,
    reason: lost ? BRIDGE_ABSENT_REASON : reason,
    metrics,
    thresholds,
    sut: {bin: options.sutBin, rev: options.sutRev},
    seed: options.seed,
  }
}

function undecided(options: Options, reason: string): number {
  return emit(summary(options, 'cannot-decide', reason, {}, ZERO_THRESHOLDS))
}

async function selfTest(options: Options): Promise<number> {
  if (!bridgeAvailable()) return undecided(options, BRIDGE_ABSENT_REASON)
  ensureDir(options.work)
  const report = await runSelfTest({workDir: options.work, seed: options.seed, log})
  const thresholds = {
    checker_cases_failed: 0,
    lossy_fakes_missed: 0,
    correct_fake_cycles: SELF_TEST_CORRECT_CYCLES,
    correct_fake_crash_kinds: CRASH_KINDS.length,
  }
  return emit(summary(options, report.passed ? 'pass' : 'fail', report.reason, report.metrics, thresholds))
}

function apiEnv(services: Services): NodeJS.ProcessEnv {
  return {
    ...process.env,
    SYNC_CAS_DATABASE_URL: `postgres://${PG_USER}:${PG_PASSWORD}@${services.pgPort}/${PG_DB}`,
    SYNC_CAS_S3_ENDPOINT: `http://${services.s3Port}`,
    SYNC_CAS_S3_BUCKET: S3_BUCKET,
    SYNC_CAS_S3_ACCESS_KEY: S3_USER,
    SYNC_CAS_S3_SECRET_KEY: S3_SECRET,
  }
}

function isNumberEntry(entry: [string, unknown]): entry is [string, number] {
  return typeof entry[1] === 'number'
}

function violationsOf(result: CampaignResult): Record<string, number> {
  const raw = result.metrics['violations']
  return isRecord(raw) ? Object.fromEntries(Object.entries(raw).filter(isNumberEntry)) : {}
}

function namedMetrics(result: CampaignResult): Record<string, number> {
  const counts = violationsOf(result)
  const total = (kinds: Invariant[]): number => kinds.reduce((sum, kind) => sum + (counts[kind] ?? 0), 0)
  return Object.fromEntries(Object.entries(NAMED_METRICS).map(([name, kinds]) => [name, total(kinds)]))
}

function needsApiCmd(options: Options): boolean {
  return options.crashes.includes('api') && options.apiCmd === null
}

function preflight(options: Options): number | null {
  if (!gitAvailable()) return undecided(options, 'tool-absent:git')
  if (!bridgeAvailable()) return undecided(options, BRIDGE_ABSENT_REASON)
  if (!dockerAvailable()) return undecided(options, 'tool-absent:docker')
  if (!needsApiCmd(options)) return null
  process.stderr.write('the api crash needs --api-cmd so the rig can kill -9 and restart the API\n')
  return 2
}

async function composeUp(options: Options): Promise<string | null> {
  if (options.compose === 'skip') return null
  const up = await compose(['up', '--wait'])
  return up.status === 0 ? null : `infra: docker compose up --wait failed: ${up.stderr.trim().slice(-200)}`
}

async function servicesHealthy(): Promise<boolean> {
  return (await postgresReady()) && (await minioReady())
}

async function discoverServices(): Promise<Services | null> {
  const pgPort = await composePort('postgres', 5432)
  const s3Port = await composePort('minio', 9000)
  if (pgPort === null || s3Port === null) return null
  return (await servicesHealthy()) ? {pgPort, s3Port} : null
}

async function startServices(options: Options): Promise<Outcome<Services>> {
  const failed = await composeUp(options)
  if (failed !== null) return {ok: false, exit: undecided(options, failed)}
  const services = await discoverServices()
  if (services === null) return {ok: false, exit: undecided(options, 'infra: postgres or minio is not healthy')}
  return {ok: true, value: services}
}

function readyUrlOf(api: string): string {
  return `${api}/v1/p/${PROJECTS[0]}/refs`
}

async function startOwnedApi(
  options: Options,
  api: string,
  services: Services,
  command: string,
): Promise<Outcome<ApiControl>> {
  const control = makeApiControl({
    command,
    args: [],
    shell: true,
    env: apiEnv(services),
    logFile: join(options.work, 'api.log'),
    readyUrl: readyUrlOf(api),
    readyTimeoutMs: 60000,
  })
  try {
    await control.start()
    return {ok: true, value: control}
  } catch (error) {
    return {ok: false, exit: undecided(options, `sut-absent: ${errorText(error)}`)}
  }
}

async function startApi(options: Options, api: string, services: Services): Promise<Outcome<ApiControl | null>> {
  ensureDir(options.work)
  if (options.apiCmd !== null) return startOwnedApi(options, api, services, options.apiCmd)
  if (await waitForHttp(readyUrlOf(api), 5000)) return {ok: true, value: null}
  return {ok: false, exit: undecided(options, `sut-absent: ${api} did not answer`)}
}

async function drive(options: Options, api: string, control: ApiControl | null): Promise<number> {
  const result = await runCampaign({
    label: 'sync-cas',
    api,
    projects: PROJECTS,
    clientsPerProject: options.clients,
    cycles: options.cycles,
    seed: options.seed,
    probes: true,
    crashKinds: options.crashes,
    blackholeMs: options.blackholeMs,
    timeoutMs: options.timeoutMs,
    deadlineMs: options.deadlineMs,
    workDir: options.work,
    apiControl: control,
    restartDb: restartPostgres,
    readAudit: (project) => readAuditFromPostgres(project, options.auditSql),
    log,
  })
  return emit(
    summary(options, result.status, result.reason, {...result.metrics, ...namedMetrics(result)}, ZERO_THRESHOLDS),
  )
}

async function finishRun(options: Options, api: string, control: ApiControl | null): Promise<number> {
  try {
    return await drive(options, api, control)
  } finally {
    await control?.stop()
    if (options.composeDown) await compose(['down', '-v'])
  }
}

async function realRun(options: Options, api: string): Promise<number> {
  const blocked = preflight(options)
  if (blocked !== null) return blocked
  const services = await startServices(options)
  if (!services.ok) return services.exit
  const started = await startApi(options, api, services.value)
  if (!started.ok) return started.exit
  return finishRun(options, api, started.value)
}

async function dispatch(options: Options): Promise<number> {
  if (options.help) return printUsage()
  if (options.selfTest) return selfTest(options)
  return options.api === null ? undecided(options, 'sut-absent') : realRun(options, options.api)
}

function printUsage(): number {
  process.stderr.write(`${USAGE}\n`)
  return 0
}

async function main(argv: string[]): Promise<number> {
  try {
    return await dispatch(parseOptions(argv))
  } catch (error) {
    process.stderr.write(`${errorText(error)}\n${USAGE}\n`)
    return 2
  }
}

function infraSummary(error: unknown): Summary {
  const options: Options = {
    api: null,
    apiCmd: null,
    cycles: 0,
    clients: 0,
    seed: 0,
    blackholeMs: 0,
    timeoutMs: 0,
    deadlineMs: 0,
    crashes: [],
    work: '',
    compose: 'skip',
    composeDown: false,
    auditSql: null,
    sutBin: null,
    sutRev: null,
    selfTest: false,
    help: false,
  }
  return summary(options, 'cannot-decide', `infra: ${errorText(error)}`, {}, ZERO_THRESHOLDS)
}

main(process.argv.slice(2)).then(
  (code) => process.exit(code),
  (error: unknown) => {
    process.stderr.write(`${errorText(error)}\n`)
    process.exit(emit(infraSummary(error)))
  },
)
