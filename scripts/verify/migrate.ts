import {chmodSync, mkdirSync, mkdtempSync, rmSync} from 'node:fs'
import {tmpdir} from 'node:os'
import {dirname, join, resolve} from 'node:path'
import {
  battery,
  FIRST_WRITE,
  guarded,
  merged,
  untouched,
  type Check,
  type Context,
  type Judged,
  type Miss,
} from './migrate-checks.ts'
import {endOnSignals, timed} from './migrate-processes.ts'
import {chainStore, moduleParts, openBranchRepository, ownStore, stitched} from './migrate-stores.ts'
import {executable, onPath} from './retention-erasure-lib.ts'
import {put, runner, type Json} from './version-skew-lib.ts'

type Status = 'pass' | 'fail' | 'cannot-decide'
type Outcome = {verdict: Status; misses: Miss[]; seconds: number; measured?: Json; reason?: string}
type Plant = {check: Check; on: 'chain' | 'branch' | 'guard'; body: string; seconds?: number}

const CHAIN = 7
const SIZES = [50, 200]
const CALL_SECONDS = 140
const NOT_COVERED = [
  'napl q history is compared as napl q .history; the transition ids of napl log are compared too',
  'case (c): one merge direction, main into the open branch; version-skew.sh covers the other two',
  'the bridge release and the older binaries are V-33 and V-49',
]

const PLANTS: Record<string, Plant> = {
  'migrate-exits-1': {check: 'exit', on: 'chain', body: '[ "$1" != migrate ] || { "$real" "$@"; exit 1; }'},
  'nothing-migrated': {
    check: 'contract',
    on: 'chain',
    body: `[ "$1" != migrate ] || { printf '{"contract":5,"napl":"^0.1.0","v":1}\\n' >.napl/requires.json; printf '{"outcome":"migrated"}\\n'; exit 0; }
[ "$1" != recover ] || exit 0`,
  },
  'first-write-differs': {
    check: 'same-store',
    on: 'chain',
    body: '[ "$1" != recover ] || { "$real" "$@" || exit; mkdir -p .napl/store/notes; echo planted >.napl/store/notes/planted; exit 0; }',
  },
  'fsck-fails': {check: 'fsck', on: 'chain', body: '[ "$1" != fsck ] || ! migrated || exit 25'},
  'history-entry-lost': {
    check: 'history',
    on: 'chain',
    body: `[ "$1 $2" != 'q .history' ] || ! migrated || exec "$real" q '.history[1:]'`,
  },
  'module-state-restamped': {
    check: 'restamp',
    on: 'chain',
    body: `[ "$1" != show ] || ! migrated || { "$real" "$@" | sed 's/"inputKey":"/"inputKey":"0/g'; exit 0; }`,
  },
  'reads-contract-version-changed': {
    check: 'contract-version-changed',
    on: 'chain',
    body: `[ "$1" != status ] || ! migrated || { "$real" "$@" | sed 's/source-changed/contract-version-changed/g'; exit 0; }`,
  },
  'source-change-forgotten': {
    check: 'source-changed',
    on: 'chain',
    body: `[ "$1" != status ] || ! migrated || { "$real" "$@" | sed 's/source-changed/planted-clean/g'; exit 0; }`,
  },
  'second-run-writes': {
    check: 'second-run',
    on: 'chain',
    body: '[ "$1" != migrate ] || ! migrated || echo again >>.napl/store/notes/planted-again',
  },
  'code-changed': {
    check: 'code-changed',
    on: 'chain',
    body: `[ "$1" != migrate ] || migrated || printf '\\n' >>crates/m000/src/api.rs`,
  },
  'old-object-rewritten': {
    check: 'object-rewritten',
    on: 'chain',
    body: `[ "$1" != migrate ] || migrated || { "$real" "$@" || exit; sed -i 's/The m000\\./The m999./g' .napl/store/objects/pack/*.naplpack; exit 0; }`,
  },
  'merge-drops-a-side': {
    check: 'merge',
    on: 'branch',
    body: '[ "$1 $2" != \'merge --repair-head\' ] || { git show HEAD:.napl/store/HEAD >.napl/store/HEAD; exit 0; }',
  },
  'side-file-removed': {
    check: 'beside-store',
    on: 'chain',
    body: '[ "$1" != migrate ] || { "$real" "$@" || exit; rm -rf .napl/mapl; exit 0; }',
  },
  'first-write-changes-a-side-file': {
    check: 'beside-store',
    on: 'chain',
    body: '[ "$1" != recover ] || { "$real" "$@" || exit; echo planted >>.napl/ir/m000.yaml; exit 0; }',
  },
  'prompt-path-wrong': {
    check: 'prompt-path',
    on: 'chain',
    body: `[ "$1" != show ] || ! migrated || { "$real" "$@" | sed 's|"promptPath":"|"promptPath":"wrong/|g'; exit 0; }`,
  },
  'napl-runs-out-of-time': {
    check: 'out-of-time',
    on: 'guard',
    body: '[ "$1" != migrate ] || exec sleep 60',
    seconds: 3,
  },
  'repository-store-written': {
    check: 'repository-store',
    on: 'guard',
    body: '[ "$1" != migrate ] || { echo planted >.napl/planted; exit 0; }',
  },
}

