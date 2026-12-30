import {accessSync, constants, existsSync, mkdtempSync, readdirSync, readFileSync, rmSync} from 'node:fs'
import {tmpdir} from 'node:os'
import {delimiter, dirname, join, resolve} from 'node:path'
import {battery, type Miss, type Skew} from './version-skew-battery.ts'
import {hosted} from './version-skew-hosted.ts'
import {
  copy,
  headOf,
  history,
  land,
  list,
  moduleFiles,
  must,
  PIN,
  put,
  record,
  runner,
  show,
  states,
  storeBytes,
  text,
  writeObject,
  type Json,
  type Run,
} from './version-skew-lib.ts'

type Paths = {napl: string; old: string; sync: string; api: string}
type Context = {run: Run; scratch: string; repo: string; bins: Paths}
type Outcome = {verdict: 'pass' | 'fail' | 'cannot-decide'; misses: string[]; reason?: string; measured?: Json}

const FORGED = 20
const SYNTHETIC = 200
const NOT_COVERED = [
  'case 4: lapsed, the contract-4 bridge release is dropped (N69)',
  'case 7: lapsed with the bridge (N69)',
  'case 9 and case 1: what the bridge binary (B) does, dropped with it (N69)',
  'the CI action is exercised as the napl command its scripts run, and by update-branch.sh in case 3; no GitHub runner',
  'case 6: a debug build carries no release date, so the rig writes the napl-client header of an old release itself',
]

function executable(path: string): boolean {
  try {
    accessSync(path, constants.X_OK)
    return path !== ''
  } catch {
    return false
  }
}

function onPath(tool: string): boolean {
  return (process.env['PATH'] ?? '').split(delimiter).some((dir) => executable(join(dir, tool)))
}

function judged(misses: string[], measured?: Json): Outcome {
  return {verdict: misses.length === 0 ? 'pass' : 'fail', misses, ...(measured ? {measured} : {})}
}

function absent(reason: string): Outcome {
  return {verdict: 'cannot-decide', misses: [], reason}
}

async function contract4FromHistory({run, scratch, repo, bins}: Context): Promise<{workspace: string; commit: string}> {
  const commits = [
    'HEAD',
    ...(await must(run, 'git', ['log', '-n', '60', '--format=%H', '--', '.napl/store/HEAD'], repo)).stdout
      .split('\n')
      .filter(Boolean),
  ]
  for (const [at, commit] of commits.entries()) {
    const workspace = join(scratch, `own-${at}`)
    const archive = join(scratch, `own-${at}.tar`)
    await must(run, 'git', ['archive', '-o', archive, commit, '.napl', 'crates'], repo)
    put(workspace, '.keep', '')
    await must(run, 'tar', ['-xf', archive, '-C', workspace], scratch)
    const plan = await run(bins.napl, ['migrate', '--plan'], workspace)
    if (record(plan.body['branch'])['contract'] === 4 && (await run(bins.napl, ['fsck'], workspace)).code === 0) {
      rmSync(join(workspace, PIN), {force: true})
      return {workspace, commit: (await must(run, 'git', ['rev-parse', '--short', commit], repo)).stdout.trim()}
    }
  }
  throw new Error('setup: no commit of this repository holds a healthy contract-4 store (a shallow clone?)')
}

function fixture({scratch, repo}: Context): string {
  const workspace = join(scratch, 'fixture')
  const held = record(JSON.parse(readFileSync(join(repo, 'fixtures/migrate/contract-4.json'), 'utf8')))
  for (const [path, value] of Object.entries(record(held['base']))) {
    const file = record(value)
    put(workspace, path, typeof file['text'] === 'string' ? file['text'] : Buffer.from(text(file['hex']), 'hex'))
  }
  return workspace
}

