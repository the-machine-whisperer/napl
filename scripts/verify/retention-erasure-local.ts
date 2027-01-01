import {randomBytes} from 'node:crypto'
import {chmodSync, mkdirSync, realpathSync, rmSync, utimesSync, writeFileSync} from 'node:fs'
import {join} from 'node:path'
import {crc32} from 'node:zlib'
import {
  canary,
  differences,
  holding,
  isRecord,
  judged,
  message,
  must,
  parse,
  record,
  sha256,
  text,
  tree,
  undecided,
  type Json,
  type Part,
} from './retention-erasure-lib.ts'

type Space = {root: string; env: Record<string, string>; bin: string; dataHome: string; data: string}
type State = 'decided' | 'waiting' | 'deferred'
type Case = {state: State; age: number; kept: boolean; group: string}
type Planted = Case & {id: string; canary: string; line: Buffer}
type Config = {name: string; policy: number | null; days: number}
type Kept = {files: string[]; canary: string; id: string}
type Store = {planted: Planted[]; oldDraft: Kept; youngDraft: Kept; oldSnapshot: string[]; youngSnapshot: string[]}
type Judgement = {misses: string[]; measured: Json}

const DAY = 24 * 60 * 60 * 1000
const FLOOR = 90
const DEAD_WRITER = 2_000_000_000
const ALPHABET = '0123456789ABCDEFGHJKMNPQRSTVWXYZ'
const CONFIGS: Config[] = [
  {name: 'n7', policy: 7, days: 7},
  {name: 'n30', policy: 30, days: 30},
  {name: 'none', policy: null, days: FLOOR},
  {name: 'n120', policy: 120, days: 120},
]

function ulid(millis: number): string {
  let time = millis
  let head = ''
  for (let digit = 0; digit < 10; digit += 1) {
    head = ALPHABET.charAt(time % 32) + head
    time = Math.floor(time / 32)
  }
  const tail = [...randomBytes(16)].map((byte) => ALPHABET.charAt(byte % 32)).join('')
  return head + tail
}

function sorted(value: unknown): unknown {
  if (!isRecord(value)) return value
  return Object.fromEntries(
    Object.keys(value)
      .toSorted()
      .map((key) => [key, sorted(value[key])]),
  )
}

function frame(value: Json): Buffer {
  const body = JSON.stringify(sorted(value))
  return Buffer.from(`${body}\t${crc32(body).toString(16).padStart(8, '0')}\n`)
}

function recordsOf(bytes: Buffer): {value: Json; line: Buffer}[] {
  return bytes
    .toString('utf8')
    .split('\n')
    .filter((line) => line !== '')
    .map((line) => ({value: parse(line.slice(0, line.lastIndexOf('\t'))), line: Buffer.from(`${line}\n`)}))
}

async function workspace(scratch: string, name: string, bin: string, dataHome?: string): Promise<Space> {
  const base = join(scratch, name)
  mkdirSync(join(base, 'home'), {recursive: true})
  mkdirSync(join(base, 'project', 'spec'), {recursive: true})
  const root = realpathSync(join(base, 'project'))
  const shared = dataHome ?? join(base, 'data')
  const env = {
    PATH: process.env['PATH'] ?? '/usr/bin:/bin',
    LC_ALL: 'C',
    HOME: join(base, 'home'),
    XDG_DATA_HOME: shared,
    XDG_CONFIG_HOME: join(base, 'config'),
    GIT_CONFIG_NOSYSTEM: '1',
    GIT_AUTHOR_NAME: 'rig',
    GIT_AUTHOR_EMAIL: 'rig@example.invalid',
    GIT_COMMITTER_NAME: 'rig',
    GIT_COMMITTER_EMAIL: 'rig@example.invalid',
  }
  await must('git', ['init', '-q'], {cwd: root, env})
  await must(bin, ['init'], {cwd: root, env})
  const data = join(shared, 'napl', 'workspaces', sha256(root).slice(0, 16))
  return {root, env, bin, dataHome: shared, data}
}

