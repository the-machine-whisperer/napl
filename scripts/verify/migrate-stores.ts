import {createHash} from 'node:crypto'
import {cpSync, mkdirSync, readdirSync, rmSync} from 'node:fs'
import {join} from 'node:path'
import {type Context} from './migrate-checks.ts'
import {copy, land, list, must, PIN, put, record, text, writeObject} from './version-skew-lib.ts'

export type OwnStore = {workspace: string; today: string; commit: string; restored: string[]}

function snapshotOfRepository(context: Context, repo: string): string {
  const today = join(context.scratch, 'today')
  mkdirSync(today, {recursive: true})
  for (const path of ['.napl', 'crates']) cpSync(join(repo, path), join(today, path), {recursive: true})
  return today
}

async function extract(context: Context, repo: string, commit: string): Promise<string> {
  const workspace = join(context.scratch, `own-${commit.slice(0, 8)}`)
  const archive = `${workspace}.tar`
  mkdirSync(workspace, {recursive: true})
  await must(context.run, 'git', ['archive', '-o', archive, commit, '.napl', 'crates'], repo)
  await must(context.run, 'tar', ['-xf', archive, '-C', workspace], context.scratch)
  rmSync(archive)
  return workspace
}

async function contractOf(context: Context, workspace: string): Promise<unknown> {
  const plan = await context.run(context.napl, ['migrate', '--plan'], workspace)
  return record(plan.body['branch'])['contract']
}

async function lastContract4(context: Context, repo: string, today: string): Promise<[string, string]> {
  if ((await contractOf(context, today)) === 4) return [copy(today, join(context.scratch, 'own-today')), 'working tree']
  const log = await must(context.run, 'git', ['log', '--format=%H', '--', '.napl/store/HEAD'], repo)
  for (const commit of log.stdout.split('\n').filter(Boolean)) {
    const pinned = await context.run('git', ['show', `${commit}:${PIN}`], repo)
    if (pinned.code === 0 && Number(pinned.body['contract']) > 4) continue
    const workspace = await extract(context, repo, commit)
    if ((await contractOf(context, workspace)) === 4) return [workspace, commit.slice(0, 7)]
  }
  const clone = await must(context.run, 'git', ['rev-parse', '--is-shallow-repository'], repo)
  const shallow = clone.stdout.trim() === 'true'
  throw new Error(
    shallow
      ? 'reference-absent: this shallow clone holds no contract-4 store'
      : 'setup: no commit holds a contract-4 store',
  )
}

async function restore(context: Context, workspace: string, today: string): Promise<string[]> {
  const found = await context.run(context.napl, ['fsck'], workspace)
  if (found.code === 0) return []
  const findings = list(found.body['findings']).map(record)
  const missing = [...new Set(findings.map((one) => text(one['missing'])))]
  if (findings.length === 0 || findings.some((one) => one['kind'] !== 'missing-object'))
    throw new Error(`setup: the contract-4 store of this repository is damaged: ${found.stdout.slice(0, 300)}`)
  for (const name of missing) {
    const [shown, raw] = await Promise.all([
      must(context.run, context.napl, ['show', name], today),
      must(context.run, context.napl, ['cat-file', name], today),
    ])
    const payload = Buffer.from(raw.stdout)
    const bytes = Buffer.concat([Buffer.from(`napl-store ${text(shown.body['kind'])} v1 ${payload.length}\n`), payload])
    if (createHash('sha256').update(bytes).digest('hex') !== name)
      throw new Error(`setup: the missing object ${name} cannot be restored from the store of today`)
    put(workspace, `.napl/store/objects/${name.slice(0, 2)}/${name.slice(2)}`, bytes)
  }
  return missing.map((name) => name.slice(0, 12))
}

export async function ownStore(context: Context, repo: string): Promise<OwnStore> {
  const today = snapshotOfRepository(context, repo)
  const [workspace, commit] = await lastContract4(context, repo, today)
  return {workspace, today, commit, restored: await restore(context, workspace, today)}
}

const moduleName = (at: number) => `m${String(at).padStart(3, '0')}`

function moduleOf(workspace: string, name: string, deps: string[]): void {
  put(
    workspace,
    `crates/${name}/${name}.napl`,
    `---\nmodule: ${name}\ndeps: [${deps.join(', ')}]\ntargets: [rust]\n---\n# ${name}\n\nThe ${name}.\n`,
  )
  put(workspace, `crates/${name}/src/api.rs`, `pub fn ${name}() {}\n`)
}