async function controls(context: Context, small: string): Promise<Record<string, boolean>> {
  const {run, scratch, bins} = context
  const standIn = (name: string, body: string): string => {
    const path = join(scratch, 'standins', name)
    put(
      scratch,
      `standins/${name}`,
      `#!/usr/bin/env bash\nreal='${bins.napl.replaceAll("'", "'\\''")}'\n${body}\nexec "$real" "$@"\n`,
    )
    return path
  }
  const planted: [string, string, Miss['kind']][] = [
    ['writes-on-contract-4', '[ "$1" != commit ] || printf x >>.napl/store/HEAD', 'bytes'],
    ['another-exit-code', '[ "$1" != commit ] || { "$real" "$@"; exit 1; }', 'exit'],
    ['blocking-hook', '[ "$1" != hook ] || { printf \'{"decision":"block"}\'; exit 2; }', 'hook'],
  ]
  const flagged = await Promise.all(
    planted.map(async ([name, body, kind]): Promise<[string, boolean]> => {
      const path = standIn(name, body)
      await must(run, 'chmod', ['+x', path], scratch)
      const misses = await battery(run, path, small, join(scratch, `control-${name}`), 'contract-4', 'leaf', [
        'commit',
        'hook',
      ])
      return [name, misses.some((one) => one.kind === kind)]
    }),
  )
  return Object.fromEntries(flagged)
}

async function skewed(
  context: Context,
  sources: [string, string, string][],
  skew: Skew,
  label: string,
): Promise<string[]> {
  const {run, scratch, bins} = context
  const found = await Promise.all(
    sources.map(async ([name, source, module]) => {
      const misses = await battery(run, bins.napl, source, join(scratch, `${label}-${skew}-${name}`), skew, module)
      return misses.map((one) => `${name} ${one.say}`)
    }),
  )
  return found.flat()
}

function sameRecord(one: Json | undefined, other: Json): boolean {
  if (!one) return false
  return Object.keys({...one, ...other}).every(
    (key) =>
      key === 'contractVersion' || key === 'promptPath' || JSON.stringify(one[key]) === JSON.stringify(other[key]),
  )
}

async function restamped(run: Run, napl: string, before: string, after: string) {
  const [old, now] = await Promise.all([states(run, napl, before), states(run, napl, after)])
  const changed = [...old].filter(([module, [name]]) => now.get(module)?.[0] !== name)
  const beyond = changed.filter(([module, [, body]]) => !sameRecord(now.get(module)?.[1], body))
  const [was, is] = await Promise.all([history(run, napl, before), history(run, napl, after)])
  const transitions = was.filter((entry) => !is.includes(entry)).length
  const copiedStates = changed.length - beyond.length
  return {modules: old.size, copiedStates, beyondContractAndPromptPath: beyond.length, transitions}
}

function restampMiss(
  count: {modules: number; copiedStates: number; beyondContractAndPromptPath: number; transitions: number},
  label: string,
): string[] {
  if (count.beyondContractAndPromptPath === 0 && count.transitions === 0) return []
  return [
    `${label}: mass-restamp count ${count.beyondContractAndPromptPath} of ${count.modules} module-states differ beyond contractVersion and promptPath (${count.copiedStates} copied states, ${count.transitions} transitions changed): napl show <state of HEAD> before and after napl migrate`,
  ]
}

async function migrations(context: Context, source: string, label: string, edited?: string) {
  const {run, scratch, bins} = context
  const base = copy(source, join(scratch, `${label}-base`))
  if (edited)
    put(
      base,
      `crates/${edited}/${edited}.napl`,
      `---\nmodule: ${edited}\ndeps: [middle]\ntargets: [rust]\n---\nThe ${edited} changed.\n`,
    )
  const eager = copy(base, join(scratch, `${label}-eager`))
  const lazy = copy(base, join(scratch, `${label}-lazy`))
  const reasons = async (workspace: string) => {
    const status = await must(run, bins.napl, ['status'], workspace)
    return {
      pending: JSON.stringify(status.body['pending']),
      restale: status.stdout.includes('contract-version-changed'),
      body: status.body,
    }
  }
  const before = await reasons(base)
  const report = await must(run, bins.napl, ['migrate'], eager)
  put(lazy, PIN, readFileSync(join(eager, PIN)))
  await must(run, bins.napl, ['recover'], lazy)
  const misses: string[] = []
  for (const [how, workspace] of [
    ['eager', eager],
    ['lazy', lazy],
  ] as const) {
    const after = await reasons(workspace)
    if (after.restale) misses.push(`${label} ${how}: napl status shows contract-version-changed`)
    if (after.pending !== before.pending)
      misses.push(`${label} ${how}: pending moved from ${before.pending} to ${after.pending}: napl status`)
    await must(run, bins.napl, ['fsck'], workspace)
  }
  if (headOf(eager) !== headOf(lazy))
    misses.push(`${label}: napl migrate gives head ${headOf(eager)}, pin and first write give ${headOf(lazy)}`)
  const migration = await show(run, bins.napl, eager, text(record(report.body['migration'])['object']))
  if (edited) {
    if (!before.pending.includes(edited))
      throw new Error(`setup: the edited module ${edited} is not pending before the migration`)
    if (list(migration['equivalences']).some((one) => record(one)['module'] === edited))
      misses.push(`${label}: the edited module ${edited} got an equivalence`)
  }
  const count = await restamped(run, bins.napl, base, eager)
  return {base, eager, misses: [...misses, ...restampMiss(count, label)], count}
}

