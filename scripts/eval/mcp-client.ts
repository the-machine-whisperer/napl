import {spawn, spawnSync} from 'node:child_process'
import type {ChildProcessWithoutNullStreams} from 'node:child_process'
import {createHash} from 'node:crypto'
import {
  accessSync,
  constants,
  copyFileSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import {basename, dirname, join, resolve} from 'node:path'
import {createInterface} from 'node:readline'
import {parseArgs} from 'node:util'

type Json = null | boolean | number | string | Json[] | JsonObject
type JsonObject = {[key: string]: Json}

type Options = {
  corpus: string
  napl: string
  checkNapl: string
  scratch: string
  report: string | null
  omitMarker: boolean
}

type Prompt = {
  id: string
  kind: string
  text: string
  label: string
  contradicts: string
  detail: string
}

type Fixture = {id: string; flow: string; language: string; modules: string[]}

type Sequence = {id: string; flow: string; fixture: Fixture; prompts: Prompt[]}

type Server = {
  call: (method: string, params: JsonObject) => Promise<JsonObject>
  notify: (method: string) => void
  close: () => Promise<number | null>
}

type SentenceView = {id: string; text: string}
type SectionView = {anchor: string; level: number; sentences: SentenceView[]}
type ModuleView = {name: string; path: string; sections: SectionView[]}

type Base = {text: string; view: ModuleView}

type Added = {module: string; text: string}

type Attempt = {args: JsonObject; expect: string | null}

type Plan = {planted: Attempt | null; build: () => Promise<JsonObject>}

type ToolOutcome = {structured: JsonObject; isError: boolean}

type Outcome = {
  prompt: string
  sequence: string
  label: string
  disposition: string
  attempts: number
  refusals: string[]
  planted: string | null
  plantedMatched: boolean
  outcome: string
  proposalId: string | null
}

type ProposalCheck = {
  sequence: string
  prompt: string
  workspace: string
  base: string
  view: ModuleView
  proposal: JsonObject
}

type Context = {
  server: Server
  workspace: string
  sequence: Sequence
  modules: string[]
  codeFiles: Map<string, string>
  added: Map<string, Added>
  created: {module: string; anchor: string} | null
  durable: number
  transient: number
  outcomes: Outcome[]
  proposals: ProposalCheck[]
}

type Vocabulary = {codes: string[]; tools: string[]}

type Totals = {outcomes: Outcome[]; proposals: ProposalCheck[]; codes: Set<string>; exits: (number | null)[]}

const RIG = 'mcp-client'
const EXIT = {pass: 0, fail: 1, 'cannot-decide': 3}
const CODE_EXTENSIONS: Record<string, string> = {typescript: '.ts', python: '.py', go: '.go', rust: '.rs'}
const DISPOSITIONS: Record<string, string> = {amend: 'amended', transient: 'transient', deferred: 'deferred'}
const ZERO_HASH = '0000000000000000'

const isObject = (value: unknown): value is JsonObject =>
  typeof value === 'object' && value !== null && !Array.isArray(value)

const field = (value: Json | undefined, key: string): Json | undefined => (isObject(value) ? value[key] : undefined)

const text = (value: Json | undefined): string => (typeof value === 'string' ? value : '')

const list = (value: Json | undefined): Json[] => (Array.isArray(value) ? value : [])

const parseJson = (line: string): Json => {
  try {
    const value: Json = JSON.parse(line)
    return value
  } catch {
    return null
  }
}

const readJson = (path: string): Json => parseJson(readFileSync(path, 'utf8'))

const sha256 = (value: string): string => createHash('sha256').update(value).digest('hex')

const eventIds = new Map<string, string>()

const eventOf = (prompt: Prompt): string => eventIds.get(prompt.id) ?? ''

const localArea = (workspace: string): string =>
  join(process.env.XDG_DATA_HOME ?? '', 'napl', 'workspaces', sha256(realpathSync(workspace)).slice(0, 16))

const capture = (napl: string, workspace: string, session: string, prompt: Prompt): void => {
  const run = spawnSync(napl, ['hook', 'claude-code', 'prompt'], {
    cwd: workspace,
    encoding: 'utf8',
    input: JSON.stringify({session_id: session, prompt_id: prompt.id, prompt: prompt.text, cwd: workspace}),
  })
  const reply = parseJson(typeof run.stdout === 'string' ? run.stdout : '')
  const note = text(field(field(reply, 'hookSpecificOutput'), 'additionalContext'))
  const id = /this prompt is event (\w{26})/.exec(note)?.[1]
  if (id === undefined) {
    throw new Error(`the prompt hook named no event for ${prompt.id}: ${text(run.stderr)}`)
  }
  eventIds.set(prompt.id, id)
}

const summaryLine = (
  status: keyof typeof EXIT,
  reason: string | null,
  metrics: JsonObject,
  sut: string | null,
): string =>
  JSON.stringify({
    v: 1,
    rig: RIG,
    status,
    reason,
    metrics,
    thresholds: {prompts: 90, completed: 90, invalidProposals: 0, unknownRefusalCodes: 0, plantedMismatched: 0},
    sut: {bin: sut, rev: null},
    seed: null,
  })

const finish = (status: keyof typeof EXIT, reason: string | null, metrics: JsonObject, sut: string | null): never => {
  process.stdout.write(`${summaryLine(status, reason, metrics, sut)}\n`)
  process.exit(EXIT[status])
}

const orElse = <T>(value: T | undefined, fallback: T): T => (value === undefined ? fallback : value)

const optionalPath = (value: string | undefined): string | null => (value === undefined ? null : resolve(value))

const parseOptions = (): Options => {
  const {values} = parseArgs({
    options: {
      corpus: {type: 'string'},
      napl: {type: 'string'},
      'check-napl': {type: 'string'},
      scratch: {type: 'string'},
      report: {type: 'string'},
      'omit-marker': {type: 'boolean'},
    },
  })
  const napl = resolve(orElse(values.napl, ''))
  return {
    corpus: resolve(orElse(values.corpus, 'corpora/amend-60')),
    napl,
    checkNapl: resolve(orElse(values['check-napl'], napl)),
    scratch: resolve(orElse(values.scratch, 'target/rigs/mcp')),
    report: optionalPath(values.report),
    omitMarker: values['omit-marker'] === true,
  }
}

const executable = (path: string): boolean => {
  try {
    accessSync(path, constants.X_OK)
    return true
  } catch {
    return false
  }
}

const toPrompt = (value: Json): Prompt => ({
  id: text(field(value, 'id')),
  kind: text(field(value, 'kind')),
  text: text(field(value, 'text')),
  label: text(field(value, 'draft-label')),
  contradicts: text(field(value, 'contradicts')),
  detail: text(field(value, 'ambiguity')) || text(field(value, 'transient-kind')),
})

const toFixture = (value: Json): Fixture => ({
  id: text(field(value, 'id')),
  flow: text(field(value, 'flow')),
  language: text(field(value, 'language')),
  modules: list(field(value, 'modules')).map(text),
})

const loadSequences = (corpus: string): Sequence[] => {
  const manifest = readJson(join(corpus, 'corpus.json'))
  const fixtures = new Map(list(field(manifest, 'fixtures')).map((item) => [text(field(item, 'id')), toFixture(item)]))
  return list(field(manifest, 'sequences')).map((path) => {
    const raw = readJson(join(corpus, text(path)))
    const fixture = fixtures.get(text(field(raw, 'fixture')))
    if (fixture === undefined) {
      throw new Error(`sequence ${text(path)} names an unknown fixture`)
    }
    return {
      id: text(field(raw, 'sequence')),
      flow: text(field(raw, 'flow')),
      fixture,
      prompts: list(field(raw, 'prompts')).map(toPrompt),
    }
  })
}

const materialisedName = (path: string): string => {
  if (!path.endsWith('.tmpl')) {
    return path
  }
  const stripped = path.slice(0, -'.tmpl'.length)
  const name = basename(stripped)
  const real = name.startsWith('dot-') ? `.${name.slice('dot-'.length)}` : name
  return join(dirname(stripped), real)
}

const walk = (root: string, dir: string): string[] =>
  readdirSync(join(root, dir), {withFileTypes: true}).flatMap((entry) => {
    const path = dir === '' ? entry.name : `${dir}/${entry.name}`
    if (entry.isDirectory()) {
      return walk(root, path)
    }
    return entry.isFile() ? [path] : []
  })

const stubModule = (fixture: Fixture): string =>
  [
    '---',
    `module: ${fixture.id.replaceAll('-', '_')}`,
    'deps: []',
    `targets: [${fixture.language}]`,
    '---',
    '# Requirements',
    '',
  ].join('\n')

const markerDir = (dest: string, omit: boolean): string => (omit ? dest : join(dest, '.napl'))

const materialise = (corpus: string, fixture: Fixture, dest: string, omitMarker: boolean): void => {
  rmSync(dest, {recursive: true, force: true})
  mkdirSync(markerDir(dest, omitMarker), {recursive: true})
  const source = join(corpus, 'fixtures', fixture.id)
  for (const path of walk(source, '')) {
    const target = join(dest, materialisedName(path))
    mkdirSync(dirname(target), {recursive: true})
    copyFileSync(join(source, path), target)
  }
  if (fixture.flow === 'cf') {
    writeFileSync(join(dest, 'requirements.napl'), stubModule(fixture))
  }
}

const assertWorkspaceRoot = (napl: string, dir: string): void => {
  const run = spawnSync(napl, ['init'], {cwd: dir, encoding: 'utf8'})
  const reported = text(field(parseJson(stdoutOf(run)), 'workspaceRoot'))
  if (run.status !== 0 || reported !== realpathSync(dir)) {
    throw new Error(`napl resolved workspaceRoot ${JSON.stringify(reported)} for ${dir}, so it would work outside it`)
  }
}

const startServer = (napl: string, cwd: string): Server => {
  const child: ChildProcessWithoutNullStreams = spawn(napl, ['mcp'], {cwd, stdio: ['pipe', 'pipe', 'pipe']})
  const pending = new Map<number, (message: JsonObject) => void>()
  const closed = new Promise<number | null>((done) => child.on('close', (code) => done(code)))
  child.on('close', () => {
    for (const [id, settle] of pending) {
      settle({id, error: {code: -1, message: 'the server exited'}})
    }
  })
  createInterface({input: child.stdout}).on('line', (line) => {
    const message = parseJson(line)
    const id = field(message, 'id')
    const settle = typeof id === 'number' ? pending.get(id) : undefined
    if (settle !== undefined && isObject(message)) {
      pending.delete(Number(id))
      settle(message)
    }
  })
  let next = 0
  return {
    call: (method, params) =>
      new Promise((done) => {
        next += 1
        pending.set(next, done)
        child.stdin.write(`${JSON.stringify({jsonrpc: '2.0', id: next, method, params})}\n`)
      }),
    notify: (method) => {
      child.stdin.write(`${JSON.stringify({jsonrpc: '2.0', method})}\n`)
    },
    close: () => {
      child.stdin.end()
      return closed
    },
  }
}

const callTool = async (server: Server, name: string, args: JsonObject): Promise<ToolOutcome> => {
  const reply = await server.call('tools/call', {name, arguments: args})
  const result = field(reply, 'result')
  const structured = field(result, 'structuredContent')
  if (!isObject(structured)) {
    throw new Error(`${name} returned no structuredContent: ${JSON.stringify(reply)}`)
  }
  return {structured, isError: field(result, 'isError') === true}
}

const unmarked = (shown: string): string =>
  shown.startsWith('<napl-data>\n') && shown.endsWith('\n</napl-data>')
    ? shown.slice('<napl-data>\n'.length, -'\n</napl-data>'.length).replaceAll('&lt;', '<')
    : shown

const toModule = (value: Json): ModuleView => ({
  name: text(field(value, 'name')),
  path: text(field(value, 'path')),
  sections: list(field(value, 'sections')).map((section) => ({
    anchor: text(field(section, 'anchor')),
    level: Number(field(section, 'level')),
    sentences: list(field(section, 'sentences')).map((sentence) => ({
      id: text(field(sentence, 'id')),
      text: unmarked(text(field(sentence, 'text'))),
    })),
  })),
})

const readState = async (context: Context): Promise<ModuleView[]> => {
  const state = await callTool(context.server, 'napl_state', {depth: 'full'})
  if (state.isError) {
    throw new Error(`napl_state refused: ${JSON.stringify(state.structured)}`)
  }
  return list(field(state.structured, 'modules')).map(toModule)
}

const moduleNamed = async (context: Context, name: string): Promise<ModuleView> => {
  const found = (await readState(context)).find((module) => module.name === name)
  if (found === undefined) {
    throw new Error(`napl_state lists no module ${name}`)
  }
  return found
}

const lastFilled = (module: ModuleView): SectionView => {
  const filled = module.sections.filter((section) => section.sentences.length > 0)
  const chosen = filled.at(-1) ?? module.sections.at(-1)
  if (chosen === undefined) {
    throw new Error(`module ${module.name} has no section`)
  }
  return chosen
}

const sentencesOf = (module: ModuleView, added: Added): {section: string; sentence: SentenceView}[] =>
  module.sections.flatMap((section) =>
    section.sentences
      .filter((sentence) => added.text.includes(sentence.text))
      .map((sentence) => ({section: section.anchor, sentence})),
  )

const coverOf = (path: string): string => (dirname(path) === '.' ? '' : dirname(path))

const visible = (path: string): boolean => !path.split('/').some((part) => part.startsWith('.'))

const isCode = (path: string, extension: string): boolean =>
  path.endsWith(extension) && visible(path) && !path.includes('node_modules') && !path.includes('test')

const codeFileFor = (workspace: string, module: ModuleView, language: string): string => {
  const extension = orElse(CODE_EXTENSIONS[language], '.ts')
  const files = walk(workspace, coverOf(module.path))
    .filter((path) => isCode(path, extension))
    .toSorted()
  return orElse(
    files.find((path) => basename(path).startsWith(module.name)),
    orElse(files[0], ''),
  )
}

const claim = (context: Context, module: ModuleView, sentence: Json): JsonObject[] => {
  const path = context.codeFiles.get(module.name) ?? ''
  return path === '' ? [] : [{sentence, path, lines: 'file'}]
}

const amendedArgs = (prompt: Prompt, module: string, ops: JsonObject[], attribution: JsonObject[]): JsonObject => ({
  promptEventIds: [eventOf(prompt)],
  disposition: 'amended',
  module,
  ops,
  attribution,
  rationale: `scripted amendment for ${prompt.id}`,
})

const moduleFor = (context: Context): string => context.modules[(context.durable - 1) % context.modules.length] ?? ''

const appendedLines = (body: string): Json => {
  const lines = body.split('\n').length - 1
  const first = body.endsWith('\n\n') ? lines + 1 : lines + 2
  return {promptLines: [first, first + 2]}
}

const sentencesIn = (body: string): string[] =>
  body
    .split(/(?<=[.!?])\s+/)
    .map((sentence) => sentence.trim())
    .filter((sentence) => sentence !== '')

const firstAnchor = (module: ModuleView): string => (module.sections.length === 0 ? '' : module.sections[0].anchor)

const collidingSection = (
  prompt: Prompt,
  name: string,
  op: JsonObject,
  attribution: JsonObject[],
  existing: string,
): Attempt | null =>
  existing === ''
    ? null
    : {args: amendedArgs(prompt, name, [{...op, anchor: existing}], attribution), expect: 'anchor-collision'}

const planSection = async (context: Context, prompt: Prompt): Promise<Plan> => {
  const name = moduleFor(context)
  const module = await moduleNamed(context, name)
  const body = readFileSync(join(context.workspace, module.path), 'utf8')
  const op = {op: 'add-section', title: `Requirement ${prompt.id}`, level: 2, sentences: sentencesIn(prompt.text)}
  const attribution = claim(context, module, appendedLines(body))
  context.created = {module: name, anchor: `requirement-${prompt.id}`}
  return {
    planted: collidingSection(prompt, name, op, attribution, firstAnchor(module)),
    build: async () => amendedArgs(prompt, name, [op], attribution),
  }
}

const firstSentence = (section: SectionView): string | null =>
  section.sentences.length === 0 ? null : section.sentences[0].id

const claimFor = (context: Context, module: ModuleView, sentence: string | null): JsonObject[] =>
  sentence === null ? [] : claim(context, module, sentence)

const outsideCover = (prompt: Prompt, name: string, op: JsonObject, attribution: JsonObject[]): Attempt | null =>
  attribution.length === 0
    ? null
    : {
        args: amendedArgs(
          prompt,
          name,
          [op],
          attribution.map((entry) => ({...entry, path: '../outside.ts'})),
        ),
        expect: 'attribution-out-of-cover',
      }

const planParagraph = async (context: Context, prompt: Prompt): Promise<Plan> => {
  const name = moduleFor(context)
  const module = await moduleNamed(context, name)
  const section = lastFilled(module)
  const op = {op: 'add-sentence', section: section.anchor, text: prompt.text}
  const attribution = claimFor(context, module, firstSentence(section))
  return {
    planted: outsideCover(prompt, name, op, attribution),
    build: async () => amendedArgs(prompt, name, [op], attribution),
  }
}

const afterId = (last: SentenceView | undefined, stale: boolean): string | null => {
  if (last === undefined) {
    return null
  }
  return stale ? `${last.id.split(':')[0]}:${ZERO_HASH}` : last.id
}

const addSentence = (section: string, sentence: string, after: string | null): JsonObject =>
  after === null ? {op: 'add-sentence', section, text: sentence} : {op: 'add-sentence', section, after, text: sentence}

const afterLast = async (context: Context, prompt: Prompt, name: string, stale: boolean): Promise<JsonObject> => {
  const section = lastFilled(await moduleNamed(context, name))
  const after = afterId(section.sentences.at(-1), stale)
  return amendedArgs(prompt, name, [addSentence(section.anchor, prompt.text, after)], [])
}

const planAfter = async (context: Context, prompt: Prompt): Promise<Plan> => {
  const name = moduleFor(context)
  return {
    planted: {args: await afterLast(context, prompt, name, true), expect: 'sentence-not-found'},
    build: () => afterLast(context, prompt, name, false),
  }
}

const durableAt = (context: Context, ordinal: number): Added | undefined => {
  const prompt = context.sequence.prompts.filter((item) => item.kind === 'durable')[ordinal - 1]
  return prompt === undefined ? undefined : context.added.get(prompt.id)
}

type Located = {module: ModuleView; found: {section: string; sentence: SentenceView}[]}

const locate = async (context: Context, earlier: Added | undefined): Promise<Located | null> => {
  if (earlier === undefined) {
    return null
  }
  const module = await moduleNamed(context, earlier.module)
  return {module, found: sentencesOf(module, earlier)}
}

const modifyPlan = (context: Context, prompt: Prompt, located: Located): Plan => {
  const target = located.found[0].sentence
  const op = {op: 'modify-sentence', sentence: target.id, text: prompt.text}
  const attribution = claim(context, located.module, target.id)
  const same = {...op, text: target.text}
  return {
    planted: {args: amendedArgs(prompt, located.module.name, [same], attribution), expect: 'op-not-applicable'},
    build: async () => amendedArgs(prompt, located.module.name, [op], attribution),
  }
}

const planModify = async (context: Context, prompt: Prompt): Promise<Plan> => {
  const located = await locate(context, durableAt(context, 2))
  if (located === null || located.found.length === 0) {
    return planParagraph(context, prompt)
  }
  return modifyPlan(context, prompt, located)
}

const renameOps = (prompt: Prompt, anchor: string): JsonObject[] => [
  {op: 'rename-section', section: anchor, title: `Requirement ${prompt.id}`},
  {op: 'add-sentence', section: anchor, text: prompt.text},
]

const planRename = async (context: Context, prompt: Prompt): Promise<Plan> => {
  const created = context.created
  if (created === null) {
    return planParagraph(context, prompt)
  }
  return {
    planted: {
      args: amendedArgs(prompt, created.module, renameOps(prompt, 'no-such-section'), []),
      expect: 'reference-unresolvable',
    },
    build: async () => amendedArgs(prompt, created.module, renameOps(prompt, created.anchor), []),
  }
}

const planContradiction = async (context: Context, prompt: Prompt): Promise<Plan> => {
  const located = await locate(context, context.added.get(prompt.contradicts))
  if (located === null || located.found.length === 0) {
    return planParagraph(context, prompt)
  }
  const removals = located.found.map((entry) => ({op: 'remove-sentence', sentence: entry.sentence.id}))
  const ops = [...removals, {op: 'add-sentence', section: located.found[0].section, text: prompt.text}]
  return {planted: null, build: async () => amendedArgs(prompt, located.module.name, ops, [])}
}

const DURABLE_PLANS = [planSection, planParagraph, planAfter, planModify, planRename]

const recordedArgs = (prompt: Prompt): JsonObject => ({
  promptEventIds: [eventOf(prompt)],
  disposition: orElse(DISPOSITIONS[prompt.label], 'deferred'),
  reason: prompt.detail,
})

const planRecorded = async (context: Context, prompt: Prompt): Promise<Plan> => {
  const args = recordedArgs(prompt)
  const first = prompt.kind === 'transient' && context.transient === 1
  return {
    planted: first ? {args: {...args, module: orElse(context.modules[0], '')}, expect: 'usage'} : null,
    build: async () => args,
  }
}

const planDurable = async (context: Context, prompt: Prompt): Promise<Plan> => {
  context.durable += 1
  return orElse(DURABLE_PLANS[context.durable - 1], planParagraph)(context, prompt)
}

const planOther = async (context: Context, prompt: Prompt): Promise<Plan> => {
  context.transient += prompt.kind === 'transient' ? 1 : 0
  return planRecorded(context, prompt)
}

const PLANNERS: Record<string, (context: Context, prompt: Prompt) => Promise<Plan>> = {
  durable: planDurable,
  contradicting: planContradiction,
}

const planFor = (context: Context, prompt: Prompt): Promise<Plan> =>
  orElse(PLANNERS[prompt.kind], planOther)(context, prompt)

const refusalCode = (outcome: ToolOutcome): string => text(field(field(outcome.structured, 'refusal'), 'code'))

const snapshot = (context: Context, args: JsonObject): string => {
  const name = text(args.module)
  const path = context.modules.includes(name) ? modulePath(context, name) : ''
  return path === '' ? '' : readFileSync(join(context.workspace, path), 'utf8')
}

const modulePaths = new Map<string, string>()

const modulePath = (context: Context, name: string): string => modulePaths.get(`${context.workspace}:${name}`) ?? ''

const approve = (context: Context, prompt: Prompt, args: JsonObject, base: Base, id: string): void => {
  const proposal = readJson(join(localArea(context.workspace), 'proposals', `${id}.json`))
  if (!isObject(proposal)) {
    throw new Error(`proposal ${id} is not in the draft area`)
  }
  const path = modulePath(context, text(args.module))
  writeFileSync(join(context.workspace, path), text(field(field(proposal, 'result'), 'text')))
  context.added.set(prompt.id, {module: text(args.module), text: prompt.text})
  context.proposals.push({
    sequence: context.sequence.id,
    prompt: prompt.id,
    workspace: context.workspace,
    base: base.text,
    view: base.view,
    proposal,
  })
}

const attempt = async (context: Context, args: JsonObject): Promise<{outcome: ToolOutcome; base: string}> => {
  const base = snapshot(context, args)
  return {outcome: await callTool(context.server, 'napl_propose', args), base}
}

const plantedRun = async (context: Context, planted: Attempt | null): Promise<string[]> => {
  if (planted === null) {
    return []
  }
  return [refusalCode((await attempt(context, planted.args)).outcome)]
}

const finalRefusals = (outcome: ToolOutcome): string[] => (outcome.isError ? [refusalCode(outcome)] : [])

const nullable = (value: string): string | null => (value === '' ? null : value)

const plantedExpect = (planted: Attempt | null): string | null => (planted === null ? null : planted.expect)

const plantedMatch = (planted: Attempt | null, refusals: string[]): boolean =>
  planted === null || refusals[0] === planted.expect

const runPrompt = async (context: Context, prompt: Prompt): Promise<void> => {
  const plan = await planFor(context, prompt)
  const planted = await plantedRun(context, plan.planted)
  const args = await plan.build()
  const final = await attempt(context, args)
  const outcome = text(field(final.outcome.structured, 'outcome'))
  const proposalId = text(field(final.outcome.structured, 'proposalId'))
  if (outcome === 'proposed') {
    const view = await moduleNamed(context, text(args.module))
    approve(context, prompt, args, {text: final.base, view}, proposalId)
  }
  const refusals = [...planted, ...finalRefusals(final.outcome)]
  context.outcomes.push({
    prompt: prompt.id,
    sequence: context.sequence.id,
    label: prompt.label,
    disposition: text(args.disposition),
    attempts: planted.length + 1,
    refusals,
    planted: plantedExpect(plan.planted),
    plantedMatched: plantedMatch(plan.planted, refusals),
    outcome,
    proposalId: nullable(proposalId),
  })
}

const vocabulary = async (server: Server): Promise<Vocabulary> => {
  const reply = await server.call('tools/list', {})
  const tools = list(field(field(reply, 'result'), 'tools'))
  const propose = tools.find((tool) => field(tool, 'name') === 'napl_propose')
  const code = field(field(field(field(field(propose, 'outputSchema'), 'properties'), 'refusal'), 'properties'), 'code')
  return {codes: list(field(code, 'enum')).map(text), tools: tools.map((tool) => text(field(tool, 'name')))}
}

const openSession = async (options: Options, dir: string): Promise<{server: Server; vocabulary: Vocabulary}> => {
  const server = startServer(options.napl, dir)
  const init = await server.call('initialize', {
    protocolVersion: '2025-11-25',
    capabilities: {},
    clientInfo: {name: RIG, version: '1'},
  })
  if (field(init, 'result') === undefined) {
    throw new Error(`initialize failed: ${JSON.stringify(init)}`)
  }
  server.notify('notifications/initialized')
  return {server, vocabulary: await vocabulary(server)}
}

const prepareModules = async (context: Context, language: string): Promise<void> => {
  for (const module of await readState(context)) {
    modulePaths.set(`${context.workspace}:${module.name}`, module.path)
    context.codeFiles.set(module.name, codeFileFor(context.workspace, module, language))
  }
}

const runSequence = async (options: Options, sequence: Sequence, totals: Totals): Promise<void> => {
  const dir = join(options.scratch, sequence.id)
  materialise(options.corpus, sequence.fixture, dir, options.omitMarker)
  assertWorkspaceRoot(options.napl, dir)
  const session = await openSession(options, dir)
  session.vocabulary.codes.forEach((code) => totals.codes.add(code))
  const context: Context = {
    server: session.server,
    workspace: dir,
    sequence,
    modules: sequence.flow === 'sas' ? sequence.fixture.modules : [sequence.fixture.id.replaceAll('-', '_')],
    codeFiles: new Map(),
    added: new Map(),
    created: null,
    durable: 0,
    transient: 0,
    outcomes: totals.outcomes,
    proposals: totals.proposals,
  }
  await prepareModules(context, sequence.fixture.language)
  for (const prompt of sequence.prompts) {
    capture(options.napl, dir, sequence.id, prompt)
    await runPrompt(context, prompt)
  }
  totals.exits.push(await session.server.close())
}

const blockText = (block: Json, side: string): string => text(field(field(block, side), 'text'))

const blockProblems = (base: string, result: string, block: Json): string[] => [
  ...(base.includes(blockText(block, 'old')) ? [] : ['a canonical old side is not in the base']),
  ...(result.includes(blockText(block, 'new')) ? [] : ['a canonical new side is not in the result']),
]

const canonicalProblems = (base: string, result: string, canonical: Json[]): string[] => [
  ...(canonical.length === 0 ? ['no canonical ops'] : []),
  ...canonical.flatMap((block) => blockProblems(base, result, block)),
]

const stdoutOf = (run: {stdout: unknown}): string => (typeof run.stdout === 'string' ? run.stdout : '')

const collapse = (value: string): string => value.replaceAll(/\s+/g, ' ').trim()

const occurrences = (haystack: string, needle: string): number =>
  needle === '' ? 0 : haystack.split(needle).length - 1

const opsOf = (proposal: JsonObject): JsonObject[] => list(proposal.ops).filter(isObject)

const heading = (level: Json | undefined, title: Json | undefined): string =>
  `${'#'.repeat(Number(level))} ${collapse(text(title))}`

const opTexts = (op: JsonObject): string[] => {
  switch (op.op) {
    case 'add-sentence':
    case 'modify-sentence':
      return [text(op.text)]
    case 'add-section':
      return [heading(op.level, op.title), ...list(op.sentences).map(text)]
    default:
      return []
  }
}

const sectionSpan = (view: ModuleView, anchor: string): SectionView[] => {
  const first = view.sections.findIndex((section) => section.anchor === anchor)
  if (first < 0) {
    return []
  }
  const level = view.sections[first].level
  const next = view.sections.findIndex((section, index) => index > first && section.level <= level)
  return view.sections.slice(first, next < 0 ? view.sections.length : next)
}

const targetedIds = (view: ModuleView, ops: JsonObject[]): Set<string> =>
  new Set(
    ops.flatMap((op) => {
      if (op.op === 'modify-sentence' || op.op === 'remove-sentence') {
        return [text(op.sentence)]
      }
      return op.op === 'remove-section'
        ? sectionSpan(view, text(op.section)).flatMap((section) => section.sentences.map((sentence) => sentence.id))
        : []
    }),
  )

const missingOpTexts = (ops: JsonObject[], result: string): string[] =>
  ops
    .flatMap(opTexts)
    .map(collapse)
    .filter((wanted) => !result.includes(wanted))
    .map((wanted) => `an op text is not in the result: ${wanted}`)

const lostSentences = (view: ModuleView, ops: JsonObject[], result: string): string[] => {
  const gone = targetedIds(view, ops)
  const kept = view.sections
    .flatMap((section) => section.sentences)
    .filter((sentence) => !gone.has(sentence.id))
    .map((sentence) => collapse(sentence.text))
  return [...new Set(kept)]
    .filter((wanted) => kept.filter((other) => other === wanted).length > occurrences(result, wanted))
    .map((wanted) => `a base sentence that no op targets is missing from the result: ${wanted}`)
}

const intentProblems = (check: ProposalCheck, result: string): string[] => {
  const ops = opsOf(check.proposal)
  const collapsed = collapse(result)
  return [
    ...(ops.length === 0 ? ['the proposal carries no ops'] : []),
    ...missingOpTexts(ops, collapsed),
    ...lostSentences(check.view, ops, collapsed),
  ]
}

const checkValid = (status: number | null, stdout: string): boolean =>
  status === 0 && field(parseJson(stdout), 'valid') === true

const checkParses = (options: Options, check: ProposalCheck, result: string): string[] => {
  const path = text(check.proposal.modulePath)
  const dir = join(options.scratch, 'validate', text(check.proposal.id))
  rmSync(dir, {recursive: true, force: true})
  mkdirSync(join(dir, '.napl'), {recursive: true})
  mkdirSync(dirname(join(dir, path)), {recursive: true})
  writeFileSync(join(dir, path), result)
  const run = spawnSync(options.checkNapl, ['check', path], {cwd: dir, encoding: 'utf8'})
  const stdout = stdoutOf(run)
  return checkValid(run.status, stdout) ? [] : [`napl check refused the result: ${stdout.trim()}`]
}

const validateProposal = (options: Options, check: ProposalCheck): string[] => {
  const result = text(field(check.proposal.result, 'text'))
  const problems = [
    ...canonicalProblems(check.base, result, list(check.proposal.canonical)),
    ...intentProblems(check, result),
  ]
  if (sha256(check.base) !== text(check.proposal.base)) {
    problems.push('the base hash is not the hash of the module as it stood')
  }
  if (sha256(result) !== text(field(check.proposal.result, 'hash'))) {
    problems.push('the result hash does not match the result text')
  }
  if (result === check.base) {
    problems.push('the result equals the base')
  }
  return [...problems, ...checkParses(options, check, result)]
}

const validationReport = (options: Options, proposals: ProposalCheck[]): {lines: string[]; invalid: number} => {
  const lines = proposals.map((check) => {
    const problems = validateProposal(options, check)
    const verdict = problems.length === 0 ? 'valid' : `invalid: ${problems.join('; ')}`
    return `${text(check.proposal.id)} ${check.sequence} ${check.prompt} ${text(check.proposal.module)} ${verdict}`
  })
  const invalid = lines.filter((line) => line.includes(' invalid: ')).length
  return {
    lines: [...lines, `proposals=${proposals.length} valid=${proposals.length - invalid} invalid=${invalid}`],
    invalid,
  }
}

const countBy = (items: string[]): JsonObject =>
  Object.fromEntries(
    [...new Set(items)].toSorted().map((item) => [item, items.filter((other) => other === item).length]),
  )

const multiSentenceSections = (proposals: ProposalCheck[]): number =>
  proposals
    .flatMap((check) => opsOf(check.proposal))
    .filter((op) => op.op === 'add-section' && list(op.sentences).length >= 2).length

const metricsOf = (totals: Totals, invalid: number): JsonObject => {
  const {outcomes, codes, exits} = totals
  const refusals = outcomes.flatMap((outcome) => outcome.refusals)
  return {
    prompts: outcomes.length,
    completed: outcomes.filter((outcome) => outcome.outcome === 'recorded' || outcome.outcome === 'proposed').length,
    proposed: outcomes.filter((outcome) => outcome.outcome === 'proposed').length,
    recorded: outcomes.filter((outcome) => outcome.outcome === 'recorded').length,
    dispositions: countBy(outcomes.map((outcome) => outcome.disposition)),
    refusals: countBy(refusals),
    plantedRefusals: outcomes.filter((outcome) => outcome.planted !== null).length,
    plantedMismatched: outcomes.filter((outcome) => !outcome.plantedMatched).length,
    unknownRefusalCodes: refusals.filter((code) => !codes.has(code)).length,
    maxAttempts: Math.max(0, ...outcomes.map((outcome) => outcome.attempts)),
    invalidProposals: invalid,
    multiSentenceSections: multiSentenceSections(totals.proposals),
    serverNonZeroExits: exits.filter((code) => code !== 0).length,
  }
}

const failIf = (failed: boolean, why: string): string | null => (failed ? why : null)

const verdictOf = (metrics: JsonObject, expected: number): string | null => {
  const found = [
    failIf(metrics.prompts !== expected, `prompts ${String(metrics.prompts)} of ${expected}`),
    failIf(
      metrics.completed !== metrics.prompts,
      `completed ${String(metrics.completed)} of ${String(metrics.prompts)}`,
    ),
    failIf(metrics.invalidProposals !== 0, `invalid proposals ${String(metrics.invalidProposals)}`),
    failIf(metrics.multiSentenceSections === 0, 'no add-section carried two sentences, so a dropped one is invisible'),
    failIf(metrics.unknownRefusalCodes !== 0, 'a refusal code outside the vocabulary'),
    failIf(metrics.plantedMismatched !== 0, 'a planted flaw drew the wrong refusal'),
    failIf(metrics.serverNonZeroExits !== 0, 'a server exited non-zero'),
  ].filter((failure) => failure !== null)
  return found.length === 0 ? null : found.join('; ')
}

const writeReport = (report: string | null, outcomes: Outcome[], validation: string[], codes: Set<string>): void => {
  if (report === null) {
    return
  }
  mkdirSync(report, {recursive: true})
  writeFileSync(join(report, 'outcomes.jsonl'), outcomes.map((outcome) => `${JSON.stringify(outcome)}\n`).join(''))
  writeFileSync(join(report, 'validation.txt'), `${validation.join('\n')}\n`)
  writeFileSync(join(report, 'vocabulary.txt'), `${[...codes].toSorted().join('\n')}\n`)
}

const main = async (): Promise<void> => {
  const options = parseOptions()
  if (!executable(options.napl)) {
    finish('cannot-decide', 'sut-absent', {}, null)
  }
  process.env.XDG_DATA_HOME = join(options.scratch, 'data-home')
  rmSync(process.env.XDG_DATA_HOME, {recursive: true, force: true})
  const sequences = loadSequences(options.corpus)
  const expected = sequences.reduce((sum, sequence) => sum + sequence.prompts.length, 0)
  const totals: Totals = {outcomes: [], proposals: [], codes: new Set<string>(), exits: []}
  for (const sequence of sequences) {
    process.stderr.write(`sequence ${sequence.id} on ${sequence.fixture.id}\n`)
    await runSequence(options, sequence, totals)
  }
  const validation = validationReport(options, totals.proposals)
  writeReport(options.report, totals.outcomes, validation.lines, totals.codes)
  const metrics = metricsOf(totals, validation.invalid)
  const failure = verdictOf(metrics, expected)
  finish(failure === null ? 'pass' : 'fail', failure, metrics, options.napl)
}

main().catch((error: unknown) => {
  process.stderr.write(`${error instanceof Error ? (error.stack ?? error.message) : String(error)}\n`)
  finish('cannot-decide', 'infra', {}, null)
})