function writeModule(space: Space, name: string): void {
  const source = `---\nmodule: ${name}\ndeps: []\nkind: spec\n---\n## Rules\n\nA quote takes order lines.\n`
  writeFileSync(join(space.root, 'spec', `${name}.napl`), source)
}

function writePolicy(space: Space, days: number | null): void {
  const path = join(space.root, '.napl', 'policy.json')
  if (days === null) rmSync(path, {force: true})
  else writeFileSync(path, `${JSON.stringify({v: 1, localRetentionDays: days})}\n`)
}

async function hook(space: Space, event: string, session: string, more: Json = {}, bin = space.bin): Promise<string> {
  const input = JSON.stringify({session_id: session, prompt_id: `${session}-turn`, cwd: space.root, ...more})
  return must(bin, ['hook', 'claude-code', event], {cwd: space.root, env: space.env, input})
}

async function prompted(space: Space, session: string, prompt: string): Promise<string> {
  const stdout = await hook(space, 'prompt', session, {prompt})
  const found = /this prompt is event ([0-9A-Z]{26})/.exec(stdout)
  if (found?.[1] === undefined) throw new Error(`setup: the prompt hook named no event: ${stdout.slice(0, 200)}`)
  return found[1]
}

async function propose(space: Space, event: string, module: string, sentence: string): Promise<void> {
  const call = {
    name: 'napl_propose',
    arguments: {
      promptEventIds: [event],
      disposition: 'amended',
      module,
      ops: [{op: 'add-sentence', section: 'rules', text: sentence}],
      rationale: 'asked for',
    },
  }
  const lines = [
    {
      jsonrpc: '2.0',
      id: 0,
      method: 'initialize',
      params: {protocolVersion: '2025-06-18', capabilities: {}, clientInfo: {name: 'rig', version: '0'}},
    },
    {jsonrpc: '2.0', method: 'notifications/initialized'},
    {jsonrpc: '2.0', id: 1, method: 'tools/call', params: call},
  ]
  const input = `${lines.map((line) => JSON.stringify(line)).join('\n')}\n`
  const stdout = await must(space.bin, ['mcp'], {cwd: space.root, env: space.env, input})
  const answer = stdout
    .split('\n')
    .filter((line) => line !== '')
    .map(parse)
    .find((line) => line['id'] === 1)
  const outcome = text(record(record(answer?.['result'])['structuredContent'])['outcome'])
  if (outcome !== 'proposed') throw new Error(`setup: napl_propose answered ${outcome}: ${stdout.slice(0, 300)}`)
}

function added(space: Space, directory: string, before: Map<string, Buffer>): string[] {
  return [...tree(join(space.data, directory)).keys()]
    .filter((name) => !before.has(name))
    .map((name) => join(directory, name))
}

function setAge(space: Space, files: string[], age: number): void {
  const when = new Date(Date.now() - age * DAY)
  for (const file of files) utimesSync(join(space.data, file), when, when)
}