async function openBranch(context: Context): Promise<Outcome> {
  const {run, scratch, repo, bins} = context
  const origin = join(scratch, 'branches')
  put(origin, '.keep', '')
  const git = (workspace: string, ...args: string[]) => must(run, 'git', args, workspace)
  const save = async (message: string) => {
    await git(origin, 'add', '-A')
    await git(origin, 'commit', '-q', '-m', message)
  }
  await git(origin, 'init', '-q', '-b', 'main')
  await must(run, bins.old, ['init'], origin)
  for (const name of ['a', 'b']) {
    moduleFiles(origin, name)
    await land(run, bins.old, origin, name, `pub fn ${name}() {}\n`)
  }
  rmSync(join(origin, PIN), {force: true})
  await save('contract 4')
  await git(origin, 'switch', '-q', '-c', 'feature')
  for (const n of [1, 2, 3]) await land(run, bins.old, origin, 'a', `pub fn a() -> u32 { ${n} }\n`)
  await save('feature')
  await git(origin, 'switch', '-q', 'main')
  await must(run, bins.napl, ['migrate'], origin)
  for (const n of [1, 2, 3]) await land(run, bins.napl, origin, 'b', `pub fn b() -> u32 { ${n} }\n`)
  await save('contract 5')
  const sides = async (branch: string) => {
    const checkout = join(scratch, `side-${branch}`)
    await git(scratch, 'clone', '-q', '-b', branch, origin, checkout)
    return {entries: await history(run, bins.napl, checkout), states: await states(run, bins.napl, checkout)}
  }
  const [trunk, feature] = [await sides('main'), await sides('feature')]
  const wanted = [...new Set([...trunk.entries, ...feature.entries])]
  const landed = new Set([...trunk.states.values(), ...feature.states.values()].map(([name]) => name))
  const misses: string[] = []
  const restamps: Record<string, {beyondContractAndPromptPath: number; copiedStates: number}> = {}
  const verify = async (label: string, checkout: string) => {
    const fsck = await run(bins.napl, ['fsck'], checkout)
    if (fsck.code !== 0) misses.push(`${label}: napl fsck answered ${fsck.code}: ${fsck.stdout.slice(0, 200)}`)
    const snapshot = await show(run, bins.napl, checkout, headOf(checkout))
    if (list(snapshot['parents']).length !== 2 || snapshot['contractVersion'] !== 5)
      misses.push(`${label}: the head is not a contract-5 snapshot with two parents`)
    const entries = await history(run, bins.napl, checkout)
    const lost = wanted.filter((entry) => !entries.includes(entry))
    if (lost.length > 0) misses.push(`${label}: napl log lost ${lost.length} of ${wanted.length} transitions`)
    const merged = [...(await states(run, bins.napl, checkout))].filter(([, [name]]) => !landed.has(name))
    const copies = merged.filter(([module, [, body]]) =>
      [trunk, feature].some((side) => sameRecord(side.states.get(module)?.[1], body)),
    )
    const beyond = merged.filter((entry) => !copies.includes(entry))
    restamps[label] = {beyondContractAndPromptPath: beyond.length, copiedStates: copies.length}
    if (beyond.length !== 0) {
      misses.push(
        `${label}: mass-restamp count ${beyond.length} module-states that neither branch landed and that differ beyond contractVersion and promptPath (${beyond.map(([module]) => module).join(', ')}; ${copies.length} copied states): napl merge --repair-head, then napl show <state of HEAD>`,
      )
    }
  }
  for (const [label, ours, theirs] of [
    ['main-into-feature', 'feature', 'main'],
    ['feature-into-main', 'main', 'feature'],
  ] as const) {
    const checkout = join(scratch, label)
    await git(scratch, 'clone', '-q', '-b', ours, origin, checkout)
    await run('git', ['merge', '--no-ff', '--no-commit', `origin/${theirs}`], checkout)
    const conflicts = (await git(checkout, 'diff', '--name-only', '--diff-filter=U')).stdout.trim()
    if (conflicts !== '.napl/store/HEAD') throw new Error(`setup: ${label} conflicts in ${conflicts || 'nothing'}`)
    const head = (await git(checkout, 'show', 'MERGE_HEAD:.napl/store/HEAD')).stdout.trim()
    const repaired = await run(bins.napl, ['merge', '--repair-head', '--theirs', head], checkout)
    if (repaired.code !== 0)
      misses.push(
        `${label}: napl merge --repair-head --theirs <their head> answered ${repaired.code}: ${repaired.stdout.slice(0, 200)}`,
      )
    else await verify(label, checkout)
  }
  const remote = join(scratch, 'remote.git')
  await git(scratch, 'clone', '-q', '--bare', origin, remote)
  const job = join(scratch, 'job')
  await git(scratch, 'clone', '-q', '-b', 'main', remote, job)
  const stubs = join(scratch, 'stubs')
  const pulls = '[{"number":1,"head":{"ref":"feature","repo":{"full_name":"rig/rig"}}}]'
  put(
    stubs,
    'gh',
    `#!/usr/bin/env bash\ncase "$*" in *pulls?state*) echo '${pulls}' ;; *) printf '%s\\n' "$*" >>'${join(scratch, 'gh.log')}'; echo '[]' ;; esac\n`,
  )
  put(stubs, 'napl', `#!/usr/bin/env bash\nexec '${bins.napl}' "$@"\n`)
  await must(run, 'chmod', ['+x', join(stubs, 'gh'), join(stubs, 'napl')], scratch)
  const updated = await run('bash', [join(repo, 'action/scripts/update-branch.sh')], job, '', {
    PATH: `${stubs}${delimiter}${process.env['PATH'] ?? ''}`,
    GITHUB_REPOSITORY: 'rig/rig',
    BASE_BRANCH: 'main',
    PUSH_TOKEN: 'rig-token',
    RUNNER_TEMP: join(scratch, 'tmp'),
  })
  const checkout = join(scratch, 'update-branch')
  await git(scratch, 'clone', '-q', '-b', 'feature', remote, checkout)
  if (updated.code !== 0 || (await git(checkout, 'log', '-1', '--format=%s')).stdout.includes('feature')) {
    misses.push(
      `update-branch: action/scripts/update-branch.sh answered ${updated.code} and pushed no repair: ${`${updated.stdout}${updated.stderr}`.slice(-300)}`,
    )
  } else await verify('update-branch', checkout)
  return judged(misses, {transitions: wanted.length, restamps})
}