function emit(bin: string, status: Status, reason: string | null, metrics: Json): void {
  const rev = process.env['NAPL_REV'] || null
  const thresholds = {
    migrateExit: 0,
    fsckExit: 0,
    massRestamp: 0,
    contractVersionChanged: 0,
    syntheticModules: [CHAIN, ...SIZES],
  }
  console.log(
    JSON.stringify({v: 1, rig: 'V-11', status, reason, metrics, thresholds, sut: {bin: bin || null, rev}, seed: null}),
  )
  process.exitCode = status === 'pass' ? 0 : status === 'fail' ? 1 : 3
}

async function attempt(label: string, started: number, task: () => Promise<Judged>): Promise<Outcome> {
  const seconds = () => Math.round((Date.now() - started) / 1000)
  try {
    const {misses, measured} = await task()
    const outcome: Outcome = {verdict: misses.length === 0 ? 'pass' : 'fail', misses, seconds: seconds(), measured}
    console.log(`${label}: ${outcome.verdict} at ${outcome.seconds} s`)
    for (const one of misses) console.log(`${label} miss [${one.check}] ${one.say}`)
    return outcome
  } catch (error) {
    const said = error instanceof Error ? error.message : String(error)
    const reason = (said.startsWith('reference-absent') ? said : `infra: ${said}`).slice(0, 400)
    console.log(`${label}: cannot-decide at ${seconds()} s ${reason}`)
    return {verdict: 'cannot-decide', misses: [], seconds: seconds(), reason}
  }
}

async function oldReason(context: Context, old: string): Promise<string> {
  if (!executable(old)) return 'sut-absent: NAPL_OLD_BIN (ci-old-napl.sh builds it)'
  const help = await context.run(old, ['init', '--help'], context.scratch)
  const contract = help.body['contractVersion']
  return contract === 4 ? '' : `reference-absent: NAPL_OLD_BIN writes contract ${String(contract)}, not 4`
}

async function standIn(context: Context, name: string): Promise<Context> {
  const body = PLANTS[name]?.body ?? ''
  const real = context.napl.replaceAll("'", "'\\''")
  const path = join(context.scratch, 'standins', name)
  put(
    context.scratch,
    `standins/${name}`,
    `#!/usr/bin/env bash\nreal='${real}'\nmigrated() { grep -q '"contract":5' .napl/requires.json 2>/dev/null; }\n${body}\nexec "$real" "$@"\n`,
  )
  chmodSync(path, 0o755)
  return {...context, napl: path}
}

type Branches = Awaited<ReturnType<typeof openBranchRepository>>
type Fixtures = {chain: () => Promise<string>; branch: () => Promise<Branches>}

async function planted(context: Context, made: Fixtures, name: string): Promise<Miss[]> {
  const {on, seconds} = PLANTS[name] ?? {}
  const faulty = await standIn(seconds ? {...context, run: timed(runner(context.scratch), seconds)} : context, name)
  if (on === 'guard') {
    const root = join(context.scratch, 'guard')
    put(root, '.napl/store/HEAD', 'held\n')
    return guarded(root, async () => {
      await faulty.run(faulty.napl, ['migrate'], root)
    })
  }
  if (on === 'branch') return (await merged(faulty, (await made.branch()).origin, name)).misses
  return (await battery(faulty, await made.chain(), name)).misses
}

