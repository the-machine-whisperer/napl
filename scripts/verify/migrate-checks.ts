import {createHash} from 'node:crypto'
import {appendFileSync, existsSync, lstatSync, readdirSync, readFileSync, readlinkSync, rmSync} from 'node:fs'
import {join, relative} from 'node:path'
import {ranOutOfTime} from './migrate-processes.ts'
import {differences} from './retention-erasure-lib.ts'
import {
  copy,
  headOf,
  list,
  must,
  PIN,
  pin,
  put,
  record,
  show,
  states,
  storeBytes,
  text,
  type Json,
  type Run,
} from './version-skew-lib.ts'

export type Check =
  | 'exit'
  | 'contract'
  | 'same-store'
  | 'fsck'
  | 'history'
  | 'restamp'
  | 'beside-store'
  | 'prompt-path'
  | 'out-of-time'
  | 'contract-version-changed'
  | 'source-changed'
  | 'second-run'
  | 'code-changed'
  | 'object-rewritten'
  | 'merge'
  | 'repository-store'
export type Miss = {check: Check; say: string}
export type Judged = {misses: Miss[]; measured: Json}
export type Context = {run: Run; scratch: string; napl: string}

const CLEAN =
  '[.modules[] | select(.kind == "generated" and (.pending | not) and .promptPath != null) | {name, promptPath}]'

export function tree(root: string, skip: string[] = []): Map<string, string> {
  const found = new Map<string, string>()
  const walk = (path: string): void => {
    if (!existsSync(path) || skip.includes(relative(root, path))) return
    const stat = lstatSync(path)
    if (stat.isDirectory()) {
      for (const name of readdirSync(path).toSorted()) walk(join(path, name))
      return
    }
    found.set(relative(root, path), sha(stat.isSymbolicLink() ? Buffer.from('link') : readFileSync(path)))
  }
  walk(root)
  return found
}

export function digest(root: string, skip: string[] = []): string {
  return createHash('sha256')
    .update(JSON.stringify([...tree(root, skip)]))
    .digest('hex')
}

export const FIRST_WRITE = {command: 'napl recover', mayChangeBelowNapl: ['store/', 'requires.json']}
const NOT_SOURCES = ['.napl', '.git', 'node_modules', 'target']

function beside(workspace: string): Map<string, Buffer> {
  const root = join(workspace, '.napl')
  const found = new Map<string, Buffer>()
  const walk = (path: string): void => {
    const name = relative(root, path)
    if (!existsSync(path) || FIRST_WRITE.mayChangeBelowNapl.some((one) => one === name || one === `${name}/`)) return
    const stat = lstatSync(path)
    if (stat.isDirectory()) {
      found.set(`${name}/`, Buffer.alloc(0))
      for (const below of readdirSync(path)) walk(join(path, below))
      return
    }
    found.set(name, stat.isSymbolicLink() ? Buffer.from(readlinkSync(path)) : readFileSync(path))
  }
  walk(root)
  return found
}

function prompts(workspace: string): Map<string, string> {
  const found = new Map<string, string>()
  const walk = (path: string): void => {
    for (const entry of readdirSync(path, {withFileTypes: true})) {
      const below = join(path, entry.name)
      if (entry.isDirectory()) {
        if (!NOT_SOURCES.includes(entry.name)) walk(below)
        continue
      }
      if (!entry.name.endsWith('.napl')) continue
      const front = /^---\n([\s\S]*?)\n---/.exec(readFileSync(below, 'utf8'))?.[1] ?? ''
      const module = /^module:[ \t]*(\S+)[ \t]*$/m.exec(front)?.[1]
      if (module) found.set(module, relative(workspace, below))
    }
  }
  walk(workspace)
  return found
}

async function promptPaths(context: Context, workspace: string) {
  const declared = prompts(workspace)
  const snapshot = await show(context.run, context.napl, workspace, headOf(workspace))
  const entries = await Promise.all(
    list(snapshot['states']).map(async (entry) => {
      const module = text(record(entry)['module'])
      const wanted = declared.get(module)
      if (!wanted) return undefined
      const state = await show(context.run, context.napl, workspace, text(record(entry)['state']))
      return {module, wanted, read: text(state['promptPath'])}
    }),
  )
  const checked = entries.filter((one) => one !== undefined)
  return {checked: checked.length, wrong: checked.filter((one) => one.read !== one.wanted)}
}

const code = (workspace: string) => digest(workspace, ['.napl', '.git'])
const sha = (bytes: Buffer) => createHash('sha256').update(bytes).digest('hex')