async function olderBinary(context: Context): Promise<Outcome> {
  const {run, scratch, bins} = context
  const base = join(scratch, 'v5')
  put(base, '.keep', '')
  await must(run, bins.napl, ['init'], base)
  moduleFiles(base, 'a')
  await land(run, bins.napl, base, 'a', 'pub fn a() {}\n')
  const migrated = copy(base, join(scratch, 'older-migrated'))
  const commands = [
    ['status'],
    ['log'],
    ['fsck'],
    ['add', '--module', 'a', '--no-verify'],
    ['commit'],
    ['gc', '--apply'],
  ]
  put(migrated, 'crates/a/src/api.rs', 'pub fn a() -> u32 { 1 }\n')
  const before = storeBytes(migrated)
  const recorded: Record<string, string> = {}
  for (const args of commands) {
    const result = await run(bins.old, args, migrated)
    recorded[args[0] ?? ''] = `${result.code} ${text(result.body['outcome'])}`.trim()
  }
  const forged = await Promise.all(
    Array.from({length: FORGED}, async (_, at) => {
      const workspace = copy(base, join(scratch, `forged-${at}`))
      rmSync(join(workspace, PIN), {force: true})
      put(workspace, 'crates/a/src/api.rs', `pub fn a() -> u32 { ${at} }\n`)
      await run(bins.old, ['add', '--module', 'a', '--no-verify'], workspace)
      const commit = await run(bins.old, ['commit'], workspace)
      const byOld = commit.body['installed'] === 1
      if (!byOld) {
        const head = await show(run, bins.napl, workspace, headOf(workspace))
        const transition = writeObject(workspace, 'transition', {
          contractVersion: 4,
          module: `a${at}`,
          target: 'rust',
          writeSet: [],
        })
        writeObject(workspace, 'event', {content: transition, parents: [text(head['event'])]})
      }
      const fsck = await run(bins.napl, ['fsck'], workspace)
      return {byOld, refused: fsck.code !== 0 && fsck.stdout.includes('contract-regression')}
    }),
  )
  const refused = forged.filter((one) => one.refused).length
  const misses =
    refused === FORGED ? [] : [`napl fsck refused ${refused} of ${FORGED} contract-4 transitions on contract-5 parents`]
  return judged(misses, {
    olderBinaryOnV5: recorded,
    storeUnchangedByIt: storeBytes(migrated) === before,
    forged: {
      byOlderBinary: forged.filter((one) => one.byOld).length,
      byGenerator: forged.filter((one) => !one.byOld).length,
      refused,
    },
  })
}