function once<T>(make: () => Promise<T>): () => Promise<T> {
  let made: Promise<T> | undefined
  return () => (made ??= make())
}

function fixtures(context: Context, old: string): Fixtures {
  return {
    chain: once(() => chainStore(context, old, CHAIN)),
    branch: once(() => openBranchRepository(context, old)),
  }
}

async function selfTest(context: Context, old: string): Promise<void> {
  const made = fixtures(context, old)
  const control = await attempt('control', Date.now(), async () => battery(context, await made.chain(), 'control'))
  const branch = await attempt('control-merge', Date.now(), async () =>
    merged(context, (await made.branch()).origin, 'control-merge'),
  )
  const flagged = await Promise.all(
    Object.entries(PLANTS).map(async ([name, plant]) => {
      const outcome = await attempt(`plant ${name}`, Date.now(), async () => ({
        misses: await planted(context, made, name),
        measured: {},
      }))
      const reported =
        plant.check === 'out-of-time'
          ? outcome.verdict === 'cannot-decide' && (outcome.reason ?? '').includes('ran out of time')
          : outcome.misses.some((one) => one.check === plant.check)
      return [name, {expected: plant.check, flagged: reported, verdict: outcome.verdict}] as const
    }),
  )
  const unclean = [control, branch].filter((one) => one.verdict !== 'pass')
  const unreported = flagged.filter(([, one]) => !one.flagged)
  const unflagged = unreported.filter(([, one]) => one.verdict !== 'cannot-decide').map(([name]) => name)
  const untried = unreported.filter(([, one]) => one.verdict === 'cannot-decide').map(([name]) => name)
  const metrics = {selfTest: Object.fromEntries(flagged), control: control.verdict, controlMerge: branch.verdict}
  if (unflagged.length > 0) return emit(context.napl, 'fail', `not reported: ${unflagged.join(', ')}`, metrics)
  if (untried.length > 0) return emit(context.napl, 'cannot-decide', `infra: not tried: ${untried.join(', ')}`, metrics)
  if (unclean.length > 0)
    return emit(context.napl, 'cannot-decide', 'infra: the control run is not clean, so a flag proves nothing', metrics)
  emit(context.napl, 'pass', null, metrics)
}

async function onePlant(context: Context, old: string, name: string): Promise<void> {
  const misses = await planted(context, fixtures(context, old), name)
  for (const one of misses) console.log(`miss [${one.check}] ${one.say}`)
  const checks = [...new Set(misses.map((one) => one.check))].toSorted()
  const metrics = {planted: name, expected: PLANTS[name]?.check, flagged: checks}
  if (misses.length === 0) return emit(context.napl, 'pass', `the planted fault ${name} was not reported`, metrics)
  emit(context.napl, 'fail', `planted ${name}: ${checks.join(', ')}`, metrics)
}