function objects(workspace: string): Map<string, string> {
  const root = join(workspace, '.napl/store/objects')
  const found = new Map<string, string>()
  for (const path of tree(root).keys()) {
    const [dir, file] = path.split('/')
    if (dir !== 'pack') {
      found.set(`${dir}${file}`, sha(readFileSync(join(root, path))))
      continue
    }
    if (!path.endsWith('.idx')) continue
    const pack = readFileSync(join(root, path.replace(/idx$/, 'naplpack')))
    for (const [name, at] of Object.entries(record(JSON.parse(readFileSync(join(root, path), 'utf8'))))) {
      const [offset, length] = list(at).map(Number)
      found.set(name, sha(pack.subarray(offset ?? 0, (offset ?? 0) + (length ?? 0))))
    }
  }
  return found
}

function miss(check: Check, say: string): Miss {
  return {check, say}
}

async function reading(context: Context, workspace: string, args: string[]) {
  return context.run(context.napl, args, workspace)
}

async function transitions(context: Context, workspace: string): Promise<Set<string>> {
  const log = await must(context.run, context.napl, ['log'], workspace)
  return new Set(list(log.body['entries']).map((entry) => text(record(entry)['transition'])))
}

export function sameRecord(one: Json | undefined, other: Json): boolean {
  if (!one) return false
  return Object.keys({...one, ...other}).every(
    (key) =>
      key === 'contractVersion' || key === 'promptPath' || JSON.stringify(one[key]) === JSON.stringify(other[key]),
  )
}

async function restamped(context: Context, before: string, after: string) {
  const [old, now] = await Promise.all([
    states(context.run, context.napl, before),
    states(context.run, context.napl, after),
  ])
  const changed = [...old].filter(([module, [name]]) => now.get(module)?.[0] !== name)
  const added = [...now.keys()].filter((module) => !old.has(module)).length
  const beyond = changed.filter(([module, [, body]]) => !sameRecord(now.get(module)?.[1], body)).length + added
  const [was, is] = await Promise.all([transitions(context, before), transitions(context, after)])
  const moved = [...was].filter((one) => !is.has(one)).length + [...is].filter((one) => !was.has(one)).length
  return {modules: old.size, copiedStates: changed.length + added - beyond, beyond, transitions: moved}
}

async function cleanModule(context: Context, workspace: string): Promise<{name: string; promptPath: string}> {
  const listed = await must(context.run, context.napl, ['q', CLEAN], workspace)
  const found = record(list(JSON.parse(listed.stdout)).at(-1))
  const chosen = {name: text(found['name']), promptPath: text(found['promptPath'])}
  if (!chosen.name) throw new Error(`setup: ${workspace} has no generated module that is not already pending`)
  return chosen
}

function reasons(status: Json): Map<string, string[]> {
  return new Map(
    list(status['modules']).map((one) => [
      text(record(one)['module']),
      list(record(one)['pendingReasons']).map((each) => text(each)),
    ]),
  )
}