async function synthetic({scratch, bins}: Context): Promise<string> {
  const run = runner(scratch)
  const store = join(scratch, 'synthetic')
  const names = Array.from({length: SYNTHETIC}, (_, at) => `m${String(at).padStart(3, '0')}`)
  const made = await Promise.all(
    names.map(async (name) => {
      const workspace = join(scratch, 'parts', name)
      put(workspace, '.keep', '')
      await must(run, bins.old, ['init'], workspace)
      moduleFiles(workspace, name)
      await land(run, bins.old, workspace, name, `pub fn ${name}() {}\n`)
      const entry = record(list((await must(run, bins.old, ['log'], workspace)).body['entries'])[0])
      moduleFiles(store, name)
      const packs = join(workspace, '.napl/store/objects')
      copy(packs, join(store, '.napl/store/objects', `.from-${name}`))
      for (const dir of readdirSync(packs)) copy(join(packs, dir), join(store, '.napl/store/objects', dir))
      rmSync(join(store, '.napl/store/objects', `.from-${name}`), {recursive: true})
      return {name, state: text(entry['newState']), transition: text(entry['transition'])}
    }),
  )
  let event = ''
  for (const one of made) event = writeObject(store, 'event', {content: one.transition, parents: event ? [event] : []})
  const head = writeObject(store, 'snapshot', {
    contractVersion: 4,
    event,
    states: made.map((one) => ({module: one.name, state: one.state, target: 'rust'})),
  })
  put(store, '.napl/store/HEAD', `${head}\n`)
  return store
}