async function draft(space: Space, module: string, age: number): Promise<Kept> {
  writeModule(space, module)
  const mark = canary(`draft-${module}`)
  const event = await prompted(space, `propose-${module}`, `ask for ${module}`)
  const drafts = tree(join(space.data, 'proposals'))
  const statuses = tree(join(space.data, 'proposal-status'))
  await propose(space, event, module, `Every quote carries ${mark}.`)
  const files = [...added(space, 'proposals', drafts), ...added(space, 'proposal-status', statuses)]
  if (files.length === 0) throw new Error('setup: napl_propose left no draft in the data directory')
  setAge(space, files, age)
  const id = (files[0] ?? '').replace(/^.*\//, '').replace(/\.json$/, '')
  return {files, canary: mark, id}
}

async function snapshot(space: Space, session: string, age: number): Promise<string[]> {
  const before = tree(join(space.data, 'snapshots'))
  await prompted(space, session, `look at ${session}`)
  const files = added(space, 'snapshots', before)
  if (files.length === 0) throw new Error('setup: the prompt hook left no snapshot')
  setAge(space, files, age)
  return files
}

function casesFor(days: number): Case[] {
  const waiting = Math.max(days, FLOOR)
  const decided: Omit<Case, 'group'>[] = [days - 1, days + 1].map((age) => ({state: 'decided', age, kept: age < days}))
  const undecidedAges = [...new Set([days + 1, waiting - 1, waiting + 1])]
  const states: State[] = ['waiting', 'deferred']
  const open = states.flatMap((state) => undecidedAges.map((age) => ({state, age, kept: age < waiting})))
  const mixed: Case[] =
    days + 1 < waiting
      ? [
          {state: 'waiting', age: days + 1, kept: true, group: 'mixed'},
          {state: 'decided', age: days + 1, kept: false, group: 'mixed'},
        ]
      : []
  return [...[...decided, ...open].map((one, at) => ({...one, group: `own-${at}`})), ...mixed]
}

function eventTemplate(space: Space, prompt: string): Json {
  const found = [...tree(join(space.data, 'segments')).values()]
    .flatMap(recordsOf)
    .find((one) => one.value['kind'] === 'event' && record(one.value['event'])['prompt'] === prompt)
  if (found === undefined) throw new Error('setup: the real prompt hook wrote no event record to copy')
  return record(found.value['event'])
}

function writeSegment(space: Space, millis: number, records: Buffer[]): void {
  const path = join(space.data, 'segments', `${ulid(millis)}-${DEAD_WRITER}.jsonl`)
  writeFileSync(path, Buffer.concat(records), {mode: 0o600, flag: 'wx'})
}

function plant(space: Space, template: Json, config: Config, cases: Case[]): Planted[] {
  const now = Date.now()
  const planted = cases.map((one, at) => {
    const made = now - one.age * DAY
    const id = ulid(made + at)
    const mark = canary(`${config.name}-${one.state}-${one.age}`)
    const asked = {prompt: `please ${mark}`, session: `planted-${at}`, turn: `planted-${at}`}
    const event = {...template, ...asked, at: new Date(made).toISOString()}
    return {...one, id, canary: mark, line: frame({v: 1, kind: 'event', id, event}), made}
  })
  for (const group of new Set(planted.map((one) => one.group))) {
    const members = planted.filter((one) => one.group === group)
    const made = members[0]?.made ?? now
    writeSegment(
      space,
      made,
      members.map((one) => one.line),
    )
    const answered = members.filter((one) => one.state !== 'waiting')
    if (answered.length === 0) continue
    writeSegment(
      space,
      made + 1,
      answered.map((one) =>
        frame({
          v: 1,
          kind: 'disposition',
          id: ulid(made + 500),
          event: one.id,
          disposition: one.state === 'deferred' ? 'deferred' : 'transient',
          proposal: null,
          at: new Date(made).toISOString(),
        }),
      ),
    )
  }
  return planted
}

async function prepare(space: Space, config: Config): Promise<Store> {
  writePolicy(space, config.policy)
  const seed = `seed ${canary(config.name)}`
  await prompted(space, 'seed', seed)
  const template = eventTemplate(space, seed)
  const oldDraft = await draft(space, 'oldshop', config.days + 1)
  const youngDraft = await draft(space, 'newshop', config.days - 1)
  const oldSnapshot = await snapshot(space, 'snap-old', config.days + 1)
  const youngSnapshot = await snapshot(space, 'snap-young', config.days - 1)
  const planted = plant(space, template, config, casesFor(config.days))
  return {planted, oldDraft, youngDraft, oldSnapshot, youngSnapshot}
}

async function sweep(space: Space, config: Config, store: Store, bin: string): Promise<Judgement> {
  const before = tree(space.data)
  const marks = [...store.planted.map((one) => one.canary), store.oldDraft.canary, store.youngDraft.canary]
  const seen = holding(space.dataHome, marks)
  const blind = marks.filter((mark) => (seen.get(mark) ?? []).length === 0)
  if (blind.length > 0) throw new Error(`setup: the search did not find ${blind.join(', ')} before the sweep`)
  await hook(space, 'session-start', 'sweeper', {source: 'startup'}, bin)
  const after = tree(space.data)
  const found = holding(space.dataHome, marks)
  const records = [...after].filter(([name]) => name.startsWith('segments/')).flatMap(([, bytes]) => recordsOf(bytes))
  const gaps = records.map((one) => one.value).filter((value) => value['kind'] === 'gap')
  const command = `(policy localRetentionDays ${config.policy ?? 'absent'}) napl hook claude-code session-start`
  const misses: string[] = []
  const miss = (what: string) => misses.push(`${config.name}: ${what}: ${command}`)

  for (const one of store.planted) {
    const label = `${one.state} prompt of ${one.age} days`
    const lines = records.filter((each) => each.value['kind'] === 'event' && each.value['id'] === one.id)
    const where = found.get(one.canary) ?? []
    if (one.kept && !lines.some((each) => each.line.equals(one.line))) miss(`${label} is not there byte for byte`)
    if (!one.kept && (lines.length > 0 || where.length > 0))
      miss(`${label} is still there in ${where.join(', ') || 'a record'}`)
    const named = gaps.filter((gap) => gap['reason'] === 'prompt-expired' && text(gap['detail']).includes(one.id))
    const due = !one.kept && one.state !== 'decided'
    if (due && named.length !== 1) miss(`${label} was removed with ${named.length} prompt-expired gaps`)
    if (!due && named.length > 0) miss(`${label} has a prompt-expired gap and should have none`)
  }

  const gone = [...store.oldDraft.files, ...store.oldSnapshot]
  for (const file of gone) if (after.has(file)) miss(`${file}, older than the retention, is still there`)
  if ((found.get(store.oldDraft.canary) ?? []).length > 0) miss('the text of the old draft is still there')
  const draftGaps = gaps.filter(
    (gap) => gap['reason'] === 'draft-expired' && text(gap['detail']).includes(store.oldDraft.id),
  )
  if (draftGaps.length !== 1) miss(`the old draft left ${draftGaps.length} draft-expired gaps`)
  for (const file of [...store.youngDraft.files, ...store.youngSnapshot]) {
    if (!(after.get(file) ?? Buffer.alloc(0)).equals(before.get(file) ?? Buffer.alloc(1))) {
      miss(`${file}, younger than the retention, is not there byte for byte`)
    }
  }

  const goingIds = new Set(store.planted.filter((one) => !one.kept).map((one) => one.id))
  const goingFiles = new Set(gone)
  const touched = differences(before, new Map([...after].filter(([name]) => before.has(name)))).filter((name) => {
    if (goingFiles.has(name)) return false
    const held = recordsOf(before.get(name) ?? Buffer.alloc(0))
    return !held.some((each) => goingIds.has(text(each.value['id'])) || goingIds.has(text(each.value['event'])))
  })
  for (const name of touched) miss(`${name} held nothing that was due and changed or went`)

  const events = store.planted.filter((one) => !one.kept)
  return {
    misses,
    measured: {
      policy: config.policy,
      retentionDays: config.days,
      waitingDays: Math.max(config.days, FLOOR),
      removed: {events: events.length, drafts: 1, snapshotFiles: store.oldSnapshot.length},
      kept: {events: store.planted.length - events.length, drafts: 1, snapshotFiles: store.youngSnapshot.length},
      eventAgesRemoved: events.map((one) => `${one.state}:${one.age}`),
      eventAgesKept: store.planted.filter((one) => one.kept).map((one) => `${one.state}:${one.age}`),
      canariesSearched: marks.length,
      filesSearched: after.size,
      promptExpiredGaps: gaps.filter((gap) => gap['reason'] === 'prompt-expired').length,
      filesComparedByteForByte: [...before.keys()].filter((name) => after.has(name)).length,
    },
  }
}

const EDGE_SECONDS = 30

type Gone = {space: Space; planted: Planted[]}

async function addWorktree(scratch: string, main: Space): Promise<Space> {
  const other = join(scratch, 'worktree')
  await must('git', ['worktree', 'add', '-q', '-b', 'other', other], {cwd: main.root, env: main.env})
  const root = realpathSync(other)
  return {...main, root, data: join(main.dataHome, 'napl', 'workspaces', sha256(root).slice(0, 16))}
}

async function committedSpace(scratch: string, name: string, bin: string, policy: number | null, dataHome?: string) {
  const space = await workspace(scratch, name, bin, dataHome)
  writePolicy(space, policy)
  await must('git', ['add', '-A'], {cwd: space.root, env: space.env})
  await must('git', ['commit', '-q', '-m', 'start'], {cwd: space.root, env: space.env})
  return space
}

async function populated(space: Space, name: string, policy: number | null, cases: Case[]): Promise<Gone> {
  await hook(space, 'session-start', name, {source: 'startup'})
  const seed = `seed ${canary(name)}`
  await prompted(space, name, seed)
  const template = eventTemplate(space, seed)
  const config = {name, policy, days: policy ?? FLOOR}
  return {space, planted: plant(space, template, config, cases)}
}

function ownFiles(main: Space, needle: string): string[] {
  return (holding(main.data, [needle]).get(needle) ?? []).map((file) => `the main checkout's ${file}`)
}

function promptGaps(main: Space, id: string): number {
  return [...tree(join(main.data, 'segments')).values()]
    .flatMap(recordsOf)
    .filter((one) => one.value['reason'] === 'prompt-expired' && text(one.value['detail']).includes(id)).length
}

function edgeCase(): Case {
  return {state: 'waiting', age: FLOOR - (EDGE_SECONDS * 1000) / DAY, kept: true, group: 'edge'}
}

async function removedCheckouts(scratch: string, bin: string, sweeper: string): Promise<Judgement> {
  const base = join(scratch, bin === sweeper ? 'removed' : 'removed-control')
  mkdirSync(base, {recursive: true})
  const main = await committedSpace(base, 'main', bin, 7)
  const worktree = await populated(await addWorktree(base, main), 'side', 7, [
    {state: 'waiting', age: 200, kept: false, group: 'waiting'},
    {state: 'deferred', age: 200, kept: false, group: 'deferred'},
    {state: 'decided', age: 8, kept: false, group: 'decided'},
    edgeCase(),
  ])
  const edgeDue = Date.now() + EDGE_SECONDS * 1000
  const lostSpace = await committedSpace(base, 'lost', bin, null, main.dataHome)
  const lost = await populated(lostSpace, 'lost', null, [
    {state: 'waiting', age: 200, kept: false, group: 'waiting'},
    {state: 'decided', age: FLOOR + 1, kept: false, group: 'decided'},
  ])
  await must('git', ['worktree', 'remove', '--force', worktree.space.root], {cwd: main.root, env: main.env})
  rmSync(lost.space.root, {recursive: true, force: true})

  const sessions = async () => {
    for (const session of ['first', 'second', 'third']) {
      await hook(main, 'session-start', session, {source: 'startup'}, sweeper)
    }
  }
  const status = async () => must(bin, ['status'], {cwd: main.root, env: main.env})
  const misses: string[] = []
  const miss = (what: string) => misses.push(`removed checkouts: ${what}: napl hook claude-code session-start`)
  const everywhere = (mark: string) => holding(main.dataHome, [mark]).get(mark) ?? []
  await sessions()

  const gone = [
    {label: 'a removed worktree', reported: true, planted: worktree.planted},
    {label: 'a removed repository', reported: false, planted: lost.planted},
  ]
  for (const {label, reported, planted} of gone) {
    for (const one of planted.filter((each) => !each.kept)) {
      const what = `${one.state} prompt of ${Math.round(one.age)} days of ${label}`
      const where = everywhere(one.canary)
      if (where.length > 0) miss(`${what} is still there in ${where.join(', ')}`)
      const expected = reported && one.state !== 'decided' ? 1 : 0
      const found = promptGaps(main, one.id)
      if (found !== expected) miss(`${what} left ${found} prompt-expired gaps in the main checkout, not ${expected}`)
    }
  }
  const measured = {
    removed: ['a linked worktree (retention 7)', 'a repository (no retention recorded)'],
    promptsDue: gone.flatMap((one) => one.planted).filter((one) => !one.kept).length,
  }
  const edge = worktree.planted.find((one) => one.kept)
  if (edge === undefined) throw new Error('setup: no prompt at the edge of its day')
  if (bin !== sweeper) return {misses, measured}

  const quoted = (await status()).includes(edge.canary)
  const copies = ownFiles(main, edge.canary)
  const kept = everywhere(edge.canary).length
  if (Date.now() >= edgeDue) throw new Error(`setup: the first pass took over ${EDGE_SECONDS} seconds`)
  if (kept === 0) miss('a waiting prompt of a removed worktree is gone before its day')
  if (!quoted) miss('the main checkout shows no preview of a prompt that is kept')
  if (copies.length > 0) miss(`the preview is stored in ${copies.join(', ')}`)

  await new Promise((done) => setTimeout(done, edgeDue - Date.now() + 1000))
  if ((await status()).includes(edge.canary)) miss('the main checkout still shows the preview of a due prompt')
  await sessions()
  const left = everywhere(edge.canary)
  if (left.length > 0) miss(`a prompt that passed its day is still there in ${left.join(', ')}`)
  if (promptGaps(main, edge.id) !== 1) miss('the prompt that passed its day left no single prompt-expired gap')
  return {misses, measured: {...measured, previewShownWhileKept: quoted, secondsToTheEdge: EDGE_SECONDS}}
}

type Loose = {label: string; space: Space; days: number; planted: Planted[]; gone: boolean}

async function loose(base: string, name: string, bin: string, main: Space, napl: boolean): Promise<Space> {
  const folder = join(base, name)
  mkdirSync(folder)
  const root = realpathSync(folder)
  if (napl) await must(bin, ['init'], {cwd: root, env: main.env})
  return {...main, root, data: join(main.dataHome, 'napl', 'workspaces', sha256(root).slice(0, 16))}
}

async function looseKind(label: string, space: Space, policy: number | null, gone: boolean): Promise<Loose> {
  if (policy !== null) writePolicy(space, policy)
  const days = policy ?? FLOOR
  await hook(space, 'session-start', 'loose', {source: 'startup'})
  const seed = `seed ${canary(label)}`
  await hook(space, 'prompt', 'loose', {prompt: seed})
  const cases: Case[] = [
    {state: 'decided', age: days - 1, kept: true, group: 'young'},
    {state: 'decided', age: days + 1, kept: false, group: 'decided'},
    {state: 'waiting', age: days + 1, kept: false, group: 'waiting'},
  ]
  const config = {name: gone ? 'gone' : 'torn', policy, days}
  return {label, space, days, gone, planted: plant(space, eventTemplate(space, seed), config, cases)}
}

async function looseKinds(scratch: string, bin: string, sweeper: string): Promise<Judgement> {
  const base = join(scratch, bin === sweeper ? 'loose' : 'loose-control')
  mkdirSync(base, {recursive: true})
  const main = await committedSpace(base, 'main', bin, null)
  const kinds = [
    await looseKind('a folder outside git', await loose(base, 'outside', bin, main, true), 120, true),
    await looseKind('a folder without .napl', await loose(base, 'bare', bin, main, false), null, true),
    await looseKind('a directory with no readable record', await loose(base, 'torn', bin, main, true), 120, false),
  ]
  for (const kind of kinds.filter((each) => !each.gone)) {
    writeFileSync(join(kind.space.data, 'checkout.json'), '{"v":1,"root":""')
  }
  const misses: string[] = []
  const sessions = async (quietDays: number) => {
    for (const kind of kinds) setAge(kind.space, [...tree(kind.space.data).keys()], quietDays)
    for (const session of ['first', 'second', 'third']) {
      await hook(main, 'session-start', session, {source: 'startup'}, sweeper)
    }
  }
  const judge = (when: string, kept: (kind: Loose, one: Planted) => boolean) => {
    for (const kind of kinds) {
      for (const one of kind.planted) {
        const there = (holding(main.dataHome, [one.canary]).get(one.canary) ?? []).length > 0
        if (there === kept(kind, one)) continue
        const what = `${one.state} prompt of ${one.age} days of ${kind.label} (retention ${kind.days})`
        const how = there ? 'is still there' : 'is gone before its time'
        misses.push(`loose folders: ${what} ${how} ${when}: napl hook claude-code session-start`)
      }
    }
  }
  await sessions(FLOOR - 1)
  judge('while the folder stands and its directory was written within 90 days', () => true)
  for (const kind of kinds.filter((each) => each.gone)) rmSync(kind.space.root, {recursive: true, force: true})
  await sessions(FLOOR + 1)
  judge('after the folder went or its directory was quiet for 90 days', (_kind, one) => one.kept)
  return {
    misses,
    measured: {
      kinds: kinds.map((kind) => ({kind: kind.label, retentionDays: kind.days})),
      promptsDue: kinds.flatMap((kind) => kind.planted).filter((one) => !one.kept).length,
      promptsKept: kinds.flatMap((kind) => kind.planted).filter((one) => one.kept).length,
    },
  }
}

function standIn(scratch: string): string {
  const path = join(scratch, 'sweeps-nothing')
  writeFileSync(path, '#!/bin/sh\ncat >/dev/null\nexit 0\n')
  chmodSync(path, 0o755)
  return path
}

export async function sweptPart(scratch: string, bin: string): Promise<Part> {
  try {
    const results = await Promise.all(
      CONFIGS.map(async (config) => {
        const space = await workspace(scratch, `sweep-${config.name}`, bin)
        return {config, ...(await sweep(space, config, await prepare(space, config), bin))}
      }),
    )
    const first = CONFIGS[0]
    if (first === undefined) throw new Error('setup: no configuration')
    const controlled = await workspace(scratch, 'sweep-control', bin)
    const nothing = standIn(scratch)
    const control = await sweep(controlled, first, await prepare(controlled, first), nothing)
    const stillThere = control.misses.filter((miss) => miss.includes('is still there')).length
    const removed = await removedCheckouts(scratch, bin, bin)
    const unswept = await removedCheckouts(scratch, bin, nothing)
    const leftByControl = unswept.misses.filter((miss) => miss.includes('is still there')).length
    const loosely = await looseKinds(scratch, bin, bin)
    const untouched = await looseKinds(scratch, bin, nothing)
    const looseByControl = untouched.misses.filter((miss) => miss.includes('is still there')).length
    const reported = stillThere > 0 && leftByControl > 0 && looseByControl > 0
    const measured = {
      configurations: Object.fromEntries(results.map((one) => [one.config.name, one.measured])),
      control: {
        fault: 'a binary whose session-start sweeps nothing',
        reported,
        misses: stillThere,
        missesForRemovedCheckouts: leftByControl,
        missesForLooseFolders: looseByControl,
      },
      removedCheckouts: removed.measured,
      looseFolders: loosely.measured,
    }
    if (!reported) return undecided('vacuous-run: control not reported: the binary that sweeps nothing', measured)
    return judged([...results.flatMap((one) => one.misses), ...removed.misses, ...loosely.misses], measured)
  } catch (error) {
    return undecided(`infra: ${message(error).slice(0, 500)}`)
  }
}

async function filled(space: Space, label: string): Promise<string[]> {
  const module = `shop${label}`
  writeModule(space, module)
  const first = canary(`erase-${label}-prompt`)
  const second = canary(`erase-${label}-asked`)
  const third = canary(`erase-${label}-sentence`)
  await prompted(space, `${label}-one`, `remember ${first}`)
  const event = await prompted(space, `${label}-two`, `change it for ${second}`)
  await propose(space, event, module, `Every quote carries ${third}.`)
  await hook(space, 'stop', `${label}-one`)
  return [first, second, third]
}

export async function erasedPart(scratch: string, bin: string): Promise<Part> {
  try {
    const home = join(scratch, 'shared-data')
    const gone = await workspace(scratch, 'erase-gone', bin, home)
    const other = await workspace(scratch, 'erase-other', bin, home)
    const goneMarks = await filled(gone, 'gone')
    const otherMarks = await filled(other, 'other')
    const env = gone.env
    await must('git', ['add', '-A', '.napl', 'spec'], {cwd: gone.root, env})
    await must('git', ['commit', '-q', '-m', 'start'], {cwd: gone.root, env})
    const misses: string[] = []
    const documented = await must('/bin/sh', ['-c', 'printf %s "$PWD" | sha256sum | cut -c1-16'], {
      cwd: gone.root,
      env: {...env, PWD: gone.root},
    })
    const directory = join(home, 'napl', 'workspaces', documented.trim())
    const before = holding(home, goneMarks)
    for (const mark of goneMarks) {
      const files = before.get(mark) ?? []
      if (files.length === 0) throw new Error(`setup: ${mark} is in no file before the erasure`)
      const outside = files.filter((file) => !join(home, file).startsWith(`${directory}/`))
      if (outside.length > 0) misses.push(`an event canary is outside the documented directory: ${outside.join(', ')}`)
    }
    const committed = tree(join(gone.root, '.napl'))
    const neighbour = tree(other.data)
    const records = tree(directory).size
    rmSync(directory, {recursive: true, force: true})
    const after = holding(home, goneMarks)
    const left = goneMarks.flatMap((mark) => after.get(mark) ?? [])
    if (left.length > 0) misses.push(`after rm -r ${directory} canaries are left in ${left.join(', ')}`)
    const otherChanged = differences(neighbour, tree(other.data))
    if (otherChanged.length > 0) misses.push(`the other workspace changed: ${otherChanged.join(', ')}`)
    const otherSeen = holding(home, otherMarks)
    const otherHeld = otherMarks.filter((mark) => (otherSeen.get(mark) ?? []).length > 0).length
    if (otherHeld !== otherMarks.length) misses.push('the other workspace lost a canary')
    const committedChanged = differences(committed, tree(join(gone.root, '.napl')))
    if (committedChanged.length > 0) misses.push(`committed .napl changed: ${committedChanged.join(', ')}`)

    const stray = join(home, 'napl', 'stray.log')
    writeFileSync(stray, `left over: ${goneMarks[0]}\n`)
    const reported = (holding(home, goneMarks).get(goneMarks[0] ?? '') ?? []).length > 0
    rmSync(stray)

    const again = canary('erase-after')
    await hook(gone, 'session-start', 'later', {source: 'startup'})
    await prompted(gone, 'later', `record ${again}`)
    const recorded = holding(home, [again]).get(again) ?? []
    if (!recorded.some((file) => join(home, file).startsWith(`${directory}/segments/`))) {
      misses.push('the next session did not record again')
    }
    const measured = {
      documented: 'delete $XDG_DATA_HOME/napl/workspaces/<sha256 of the path, 16 hex> (docs data-flow)',
      filesRemoved: records,
      canariesSearched: goneMarks.length,
      canariesLeft: left.length,
      otherWorkspaceFiles: neighbour.size,
      otherWorkspaceFilesChanged: otherChanged.length,
      committedNaplFiles: committed.size,
      committedNaplFilesChanged: committedChanged.length,
      recordsAgain: recorded.length > 0,
      control: {fault: 'a canary left in a stray file under the data root', reported},
    }
    if (!reported) return undecided('vacuous-run: control not reported: the stray copy under the data root', measured)
    return judged(misses, measured)
  } catch (error) {
    return undecided(`infra: ${message(error).slice(0, 500)}`)
  }
}