export async function battery(context: Context, source: string, label: string): Promise<Judged> {
  const base = copy(source, join(context.scratch, `${label}-base`))
  rmSync(join(base, PIN), {force: true})
  const edited = await cleanModule(context, base)
  appendFileSync(join(base, edited.promptPath), '\nThe rig changed this sentence.\n')
  await must(context.run, context.napl, ['fsck'], base)
  const [status, log] = await Promise.all([
    must(context.run, context.napl, ['status'], base),
    must(context.run, context.napl, ['q', '.history'], base),
  ])
  const pending = reasons(status.body)
  const before = {
    pending: JSON.stringify([...pending]),
    history: log.stdout,
    code: code(base),
    objects: objects(base),
    beside: beside(base),
  }
  let promptsChecked = 0
  if (!pending.get(edited.name)?.includes('source-changed'))
    throw new Error(`setup: the edited module ${edited.name} is not source-changed before the migration`)
  const misses: Miss[] = []
  if (status.stdout.includes('contract-version-changed'))
    misses.push(miss('contract-version-changed', `${label}: napl status names it on the unmigrated store`))

  const eager = copy(base, join(context.scratch, `${label}-eager`))
  const first = await reading(context, eager, ['migrate'])
  if (first.code !== 0) {
    misses.push(miss('exit', `${label}: napl migrate answered ${first.code}: ${first.stdout.slice(0, 300)}`))
    return {misses, measured: {}}
  }
  if (first.body['outcome'] !== 'migrated')
    misses.push(miss('contract', `${label}: napl migrate answered outcome ${text(first.body['outcome'])}`))
  const lazy = copy(base, join(context.scratch, `${label}-lazy`))
  const raised = join(eager, PIN)
  if (!existsSync(raised)) misses.push(miss('contract', `${label}: napl migrate wrote no pin`))
  put(lazy, PIN, existsSync(raised) ? readFileSync(raised) : pin('^0.1.0', 5))
  const written = await reading(context, lazy, ['recover'])
  if (written.code !== 0)
    misses.push(
      miss(
        'exit',
        `${label}: the first write, napl recover, answered ${written.code}: ${written.stdout.slice(0, 300)}`,
      ),
    )
  if (storeBytes(eager) !== storeBytes(lazy))
    misses.push(
      miss(
        'same-store',
        `${label}: napl migrate gives head ${headOf(eager)}, pin and first write give head ${headOf(lazy)}, and the stores differ`,
      ),
    )

  const equal = async (how: string, workspace: string) => {
    const say = (check: Check, what: string) => misses.push(miss(check, `${label} ${how}: ${what}`))
    const moved = differences(before.beside, beside(workspace))
    if (moved.length > 0)
      say(
        'beside-store',
        `${moved.length} entries below .napl beside store/ and the pin differ from the copy before, first ${moved.slice(0, 3).join(', ')}`,
      )
    try {
      const paths = await promptPaths(context, workspace)
      promptsChecked = Math.max(promptsChecked, paths.checked)
      const [wrong] = paths.wrong
      if (wrong)
        say(
          'prompt-path',
          `${paths.wrong.length} of ${paths.checked} states do not name their module's prompt; ${wrong.module} reads ${wrong.read || 'none'} for ${wrong.wanted}`,
        )
      if (paths.checked === 0) say('prompt-path', 'no state of the head has a prompt to be compared with')
    } catch (error) {
      if (ranOutOfTime(error)) throw error
      say('prompt-path', `the states cannot be read: ${error instanceof Error ? error.message.slice(0, 300) : ''}`)
    }
    const snapshot = await reading(context, workspace, ['show', headOf(workspace)])
    const contract = record(snapshot.body['body'])['contractVersion']
    if (contract !== 5) say('contract', `the head snapshot records contract ${String(contract)}`)
    const fsck = await reading(context, workspace, ['fsck'])
    if (fsck.code !== 0) say('fsck', `napl fsck answered ${fsck.code}: ${fsck.stdout.slice(0, 300)}`)
    const after = await reading(context, workspace, ['q', '.history'])
    if (after.code !== 0 || after.stdout !== before.history)
      say('history', `napl q .history differs from the unmigrated answer (exit ${after.code})`)
    const now = await reading(context, workspace, ['status'])
    if (now.stdout.includes('contract-version-changed'))
      say('contract-version-changed', 'napl status names contract-version-changed')
    const later = reasons(now.body)
    if (!later.get(edited.name)?.includes('source-changed'))
      say('source-changed', `the edited module ${edited.name} reads ${later.get(edited.name)?.join(', ') || 'clean'}`)
    else if (JSON.stringify([...later]) !== before.pending)
      say('source-changed', 'the pending modules or their reasons moved')
    if (code(workspace) !== before.code) say('code-changed', 'files outside .napl changed')
    const held = objects(workspace)
    const lost = [...before.objects].filter(([name, hash]) => held.get(name) !== hash)
    if (lost.length > 0)
      say('object-rewritten', `${lost.length} objects of the old store are gone or changed, first ${lost[0]?.[0]}`)
    try {
      const count = await restamped(context, base, workspace)
      if (count.beyond !== 0 || count.transitions !== 0)
        say(
          'restamp',
          `${count.beyond} module-states differ beyond contractVersion and promptPath, ${count.transitions} transitions changed`,
        )
      return count
    } catch (error) {
      if (ranOutOfTime(error)) throw error
      say('restamp', `the states cannot be read: ${error instanceof Error ? error.message.slice(0, 300) : ''}`)
      return undefined
    }
  }
  const [counted] = await Promise.all([equal('eager', eager), equal('lazy', lazy)])

  const migration = record(first.body['migration'])['object']
  const equivalences = migration
    ? list((await show(context.run, context.napl, eager, text(migration)))['equivalences'])
    : []
  if (equivalences.some((one) => record(one)['module'] === edited.name))
    misses.push(miss('source-changed', `${label}: the edited module ${edited.name} got an equivalence`))

  await Promise.all(
    [eager, lazy].map(async (workspace) => {
      const held = digest(workspace)
      const second = await reading(context, workspace, ['migrate'])
      if (second.code !== 0 || second.body['outcome'] !== 'unchanged' || digest(workspace) !== held)
        misses.push(
          miss(
            'second-run',
            `${label}: a second napl migrate answered ${second.code} ${text(second.body['outcome'])} or wrote`,
          ),
        )
    }),
  )
  const measuredPending = [...pending.values()].filter((one) => one.length > 0).length
  return {
    misses,
    measured: {
      ...counted,
      equivalences: equivalences.length,
      edited: edited.name,
      pendingBefore: measuredPending,
      historyEntries: list(JSON.parse(before.history)).length,
      objects: before.objects.size,
      besideStore: before.beside.size,
      promptPaths: promptsChecked,
    },
  }
}