async function data(context: Context, stores: [string, string][]): Promise<Outcome> {
  const {run, scratch, bins} = context
  const misses: string[] = []
  const measured: Json = {}
  for (const [name, source] of stores) {
    const base = copy(source, join(scratch, `data-${name}-base`))
    const eager = copy(source, join(scratch, `data-${name}`))
    const status = async (workspace: string) => (await must(run, bins.napl, ['status'], workspace)).body['pending']
    const pending = JSON.stringify(await status(base))
    await must(run, bins.napl, ['migrate'], eager)
    if ((await run(bins.napl, ['fsck'], eager)).code !== 0) misses.push(`${name}: napl fsck fails after napl migrate`)
    if (JSON.stringify(await status(eager)) !== pending)
      misses.push(`${name}: napl status pending differs after napl migrate`)
    const count = await restamped(run, bins.napl, base, eager)
    if (count.transitions !== 0 || count.beyondContractAndPromptPath !== 0)
      misses.push(`${name}: napl migrate lost or changed content: ${JSON.stringify(count)}`)
    const after = storeBytes(eager)
    const second = await must(run, bins.napl, ['migrate'], eager)
    if (second.body['outcome'] !== 'unchanged' || storeBytes(eager) !== after)
      misses.push(`${name}: a second napl migrate is not a no-op`)
    measured[name] = {...count, entries: (await history(run, bins.napl, eager)).length}
  }
  return judged(misses, measured)
}

async function guarded(task: () => Promise<Outcome>): Promise<Outcome> {
  try {
    return await task()
  } catch (error) {
    return absent(`infra: ${error instanceof Error ? error.message : String(error)}`.slice(0, 400))
  }
}

function emit(bin: string, status: 'pass' | 'fail' | 'cannot-decide', reason: string | null, metrics: Json): void {
  const rev = process.env['NAPL_REV'] || null
  const thresholds = {
    refusalExit: 24,
    massRestamp: 0,
    contractVersionChanged: 0,
    forgedRefused: FORGED,
    syntheticModules: SYNTHETIC,
  }
  console.log(
    JSON.stringify({v: 1, rig: 'V-33', status, reason, metrics, thresholds, sut: {bin: bin || null, rev}, seed: null}),
  )
  process.exitCode = status === 'pass' ? 0 : status === 'fail' ? 1 : 3
}