async function gate(context: Context, old: string, repo: string, pr: boolean): Promise<void> {
  const started = Date.now()
  const missing = await oldReason(context, old)
  const skipped = async (): Promise<Outcome> => ({verdict: 'cannot-decide', misses: [], seconds: 0, reason: missing})
  const parts: Record<string, Promise<Outcome>> = {}
  let own: Json = {}
  const made: ReturnType<typeof moduleParts> = []
  const repository = guarded(repo, async () => {
    if (!pr)
      parts['a-own-store'] = attempt('a-own-store', started, async () => {
        const store = await ownStore(context, repo)
        own = {commit: store.commit, restoredFromToday: store.restored}
        const [moved, today] = await Promise.all([
          battery(context, store.workspace, 'own'),
          untouched(context, store.today, 'own'),
        ])
        return {misses: [...moved.misses, ...today.misses], measured: {...moved.measured, ...own, ...today.measured}}
      })
    if (missing) {
      for (const name of [CHAIN, ...SIZES].map((size) => `b-synthetic-${size}`)) parts[name] = skipped()
      parts['c-open-branch'] = skipped()
    } else {
      parts[`b-synthetic-${CHAIN}`] = attempt(`b-synthetic-${CHAIN}`, started, async () =>
        battery(context, await chainStore(context, old, CHAIN), `synthetic-${CHAIN}`),
      )
      made.push(...moduleParts(context, old, Math.max(...SIZES)))
      for (const one of made) one.catch(() => undefined)
      for (const size of SIZES)
        parts[`b-synthetic-${size}`] = attempt(`b-synthetic-${size}`, started, async () =>
          battery(context, await stitched(context, made.slice(0, size)), `synthetic-${size}`),
        )
      parts['c-open-branch'] = attempt('c-open-branch', started, async () => {
        const branches = await openBranchRepository(context, old)
        const [alone, joined] = await Promise.all([
          battery(context, branches.open, 'open-branch'),
          merged(context, branches.origin, 'open-branch'),
        ])
        return {misses: [...alone.misses, ...joined.misses], measured: {...alone.measured, merge: joined.measured}}
      })
    }
    await Promise.all(Object.values(parts))
    await Promise.allSettled(made)
  })
  const written = await repository
  const done = await Promise.all(Object.entries(parts).map(async ([name, one]) => [name, await one] as const))
  const misses = [...written, ...done.flatMap(([, one]) => one.misses)]
  for (const one of written) console.log(`miss [${one.check}] ${one.say}`)
  const undecided = done.filter(([, one]) => one.verdict === 'cannot-decide')
  const metrics = {
    parts: Object.fromEntries(
      done.map(([name, one]) => [
        name,
        {
          verdict: one.verdict,
          seconds: one.seconds,
          ...(one.reason ? {reason: one.reason} : {}),
          ...(one.misses.length > 0 ? {misses: one.misses.map((each) => each.say.slice(0, 300))} : {}),
          ...(one.measured ? {measured: one.measured} : {}),
        },
      ]),
    ),
    repositoryStoreUnchanged: written.length === 0,
    firstWrite: FIRST_WRITE,
    notCovered: pr
      ? [...NOT_COVERED, 'part (a), napl’s own store, is the Gate tier and does not run with --pr']
      : NOT_COVERED,
  }
  if (misses.length > 0) {
    const checks = [...new Set(misses.map((one) => one.check))].toSorted().join(', ')
    return emit(context.napl, 'fail', `${misses.length} misses: ${checks}`, metrics)
  }
  const first = undecided[0]
  if (first) return emit(context.napl, 'cannot-decide', first[1].reason ?? 'infra', metrics)
  emit(context.napl, 'pass', null, metrics)
}

async function main(): Promise<void> {
  const env = (name: string) => (process.env[name] ? resolve(process.env[name] ?? '') : '')
  const [mode, name] = process.argv.slice(2)
  if (mode === '--plant' && !(name && name in PLANTS)) {
    console.error(`migrate.ts: unknown fault ${name ?? ''}; one of ${Object.keys(PLANTS).join(', ')}`)
    process.exitCode = 2
    return
  }
  const napl = env('NAPL_BIN')
  if (!executable(napl)) return emit(napl, 'cannot-decide', 'sut-absent', {})
  const tool = ['git', 'tar', 'bash', 'sed', 'grep', 'timeout', 'ps'].find((one) => !onPath(one))
  if (tool) return emit(napl, 'cannot-decide', `tool-absent:${tool}`, {})
  const repo = resolve(dirname(import.meta.filename), '../..')
  mkdirSync(tmpdir(), {recursive: true})
  const scratch = mkdtempSync(join(tmpdir(), 'napl-migrate-'))
  const context: Context = {run: timed(runner(scratch), CALL_SECONDS), scratch, napl}
  const remove = () => rmSync(scratch, {recursive: true, force: true, maxRetries: 10, retryDelay: 500})
  endOnSignals((signal) => {
    remove()
    emit(napl, 'cannot-decide', `infra: stopped by ${signal}`, {})
  })
  const old = env('NAPL_OLD_BIN')
  try {
    if (mode === '--self-test' || mode === '--plant') {
      const missing = await oldReason(context, old)
      if (missing) return emit(napl, 'cannot-decide', missing, {})
      return mode === '--self-test' ? await selfTest(context, old) : await onePlant(context, old, name ?? '')
    }
    await gate(context, old, repo, mode === '--pr')
  } catch (error) {
    emit(napl, 'cannot-decide', `infra: ${error instanceof Error ? error.message : String(error)}`.slice(0, 400), {})
  } finally {
    remove()
  }
}

await main()