export async function merged(context: Context, origin: string, label: string): Promise<Judged> {
  const git = (workspace: string, ...args: string[]) => must(context.run, 'git', args, workspace)
  const side = async (branch: string) => {
    const checkout = join(context.scratch, `${label}-side-${branch}`)
    await git(context.scratch, 'clone', '-q', '-b', branch, origin, checkout)
    return {
      transitions: await transitions(context, checkout),
      states: await states(context.run, context.napl, checkout),
    }
  }
  const [trunk, feature] = await Promise.all([side('main'), side('feature')])
  const checkout = join(context.scratch, `${label}-merge`)
  await git(context.scratch, 'clone', '-q', '-b', 'feature', origin, checkout)
  await context.run('git', ['merge', '--no-ff', '--no-commit', 'origin/main'], checkout)
  const conflicts = (await git(checkout, 'diff', '--name-only', '--diff-filter=U')).stdout.trim()
  if (conflicts !== '.napl/store/HEAD') throw new Error(`setup: the merge conflicts in ${conflicts || 'nothing'}`)
  const theirs = (await git(checkout, 'show', 'MERGE_HEAD:.napl/store/HEAD')).stdout.trim()
  const misses: Miss[] = []
  const say = (what: string) => misses.push(miss('merge', `${label}: ${what}`))
  const repaired = await reading(context, checkout, ['merge', '--repair-head', '--theirs', theirs])
  if (repaired.code !== 0) {
    say(`napl merge --repair-head answered ${repaired.code}: ${repaired.stdout.slice(0, 300)}`)
    return {misses, measured: {}}
  }
  const fsck = await reading(context, checkout, ['fsck'])
  if (fsck.code !== 0) say(`napl fsck answered ${fsck.code}: ${fsck.stdout.slice(0, 300)}`)
  const snapshot = await show(context.run, context.napl, checkout, headOf(checkout))
  if (list(snapshot['parents']).length !== 2 || snapshot['contractVersion'] !== 5)
    say('the head is not a contract-5 snapshot with two parents')
  const wanted = new Set([...trunk.transitions, ...feature.transitions])
  const held = await transitions(context, checkout)
  const lost = [...wanted].filter((one) => !held.has(one)).length
  if (lost > 0) say(`napl log lost ${lost} of ${wanted.size} transitions of the two branches`)
  const landed = new Set([...trunk.states.values(), ...feature.states.values()].map(([name]) => name))
  const now = await states(context.run, context.napl, checkout)
  const beyond = [...now].filter(
    ([module, [name, body]]) =>
      !landed.has(name) && ![trunk, feature].some((one) => sameRecord(one.states.get(module)?.[1], body)),
  )
  if (beyond.length > 0) say(`${beyond.length} module-states that neither branch landed differ beyond contractVersion`)
  const status = await reading(context, checkout, ['status'])
  if (status.stdout.includes('contract-version-changed')) say('napl status names contract-version-changed')
  return {misses, measured: {transitions: wanted.size, restamp: beyond.length}}
}

export async function untouched(context: Context, copyOfStore: string, label: string): Promise<Judged> {
  const workspace = copy(copyOfStore, join(context.scratch, `${label}-today`))
  const held = digest(workspace)
  const result = await reading(context, workspace, ['migrate'])
  const misses: Miss[] = []
  if (result.code !== 0) misses.push(miss('exit', `${label}: napl migrate answered ${result.code}`))
  if (result.body['outcome'] !== 'unchanged' || digest(workspace) !== held)
    misses.push(
      miss(
        'second-run',
        `${label}: napl migrate on a contract-5 store answered ${text(result.body['outcome'])} or wrote`,
      ),
    )
  const fsck = await reading(context, workspace, ['fsck'])
  if (fsck.code !== 0)
    misses.push(miss('fsck', `${label}: napl fsck answered ${fsck.code}: ${fsck.stdout.slice(0, 300)}`))
  return {misses, measured: {outcome: text(result.body['outcome'])}}
}

export async function guarded(root: string, task: () => Promise<void>): Promise<Miss[]> {
  const before = digest(join(root, '.napl'))
  await task()
  return digest(join(root, '.napl')) === before
    ? []
    : [miss('repository-store', `the store of ${root} is not byte for byte as before`)]
}