const secondBody = (name: string) => `pub fn ${name}() -> u32 { 2 }\n`

export async function chainStore(context: Context, old: string, size: number): Promise<string> {
  const workspace = join(context.scratch, 'chain')
  mkdirSync(workspace, {recursive: true})
  await must(context.run, old, ['init'], workspace)
  const names = Array.from({length: size}, (_, at) => moduleName(at))
  for (const [at, name] of names.entries()) {
    moduleOf(workspace, name, at === 0 ? [] : [moduleName(at - 1)])
    await must(context.run, old, ['add', '--module', name, '--no-verify'], workspace)
  }
  const report = await must(context.run, old, ['commit'], workspace)
  if (report.body['installed'] !== size) throw new Error(`setup: ${report.stdout.slice(0, 300)}`)
  for (const name of names.slice(0, 2)) await land(context.run, old, workspace, name, secondBody(name))
  put(workspace, '.napl/mapl/m000.mapl', 'a margin note of the rig\n')
  put(workspace, '.napl/ir/m000.yaml', 'note: of the rig\n')
  rmSync(join(workspace, PIN), {force: true})
  return workspace
}

type Part = {name: string; workspace: string; state: string; transitions: string[]}

async function part(context: Context, old: string, at: number): Promise<Part> {
  const name = moduleName(at)
  const workspace = join(context.scratch, 'parts', name)
  mkdirSync(workspace, {recursive: true})
  await must(context.run, old, ['init'], workspace)
  moduleOf(workspace, name, [])
  const entries = async () => list((await must(context.run, old, ['log'], workspace)).body['entries']).map(record)
  await land(context.run, old, workspace, name, `pub fn ${name}() {}\n`)
  const [first] = await entries()
  const landed = [text(first?.['transition'])]
  if (at % 5 !== 0) return {name, workspace, state: text(first?.['newState']), transitions: landed}
  await land(context.run, old, workspace, name, secondBody(name))
  const second = (await entries()).find((one) => text(one['transition']) !== landed[0])
  return {
    name,
    workspace,
    state: text(second?.['newState']),
    transitions: [...landed, text(second?.['transition'])],
  }
}

export function moduleParts(context: Context, old: string, size: number): Promise<Part>[] {
  return Array.from({length: size}, (_, at) => part(context, old, at))
}

export async function stitched(context: Context, parts: Promise<Part>[]): Promise<string> {
  const made = await Promise.all(parts)
  const store = join(context.scratch, `stitched-${made.length}`)
  let event = ''
  for (const one of made) {
    cpSync(join(one.workspace, 'crates'), join(store, 'crates'), {recursive: true})
    const packs = join(one.workspace, '.napl/store/objects')
    for (const dir of readdirSync(packs))
      cpSync(join(packs, dir), join(store, '.napl/store/objects', dir), {recursive: true})
    for (const transition of one.transitions)
      event = writeObject(store, 'event', {content: transition, parents: event ? [event] : []})
  }
  const head = writeObject(store, 'snapshot', {
    contractVersion: 4,
    event,
    states: made.map((one) => ({module: one.name, state: one.state, target: 'rust'})),
  })
  put(store, '.napl/store/HEAD', `${head}\n`)
  return store
}

export async function openBranchRepository(context: Context, old: string): Promise<{origin: string; open: string}> {
  const origin = join(context.scratch, 'branches')
  mkdirSync(origin, {recursive: true})
  const git = (...args: string[]) => must(context.run, 'git', args, origin)
  const save = async (message: string) => {
    await git('add', '-A')
    await git('commit', '-q', '-m', message)
  }
  await git('init', '-q', '-b', 'main')
  await must(context.run, old, ['init'], origin)
  for (const name of ['a', 'b']) {
    moduleOf(origin, name, [])
    await land(context.run, old, origin, name, `pub fn ${name}() {}\n`)
  }
  rmSync(join(origin, PIN), {force: true})
  await save('contract 4')
  await git('switch', '-q', '-c', 'feature')
  for (const n of [1, 2, 3]) await land(context.run, old, origin, 'a', `pub fn a() -> u32 { ${n} }\n`)
  await save('feature')
  const open = copy(origin, join(context.scratch, 'open-branch'))
  await git('switch', '-q', 'main')
  await must(context.run, context.napl, ['migrate'], origin)
  for (const n of [1, 2, 3]) await land(context.run, context.napl, origin, 'b', `pub fn b() -> u32 { ${n} }\n`)
  await save('contract 5')
  return {origin, open}
}