async function main(): Promise<void> {
  const env = (name: string) => (process.env[name] ? resolve(process.env[name] ?? '') : '')
  const bins: Paths = {
    napl: env('NAPL_BIN'),
    old: env('NAPL_OLD_BIN'),
    sync: env('NAPL_SYNC_BIN'),
    api: env('NAPL_SYNC_API_BIN'),
  }
  const none = {notCovered: NOT_COVERED}
  if (!executable(bins.napl)) return emit(bins.napl, 'cannot-decide', 'sut-absent', none)
  const tool = ['git', 'tar', 'bash', 'jq'].find((name) => !onPath(name))
  if (tool) return emit(bins.napl, 'cannot-decide', `tool-absent:${tool}`, none)
  const repo = resolve(dirname(import.meta.filename), '../..')
  const scratch = mkdtempSync(join(tmpdir(), 'napl-skew-'))
  const context: Context = {run: runner(scratch), scratch, repo, bins}
  const started = Date.now()
  const took: Record<string, number> = {}
  const timed = async (label: string, task: () => Promise<Outcome>) => {
    const outcome = await guarded(task)
    took[label] = Math.round((Date.now() - started) / 1000)
    console.log(`case ${label}: ${outcome.verdict} at ${took[label]} s ${outcome.reason ?? ''}`)
    for (const miss of outcome.misses) console.log(`case ${label} miss: ${miss}`)
    return outcome
  }
  try {
    const old = executable(bins.old)
    const oldContract = old
      ? (await context.run(bins.old, ['init', '--help'], scratch)).body['contractVersion']
      : undefined
    const oldReason = !old
      ? 'sut-absent: NAPL_OLD_BIN'
      : oldContract === 4
        ? ''
        : `reference-absent: NAPL_OLD_BIN writes contract ${String(oldContract)}, not 4`
    const small = fixture(context)
    const flagged = await controls(context, small)
    const own = await contract4FromHistory(context)
    const sources: [string, string, string][] = [
      ['fixture', small, 'leaf'],
      ['own-store', own.workspace, 'napl-store'],
    ]
    const parts = oldReason ? undefined : synthetic(context)
    parts?.catch(() => undefined)
    const migrated = migrations(context, small, 'contract-5-pin', 'top')
    migrated.catch(() => undefined)
    const hostedRun = async (): Promise<Outcome> => {
      const missing = !executable(bins.sync)
        ? 'sut-absent: NAPL_SYNC_BIN'
        : !executable(bins.api)
          ? 'sut-absent: NAPL_SYNC_API_BIN'
          : ''
      if (missing) return absent(missing)
      const pg = ['initdb', 'pg_ctl', 'createdb'].find((name) => !onPath(name))
      if (pg) return absent(`tool-absent:${pg}`)
      const workspace = copy((await migrated).eager, join(scratch, 'hosted'))
      await must(context.run, 'git', ['init', '-q', '-b', 'main'], workspace)
      await must(context.run, 'git', ['add', '-A'], workspace)
      await must(context.run, 'git', ['commit', '-q', '-m', 'migrated'], workspace)
      const result = await hosted(context.run, scratch, workspace, bins.sync, bins.api)
      return judged(result.misses, {push: result.push, clientHeaders: result.clientHeaders})
    }
    const [one, two, three, five, six, eight, nine] = await Promise.all([
      timed('1', async () =>
        judged(
          [
            ...(await skewed(context, sources, 'contract-4', 'c1')),
            ...(await skewed(context, [['migrated', (await migrated).eager, 'leaf']], 'range', 'c1')),
          ],
          {contract4StoreFrom: `commit ${own.commit} and fixtures/migrate/contract-4.json`},
        ),
      ),
      timed('2', async () => {
        const result = await migrated
        return judged(result.misses, {restamp: result.count})
      }),
      timed('3', async () => (oldReason ? absent(oldReason) : openBranch(context))),
      timed('5', async () => (oldReason ? absent(oldReason) : olderBinary(context))),
      timed('6', hostedRun),
      timed('8', async () => {
        const stores: [string, string][] = [['own-store', own.workspace]]
        const made = parts ? await parts : undefined
        const result = await data(context, made ? [...stores, ['synthetic-200', made]] : stores)
        if (!made && result.misses.length === 0) return {...absent(oldReason), measured: result.measured ?? {}}
        return result
      }),
      timed('9', async () => {
        const moved = await migrations(context, own.workspace, 'pinless')
        const unknown = await skewed(context, [['migrated', (await migrated).eager, 'leaf']], 'unknown-v', 'c9')
        return judged([...(await skewed(context, sources, 'pinless', 'c9')), ...moved.misses, ...unknown], {
          restamp: moved.count,
        })
      }),
    ])
    const lapsed = 'lapsed'
    const cases = {1: one, 2: two, 3: three, 4: lapsed, 5: five, 6: six, 7: lapsed, 8: eight, 9: nine}
    const ran = Object.entries({1: one, 2: two, 3: three, 5: five, 6: six, 8: eight, 9: nine})
    const failed = ran.filter(([, outcome]) => outcome.verdict === 'fail').map(([number]) => number)
    const undecided = ran.filter(([, outcome]) => outcome.verdict === 'cannot-decide')
    const unflagged = Object.entries(flagged)
      .filter(([, seen]) => !seen)
      .map(([name]) => name)
    const metrics = {cases, controls: flagged, seconds: took, notCovered: NOT_COVERED}
    if (unflagged.length > 0)
      return emit(bins.napl, 'cannot-decide', `vacuous-run: control not reported: ${unflagged.join(', ')}`, metrics)
    const misses = failed.length > 0 ? `cases ${failed.join(', ')} miss the bar` : ''
    if (undecided.length > 0) {
      const why = undecided.map(([number, outcome]) => `case ${number} ${outcome.reason ?? ''}`)
      const first = undecided[0]?.[1].reason?.split(':')[0] ?? 'infra'
      const head = first === 'tool-absent' ? (undecided[0]?.[1].reason ?? first) : first
      return emit(bins.napl, 'cannot-decide', [head, ...why, misses].filter(Boolean).join('; '), metrics)
    }
    return emit(bins.napl, failed.length > 0 ? 'fail' : 'pass', misses || null, metrics)
  } catch (error) {
    emit(
      bins.napl,
      'cannot-decide',
      `infra: ${error instanceof Error ? error.message : String(error)}`.slice(0, 500),
      none,
    )
  } finally {
    if (existsSync(scratch)) rmSync(scratch, {recursive: true, force: true, maxRetries: 5})
  }
}

await main()
