#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/../.." && pwd)"

if ! command -v node >/dev/null 2>&1; then
  printf '%s\n' 'cannot-decide/tool-absent:node' >&2
  printf '%s\n' '{"v":1,"rig":"V-38","status":"cannot-decide","reason":"tool-absent:node","metrics":{},"thresholds":{},"sut":{"bin":null,"rev":null},"seed":null}'
  exit 3
fi

export NAPL_REPLAY_ROOT="$repo_root"
exec node --experimental-strip-types --no-warnings --input-type=module-typescript - "$@" <<'TS'
import {spawnSync} from 'node:child_process'
import {
  accessSync,
  constants,
  copyFileSync,
  existsSync,
  lstatSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  realpathSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs'
import {homedir} from 'node:os'
import {basename, delimiter, dirname, isAbsolute, join, relative, sep} from 'node:path'

type Json = null | boolean | number | string | Json[] | {[key: string]: Json}
type JsonObject = {[key: string]: Json}
type Status = 'pass' | 'fail' | 'cannot-decide'
type Counts = Record<string, number>

type Fixture = {
  id: string
  flow: string
  language: string
  shape: string
  tool: string
  cwd: string
  test: string[]
  links: Record<string, string>
  modules: string[]
}

type Prompt = {
  id: string
  sequence: string
  flow: string
  position: number
  kind: string
  draftLabel: string
}

type Corpus = {
  fixtures: Fixture[]
  prompts: Map<string, Prompt>
  sequenceIds: string[]
  harnesses: string[]
  flows: string[]
  labelDispositions: Map<string, string[]>
  expected: Counts
}

type FixtureReport = {
  id: string
  flow: string
  tool: string
  materialised: boolean
  files: number
  commit: string | null
  tests: Status
  reason: string | null
  log: string
}

const rig = 'V-38'
const exitCodes: Record<Status, number> = {pass: 0, fail: 1, 'cannot-decide': 3}
const harnessNames = ['claude-code', 'codex']
const flowNames = ['cf', 'sas']
const kinds = ['durable', 'transient', 'contradicting', 'ambiguous']
const napltargets = ['rust', 'typescript']
const targetManifests: Record<string, string> = {rust: 'Cargo.toml.tmpl', typescript: 'package.json.tmpl'}
const promptKeys: Record<string, string[]> = {
  durable: ['id', 'position', 'kind', 'text', 'draft-label', 'label'],
  transient: ['id', 'position', 'kind', 'transient-kind', 'text', 'draft-label', 'label'],
  contradicting: ['id', 'position', 'kind', 'contradicts', 'text', 'draft-label', 'label'],
  ambiguous: ['id', 'position', 'kind', 'ambiguity', 'text', 'draft-label', 'label'],
}
const schemaKeywords = new Set([
  '$schema',
  '$id',
  'title',
  'description',
  'type',
  'additionalProperties',
  'required',
  'properties',
  'const',
  'enum',
  'pattern',
  'minimum',
  'maximum',
  'minLength',
  'items',
])
const usageText = [
  'usage: scripts/eval/replay.sh --corpus <name> [--dry-run] [--harness claude-code|codex] [--flow cf|sas]',
  '  --dry-run  validate the corpus and the outcome schema, materialise every fixture under',
  '             target/rigs/<corpus>/ and run its own tests. Never starts a harness.',
  '  without --dry-run the corpus is replayed on a live harness configured through',
  '  NAPL_REPLAY_CLAUDE_CODE_BIN, NAPL_REPLAY_CLAUDE_CODE_HOME, NAPL_REPLAY_CODEX_BIN,',
  '  NAPL_REPLAY_CODEX_HOME and NAPL_LIVE_TOKEN_CAP. The CLIs on PATH are never used.',
].join('\n')

const repoRoot = process.env.NAPL_REPLAY_ROOT ?? process.cwd()
const args = process.argv.slice(process.argv[1] === '-' ? 2 : 1)

const log = (line: string): void => {
  process.stderr.write(`${line}\n`)
}

const isObject = (value: Json | undefined): value is JsonObject =>
  typeof value === 'object' && value !== null && !Array.isArray(value)

const isStringArray = (value: Json | undefined): value is string[] =>
  Array.isArray(value) && value.every((item) => typeof item === 'string')

const text = (object: JsonObject, key: string): string | null => {
  const value = object[key]
  return typeof value === 'string' ? value : null
}

const integer = (object: JsonObject, key: string): number | null => {
  const value = object[key]
  return typeof value === 'number' && Number.isInteger(value) ? value : null
}

const sameSet = (a: string[], b: string[]): boolean =>
  a.length === b.length && a.toSorted().join('\n') === b.toSorted().join('\n')

const gitRev = (): string | null => {
  const result = spawnSync('git', ['-C', repoRoot, 'rev-parse', 'HEAD'], {encoding: 'utf8'})
  return result.status === 0 ? result.stdout.trim() : null
}

const finish = (status: Status, reason: string | null, metrics: Counts, thresholds: Counts): never => {
  if (status !== 'pass') {
    log(`${status}/${reason ?? 'unknown'}`)
  }
  const summary = {
    v: 1,
    rig,
    status,
    reason: status === 'pass' ? null : reason,
    metrics,
    thresholds,
    sut: {bin: null, rev: gitRev()},
    seed: null,
  }
  process.stdout.write(`${JSON.stringify(summary)}\n`)
  process.exit(exitCodes[status])
}

const usage = (message: string): never => {
  log(`usage error: ${message}`)
  log(usageText)
  process.exit(2)
}

type Options = {corpus: string; dryRun: boolean; harness: string | null; flow: string | null}

const parseArgs = (argv: string[]): Options => {
  const options: Options = {corpus: '', dryRun: false, harness: null, flow: null}
  for (let index = 0; index < argv.length; index += 1) {
    const flag = argv[index]
    const value = argv[index + 1]
    if (flag === '--help' || flag === '-h') {
      log(usageText)
      process.exit(0)
    }
    if (flag === '--dry-run') {
      options.dryRun = true
      continue
    }
    if (flag !== '--corpus' && flag !== '--harness' && flag !== '--flow') {
      return usage(`unknown argument ${flag}`)
    }
    if (value === undefined || value.startsWith('--')) {
      return usage(`${flag} needs a value`)
    }
    index += 1
    if (flag === '--corpus') {
      options.corpus = value
    } else if (flag === '--harness') {
      options.harness = value
    } else {
      options.flow = value
    }
  }
  if (!/^[a-z0-9][a-z0-9-]*$/.test(options.corpus)) {
    return usage('--corpus <name> is required')
  }
  if (options.harness !== null && !harnessNames.includes(options.harness)) {
    return usage(`--harness must be one of ${harnessNames.join(', ')}`)
  }
  if (options.flow !== null && !flowNames.includes(options.flow)) {
    return usage(`--flow must be one of ${flowNames.join(', ')}`)
  }
  return options
}

const readJson = (path: string, errors: string[]): Json => {
  try {
    const parsed: Json = JSON.parse(readFileSync(path, 'utf8'))
    return parsed
  } catch (error) {
    errors.push(`${path}: ${error instanceof Error ? error.message : String(error)}`)
    return null
  }
}

const walkFiles = (root: string, dir: string, out: string[]): string[] => {
  for (const name of readdirSync(dir).toSorted()) {
    const path = join(dir, name)
    if (lstatSync(path).isDirectory()) {
      out.push(`${relative(root, path)}${sep}`)
      walkFiles(root, path, out)
    } else {
      out.push(relative(root, path))
    }
  }
  return out
}

const inertViolations = (corpusDir: string): string[] =>
  walkFiles(corpusDir, corpusDir, [])
    .filter((path) => {
      const name = basename(path)
      return (
        path.endsWith(`${sep}.napl${sep}`) ||
        path === `.napl${sep}` ||
        /\.napl$|\.(\u{1F9D1}|\u{1F916})$/u.test(path) ||
        name === 'package.json' ||
        name === 'Cargo.toml'
      )
    })
    .map((path) => `not inert (Z-4): ${path}`)

const forbiddenDashes = [0x2014, 0x2013].map((code) => String.fromCodePoint(code))

const checkText = (where: string, value: string, errors: string[]): void => {
  if (value.trim().length === 0 || value.length > 600) {
    errors.push(`${where}: text must be 1 to 600 characters`)
  }
  if (forbiddenDashes.some((dash) => value.includes(dash))) {
    errors.push(`${where}: text holds an em or en dash`)
  }
  if (/\p{Extended_Pictographic}/u.test(value)) {
    errors.push(`${where}: text holds an emoji`)
  }
}

const frontmatter = (source: string): Map<string, string> => {
  const fields = new Map<string, string>()
  const match = /^---\n([\s\S]*?)\n---\n/.exec(source)
  if (!match) {
    return fields
  }
  for (const line of match[1].split('\n')) {
    const pair = /^([a-z]+):\s*(.*)$/.exec(line)
    if (pair) {
      fields.set(pair[1], pair[2].trim())
    }
  }
  return fields
}

const listField = (value: string | undefined): string[] | null => {
  const match = /^\[(.*)\]$/.exec(value ?? '')
  if (!match) {
    return null
  }
  return match[1]
    .split(',')
    .map((item) => item.trim())
    .filter((item) => item.length > 0)
}

const checkWorkspace = (fixture: Fixture, dir: string, errors: string[]): void => {
  const prompts = walkFiles(dir, dir, []).filter((path) => path.endsWith('.napl.tmpl'))
  const where = `fixture ${fixture.id}`
  if (fixture.flow === 'cf') {
    if (prompts.length > 0) {
      errors.push(`${where}: a code-first fixture holds .napl templates`)
    }
    return
  }
  const modules: string[] = []
  const deps: string[] = []
  for (const path of prompts) {
    const fields = frontmatter(readFileSync(join(dir, path), 'utf8'))
    const module = fields.get('module') ?? ''
    const targets = listField(fields.get('targets'))
    const declared = listField(fields.get('deps'))
    if (!/^[a-z][a-z0-9-]*$/.test(module) || targets === null || declared === null || targets.length === 0) {
      errors.push(`${where}: ${path} lacks module, deps or targets frontmatter`)
      continue
    }
    if (dirname(path) !== fixture.cwd) {
      errors.push(`${where}: ${path} is not in the crate directory ${fixture.cwd}`)
    }
    for (const target of targets) {
      if (!napltargets.includes(target)) {
        errors.push(`${where}: ${path} names unknown target ${target}`)
      } else if (!existsSync(join(dir, fixture.cwd, targetManifests[target]))) {
        errors.push(`${where}: ${path} targets ${target} but ${fixture.cwd} has no ${targetManifests[target]}`)
      }
    }
    modules.push(module)
    deps.push(...declared)
  }
  if (!sameSet(modules, fixture.modules)) {
    errors.push(`${where}: modules ${modules.join(',')} differ from the declared ${fixture.modules.join(',')}`)
  }
  for (const dep of deps) {
    if (!modules.includes(dep)) {
      errors.push(`${where}: dependency ${dep} is not a module of the workspace`)
    }
  }
}

const parseFixture = (value: Json, errors: string[]): Fixture | null => {
  if (!isObject(value)) {
    errors.push('corpus.json: a fixture is not an object')
    return null
  }
  const id = text(value, 'id') ?? ''
  const fields = ['flow', 'language', 'shape', 'tool', 'cwd'].map((key) => text(value, key))
  const test = value.test
  const links = value.links ?? {}
  const modules = value.modules ?? []
  if (!/^[a-z0-9-]+$/.test(id) || fields.some((field) => field === null) || !isStringArray(test) || test.length === 0) {
    errors.push(`corpus.json: fixture ${id || '?'} needs id, flow, language, shape, tool, cwd and test`)
    return null
  }
  if (!isObject(links) || !Object.values(links).every((target) => typeof target === 'string')) {
    errors.push(`corpus.json: fixture ${id} has malformed links`)
    return null
  }
  if (!isStringArray(modules)) {
    errors.push(`corpus.json: fixture ${id} has malformed modules`)
    return null
  }
  const linkMap: Record<string, string> = {}
  for (const [path, target] of Object.entries(links)) {
    linkMap[path] = typeof target === 'string' ? target : ''
  }
  const [flow = '', language = '', shape = '', tool = '', cwd = ''] = fields.map((field) => field ?? '')
  return {id, flow, language, shape, tool, cwd, test, links: linkMap, modules}
}

const checkPrompt = (
  value: Json,
  sequence: string,
  flow: string,
  corpusLabels: {kindLabels: Map<string, string>; transientKinds: string[]},
  errors: string[],
): (Prompt & {contradicts: string | null; transientKind: string | null}) | null => {
  if (!isObject(value)) {
    errors.push(`${sequence}: a prompt is not an object`)
    return null
  }
  const id = text(value, 'id') ?? '?'
  const where = `${sequence}/${id}`
  const position = integer(value, 'position')
  const kind = text(value, 'kind') ?? ''
  const draftLabel = text(value, 'draft-label') ?? ''
  const prompt = text(value, 'text') ?? ''
  if (position === null || position < 1 || position > 10) {
    errors.push(`${where}: position must be an integer from 1 to 10`)
    return null
  }
  if (id !== `${sequence}-${String(position).padStart(2, '0')}`) {
    errors.push(`${where}: id must be ${sequence}-${String(position).padStart(2, '0')}`)
  }
  if (!kinds.includes(kind)) {
    errors.push(`${where}: unknown kind ${kind}`)
    return null
  }
  const allowed = promptKeys[kind]
  const keys = Object.keys(value)
  for (const key of keys) {
    if (!allowed.includes(key)) {
      errors.push(`${where}: unexpected key ${key} for a ${kind} prompt`)
    }
  }
  for (const key of allowed) {
    if (!keys.includes(key)) {
      errors.push(`${where}: missing key ${key}`)
    }
  }
  if (text(value, 'label') !== 'pending-raters') {
    errors.push(`${where}: label must be pending-raters until raters freeze it`)
  }
  if (draftLabel !== corpusLabels.kindLabels.get(kind)) {
    errors.push(`${where}: draft-label ${draftLabel} disagrees with kind ${kind}`)
  }
  checkText(where, prompt, errors)
  const transientKind = text(value, 'transient-kind')
  if (kind === 'transient' && (transientKind === null || !corpusLabels.transientKinds.includes(transientKind))) {
    errors.push(`${where}: transient-kind must be one of ${corpusLabels.transientKinds.join(', ')}`)
  }
  const ambiguity = text(value, 'ambiguity')
  if (kind === 'ambiguous') {
    checkText(`${where} ambiguity`, ambiguity ?? '', errors)
  }
  return {id, sequence, flow, position, kind, draftLabel, contradicts: text(value, 'contradicts'), transientKind}
}

const checkSequence = (
  path: string,
  value: Json,
  corpus: Corpus,
  corpusLabels: {kindLabels: Map<string, string>; transientKinds: string[]},
  mix: Counts,
  errors: string[],
): string | null => {
  if (!isObject(value) || !Array.isArray(value.prompts)) {
    errors.push(`${path}: a sequence needs a prompts array`)
    return null
  }
  const sequence = text(value, 'sequence') ?? ''
  const flow = text(value, 'flow') ?? ''
  const fixtureId = text(value, 'fixture') ?? ''
  if (value.v !== 1 || !/^(cf|sas)-\d{2}$/.test(sequence) || !sequence.startsWith(`${flow}-`)) {
    errors.push(`${path}: needs v 1 and a sequence id that starts with its flow`)
    return null
  }
  if (basename(path) !== `${sequence}.json`) {
    errors.push(`${path}: file name must be ${sequence}.json`)
  }
  const fixture = corpus.fixtures.find((candidate) => candidate.id === fixtureId)
  if (!fixture || fixture.flow !== flow) {
    errors.push(`${path}: fixture ${fixtureId} is missing or not a ${flow} fixture`)
  }
  const prompts = value.prompts
    .map((item) => checkPrompt(item, sequence, flow, corpusLabels, errors))
    .filter((item) => item !== null)
  if (prompts.length !== 10) {
    errors.push(`${path}: has ${prompts.length} well-formed prompts, needs 10`)
  }
  const positions = prompts.map((prompt) => prompt.position).toSorted((a, b) => a - b)
  if (positions.join(',') !== '1,2,3,4,5,6,7,8,9,10') {
    errors.push(`${path}: positions must be exactly 1 to 10, found ${positions.join(',')}`)
  }
  for (const kind of kinds) {
    const found = prompts.filter((prompt) => prompt.kind === kind).length
    if (found !== mix[kind]) {
      errors.push(`${path}: has ${found} ${kind} prompts, the mix needs ${mix[kind]}`)
    }
  }
  const transientKinds = prompts.map((prompt) => prompt.transientKind).filter((kind) => kind !== null)
  if (!sameSet(transientKinds, corpusLabels.transientKinds)) {
    errors.push(`${path}: transient prompts must cover ${corpusLabels.transientKinds.join(', ')} once each`)
  }
  for (const prompt of prompts) {
    if (prompt.kind === 'contradicting') {
      const target = prompts.find((candidate) => candidate.id === prompt.contradicts)
      if (!target || target.kind !== 'durable' || target.position >= prompt.position) {
        errors.push(`${path}: ${prompt.id} must contradict an earlier durable prompt of the same sequence`)
      }
    }
    if (corpus.prompts.has(prompt.id)) {
      errors.push(`${path}: duplicate prompt id ${prompt.id}`)
    }
    corpus.prompts.set(prompt.id, {
      id: prompt.id,
      sequence: prompt.sequence,
      flow: prompt.flow,
      position: prompt.position,
      kind: prompt.kind,
      draftLabel: prompt.draftLabel,
    })
  }
  return fixtureId
}

const typeOf = (value: Json): string => {
  if (value === null) {
    return 'null'
  }
  if (Array.isArray(value)) {
    return 'array'
  }
  if (typeof value === 'number') {
    return Number.isInteger(value) ? 'integer' : 'number'
  }
  return typeof value
}

const compiles = (pattern: string): boolean => {
  try {
    return new RegExp(pattern, 'u').source.length > 0
  } catch {
    return false
  }
}

const checkSchemaShape = (schema: Json, where: string, errors: string[]): void => {
  if (!isObject(schema)) {
    errors.push(`schema ${where}: not an object`)
    return
  }
  for (const key of Object.keys(schema)) {
    if (!schemaKeywords.has(key)) {
      errors.push(`schema ${where}: unsupported keyword ${key}`)
    }
  }
  const properties = schema.properties
  const required = schema.required
  if (required !== undefined && (!isStringArray(required) || !isObject(properties))) {
    errors.push(`schema ${where}: required needs a string array and properties`)
  }
  if (isStringArray(required) && isObject(properties)) {
    for (const key of required) {
      if (!(key in properties)) {
        errors.push(`schema ${where}: required key ${key} has no property`)
      }
    }
  }
  if (isObject(properties)) {
    for (const [key, child] of Object.entries(properties)) {
      checkSchemaShape(child, `${where}.${key}`, errors)
    }
  }
  if (schema.items !== undefined) {
    checkSchemaShape(schema.items, `${where}[]`, errors)
  }
  if (typeof schema.pattern === 'string') {
    if (!compiles(schema.pattern)) {
      errors.push(`schema ${where}: bad pattern`)
    }
  }
}

const validate = (schema: JsonObject, value: Json, where: string, errors: string[]): void => {
  const actual = typeOf(value)
  const types = isStringArray(schema.type) ? schema.type : typeof schema.type === 'string' ? [schema.type] : null
  if (types !== null && !types.includes(actual) && !(actual === 'integer' && types.includes('number'))) {
    errors.push(`${where}: expected ${types.join(' or ')}, found ${actual}`)
    return
  }
  if (schema.const !== undefined && JSON.stringify(schema.const) !== JSON.stringify(value)) {
    errors.push(`${where}: must equal ${JSON.stringify(schema.const)}`)
  }
  if (Array.isArray(schema.enum) && !schema.enum.some((item) => JSON.stringify(item) === JSON.stringify(value))) {
    errors.push(`${where}: ${JSON.stringify(value)} is not one of ${JSON.stringify(schema.enum)}`)
  }
  if (typeof value === 'string') {
    if (typeof schema.pattern === 'string' && !new RegExp(schema.pattern, 'u').test(value)) {
      errors.push(`${where}: ${JSON.stringify(value)} does not match ${schema.pattern}`)
    }
    if (typeof schema.minLength === 'number' && [...value].length < schema.minLength) {
      errors.push(`${where}: shorter than ${schema.minLength}`)
    }
  }
  if (typeof value === 'number') {
    if (typeof schema.minimum === 'number' && value < schema.minimum) {
      errors.push(`${where}: below ${schema.minimum}`)
    }
    if (typeof schema.maximum === 'number' && value > schema.maximum) {
      errors.push(`${where}: above ${schema.maximum}`)
    }
  }
  if (Array.isArray(value) && isObject(schema.items)) {
    const items = schema.items
    value.forEach((item, index) => validate(items, item, `${where}[${index}]`, errors))
  }
  if (isObject(value)) {
    const properties = isObject(schema.properties) ? schema.properties : {}
    for (const key of isStringArray(schema.required) ? schema.required : []) {
      if (!(key in value)) {
        errors.push(`${where}: missing ${key}`)
      }
    }
    for (const [key, child] of Object.entries(value)) {
      const childSchema = properties[key]
      if (isObject(childSchema)) {
        validate(childSchema, child, `${where}.${key}`, errors)
      } else if (schema.additionalProperties === false) {
        errors.push(`${where}: unexpected property ${key}`)
      }
    }
  }
}

const checkOutcome = (schema: JsonObject, record: Json, corpus: Corpus, where: string): string[] => {
  const errors: string[] = []
  validate(schema, record, where, errors)
  if (errors.length > 0 || !isObject(record)) {
    return errors
  }
  const prompt = corpus.prompts.get(text(record, 'prompt') ?? '')
  if (!prompt) {
    return [`${where}: prompt is not in the corpus`]
  }
  if (prompt.sequence !== record.sequence || prompt.flow !== record.flow || prompt.position !== record.position) {
    errors.push(`${where}: sequence, flow or position disagree with the corpus prompt ${prompt.id}`)
  }
  const proposal = record.proposal
  if (record.disposition === 'amended' && !isObject(proposal)) {
    errors.push(`${where}: an amended disposition needs a proposal`)
  }
  if (isObject(proposal)) {
    const attempts = integer(proposal, 'attempts') ?? 0
    const refusals = Array.isArray(proposal.refusals) ? proposal.refusals.length : -1
    const expected = proposal.valid === true ? attempts - 1 : attempts
    if (refusals !== expected) {
      errors.push(`${where}: ${attempts} attempts with valid ${String(proposal.valid)} need ${expected} refusals`)
    }
  }
  return errors
}

const checkSchemaAgainstCorpus = (schema: JsonObject, corpus: Corpus, errors: string[]): void => {
  const properties = isObject(schema.properties) ? schema.properties : {}
  const enumOf = (key: string): string[] => {
    const property = properties[key]
    return isObject(property) && isStringArray(property.enum) ? property.enum : []
  }
  const patternOf = (key: string): RegExp => {
    const property = properties[key]
    return new RegExp(isObject(property) && typeof property.pattern === 'string' ? property.pattern : '^$', 'u')
  }
  if (!sameSet(enumOf('harness'), corpus.harnesses)) {
    errors.push('schema: harness enum differs from the corpus harnesses')
  }
  if (!sameSet(enumOf('flow'), corpus.flows)) {
    errors.push('schema: flow enum differs from the corpus flows')
  }
  for (const [label, dispositions] of corpus.labelDispositions) {
    for (const disposition of dispositions) {
      if (!enumOf('disposition').includes(disposition)) {
        errors.push(`schema: disposition ${disposition} for label ${label} is not in the enum`)
      }
    }
  }
  const sequencePattern = patternOf('sequence')
  const promptPattern = patternOf('prompt')
  for (const id of corpus.sequenceIds) {
    if (!sequencePattern.test(id)) {
      errors.push(`schema: sequence pattern rejects ${id}`)
    }
  }
  for (const id of corpus.prompts.keys()) {
    if (!promptPattern.test(id)) {
      errors.push(`schema: prompt pattern rejects ${id}`)
    }
  }
}

const loadCorpus = (corpusDir: string, name: string, errors: string[]): {corpus: Corpus; metrics: Counts} => {
  const corpus: Corpus = {
    fixtures: [],
    prompts: new Map(),
    sequenceIds: [],
    harnesses: [],
    flows: [],
    labelDispositions: new Map(),
    expected: {},
  }
  const metrics: Counts = {}
  errors.push(...inertViolations(corpusDir))
  const manifest = readJson(join(corpusDir, 'corpus.json'), errors)
  if (!isObject(manifest) || manifest.v !== 1 || manifest.corpus !== name) {
    errors.push(`corpus.json: needs v 1 and corpus ${name}`)
    return {corpus, metrics}
  }
  corpus.harnesses = isStringArray(manifest.harnesses) ? manifest.harnesses : []
  corpus.flows = isStringArray(manifest.flows) ? manifest.flows : []
  if (!sameSet(corpus.harnesses, harnessNames) || !sameSet(corpus.flows, flowNames)) {
    errors.push(`corpus.json: harnesses must be ${harnessNames.join(', ')} and flows ${flowNames.join(', ')}`)
  }
  const mix: Counts = {}
  const expected: Counts = {}
  const rawMix = isObject(manifest.mix) ? manifest.mix : {}
  const rawExpected = isObject(manifest.expected) ? manifest.expected : {}
  for (const kind of kinds) {
    mix[kind] = integer(rawMix, kind) ?? -1
  }
  for (const [key, value] of Object.entries(rawExpected)) {
    if (typeof value === 'number') {
      expected[key] = value
    }
  }
  corpus.expected = expected
  const kindLabels = new Map<string, string>()
  const rawKindLabels = isObject(manifest['kind-draft-labels']) ? manifest['kind-draft-labels'] : {}
  const vocabulary = isStringArray(manifest['label-vocabulary']) ? manifest['label-vocabulary'] : []
  for (const kind of kinds) {
    const label = text(rawKindLabels, kind)
    if (label === null || !vocabulary.includes(label)) {
      errors.push(`corpus.json: kind ${kind} needs a draft label from the vocabulary`)
    } else {
      kindLabels.set(kind, label)
    }
  }
  const rawDispositions = isObject(manifest['label-dispositions']) ? manifest['label-dispositions'] : {}
  for (const label of vocabulary) {
    const dispositions = rawDispositions[label]
    if (!isStringArray(dispositions) || dispositions.length === 0) {
      errors.push(`corpus.json: label ${label} needs its dispositions`)
    } else {
      corpus.labelDispositions.set(label, dispositions)
    }
  }
  const transientKinds = isStringArray(manifest['transient-kinds']) ? manifest['transient-kinds'] : []
  const corpusLabels = {kindLabels, transientKinds}
  const rawFixtures = Array.isArray(manifest.fixtures) ? manifest.fixtures : []
  corpus.fixtures = rawFixtures.map((item) => parseFixture(item, errors)).filter((item) => item !== null)
  const fixtureIds = corpus.fixtures.map((fixture) => fixture.id)
  if (new Set(fixtureIds).size !== fixtureIds.length) {
    errors.push('corpus.json: fixture ids repeat')
  }
  const cfMix: Counts = {}
  for (const fixture of corpus.fixtures) {
    const dir = join(corpusDir, 'fixtures', fixture.id)
    if (!flowNames.includes(fixture.flow)) {
      errors.push(`fixture ${fixture.id}: unknown flow ${fixture.flow}`)
    }
    if (!existsSync(dir) || !statSync(dir).isDirectory()) {
      errors.push(`fixture ${fixture.id}: no directory ${relative(repoRoot, dir)}`)
      continue
    }
    if (!existsSync(join(dir, fixture.cwd))) {
      errors.push(`fixture ${fixture.id}: test directory ${fixture.cwd} is missing`)
    }
    for (const [link, target] of Object.entries(fixture.links)) {
      if (isAbsolute(link) || isAbsolute(target) || !existsSync(join(dir, target))) {
        errors.push(`fixture ${fixture.id}: link ${link} must be relative and point at an existing directory`)
      }
    }
    if (fixture.flow === 'cf') {
      const key = `${fixture.language}/${fixture.shape}`
      cfMix[key] = (cfMix[key] ?? 0) + 1
    }
    checkWorkspace(fixture, dir, errors)
  }
  const wantedMix = isObject(rawExpected['cf-fixture-mix']) ? rawExpected['cf-fixture-mix'] : {}
  const mixKeys = new Set([...Object.keys(wantedMix), ...Object.keys(cfMix)])
  for (const key of mixKeys) {
    if ((cfMix[key] ?? 0) !== (integer(wantedMix, key) ?? 0)) {
      errors.push(
        `corpus.json: ${cfMix[key] ?? 0} code-first fixtures of ${key}, expected ${integer(wantedMix, key) ?? 0}`,
      )
    }
  }
  const sequencePaths = isStringArray(manifest.sequences) ? manifest.sequences : []
  const usedFixtures: string[] = []
  for (const path of sequencePaths) {
    const value = readJson(join(corpusDir, path), errors)
    const fixtureId = checkSequence(path, value, corpus, corpusLabels, mix, errors)
    if (fixtureId !== null) {
      usedFixtures.push(fixtureId)
      corpus.sequenceIds.push(basename(path, '.json'))
    }
  }
  if (!sameSet(usedFixtures, fixtureIds)) {
    errors.push('corpus.json: every fixture must carry exactly one sequence')
  }
  const prompts = [...corpus.prompts.values()]
  const count = (predicate: (prompt: Prompt) => boolean): number => prompts.filter(predicate).length
  metrics.sequences = corpus.sequenceIds.length
  metrics['cf-sequences'] = corpus.sequenceIds.filter((id) => id.startsWith('cf-')).length
  metrics['sas-sequences'] = corpus.sequenceIds.filter((id) => id.startsWith('sas-')).length
  metrics.prompts = prompts.length
  for (const kind of kinds) {
    metrics[kind] = count((prompt) => prompt.kind === kind)
  }
  metrics.amend = count((prompt) => prompt.draftLabel === 'amend')
  metrics['amend-cf'] = count((prompt) => prompt.draftLabel === 'amend' && prompt.flow === 'cf')
  metrics['amend-sas'] = count((prompt) => prompt.draftLabel === 'amend' && prompt.flow === 'sas')
  metrics.transient = count((prompt) => prompt.draftLabel === 'transient')
  metrics.deferred = count((prompt) => prompt.draftLabel === 'deferred')
  metrics['sas-fixtures'] = corpus.fixtures.filter((fixture) => fixture.flow === 'sas').length
  for (const key of [
    'sequences',
    'cf-sequences',
    'sas-sequences',
    'prompts',
    'amend',
    'amend-cf',
    'amend-sas',
    'transient',
    'deferred',
    'sas-fixtures',
  ]) {
    if (metrics[key] !== expected[key]) {
      errors.push(`totals: ${key} is ${metrics[key]}, expected ${expected[key] ?? 'a value in corpus.json'}`)
    }
  }
  const schemaPath = text(manifest, 'outcome-schema') ?? ''
  const examplesPath = text(manifest, 'outcome-examples') ?? ''
  const schema = readJson(join(corpusDir, schemaPath), errors)
  const examples = readJson(join(corpusDir, examplesPath), errors)
  checkSchemaShape(schema, '$', errors)
  if (!isObject(schema) || !isObject(examples)) {
    errors.push('corpus.json: outcome schema and examples must be JSON objects')
    return {corpus, metrics}
  }
  checkSchemaAgainstCorpus(schema, corpus, errors)
  const valid = Array.isArray(examples.valid) ? examples.valid : []
  const invalid = Array.isArray(examples.invalid) ? examples.invalid : []
  valid.forEach((record, index) => errors.push(...checkOutcome(schema, record, corpus, `outcome valid[${index}]`)))
  invalid.forEach((entry, index) => {
    const record = isObject(entry) ? entry.record : null
    const why = isObject(entry) ? (text(entry, 'why') ?? '') : ''
    if (checkOutcome(schema, record ?? null, corpus, `outcome invalid[${index}]`).length === 0) {
      errors.push(`outcome invalid[${index}] (${why}) was accepted by the schema`)
    }
  })
  metrics['outcome-examples-valid'] = valid.length
  metrics['outcome-examples-invalid'] = invalid.length
  if (valid.length === 0 || invalid.length === 0) {
    errors.push('outcome examples need at least one valid and one invalid record')
  }
  return {corpus, metrics}
}

const which = (tool: string): string | null => {
  for (const dir of (process.env.PATH ?? '').split(delimiter)) {
    const candidate = join(dir, tool)
    try {
      accessSync(candidate, constants.X_OK)
      if (statSync(candidate).isFile()) {
        return candidate
      }
    } catch {
      continue
    }
  }
  return null
}

const materialisedName = (path: string): string => {
  if (!path.endsWith('.tmpl')) {
    return path
  }
  const stripped = path.slice(0, -'.tmpl'.length)
  const name = basename(stripped)
  const real = name.startsWith('dot-') ? `.${name.slice('dot-'.length)}` : name
  return dirname(stripped) === '.' ? real : join(dirname(stripped), real)
}

const git = (cwd: string, gitArgs: string[]): {ok: boolean; out: string} => {
  const result = spawnSync(
    'git',
    [
      '-c',
      'core.hooksPath=/dev/null',
      '-c',
      'commit.gpgsign=false',
      '-c',
      'init.defaultBranch=main',
      '-c',
      'user.name=amend-60',
      '-c',
      'user.email=amend-60@example.invalid',
      ...gitArgs,
    ],
    {
      cwd,
      encoding: 'utf8',
      env: {
        ...process.env,
        GIT_CONFIG_NOSYSTEM: '1',
        GIT_AUTHOR_DATE: '2026-01-01T00:00:00Z',
        GIT_COMMITTER_DATE: '2026-01-01T00:00:00Z',
      },
    },
  )
  return {ok: result.status === 0, out: `${result.stdout}${result.stderr}`}
}

const materialise = (fixture: Fixture, source: string, dest: string): {files: number; commit: string | null} => {
  rmSync(dest, {recursive: true, force: true})
  mkdirSync(dest, {recursive: true})
  if (fixture.flow === 'sas') {
    mkdirSync(join(dest, '.napl'))
  }
  const files = walkFiles(source, source, []).filter((path) => !path.endsWith(sep))
  for (const path of files) {
    const target = join(dest, materialisedName(path))
    mkdirSync(dirname(target), {recursive: true})
    copyFileSync(join(source, path), target)
  }
  for (const [link, target] of Object.entries(fixture.links)) {
    const linkPath = join(dest, link)
    mkdirSync(dirname(linkPath), {recursive: true})
    symlinkSync(relative(dirname(linkPath), join(dest, target)), linkPath)
  }
  const steps = [
    ['init', '-q'],
    ['add', '-A'],
    ['commit', '-q', '-m', `fixture ${fixture.id}`],
  ]
  for (const step of steps) {
    const result = git(dest, step)
    if (!result.ok) {
      throw new Error(`git ${step[0]} failed in ${fixture.id}: ${result.out.trim()}`)
    }
  }
  const head = git(dest, ['rev-parse', 'HEAD'])
  return {files: files.length, commit: head.ok ? head.out.trim() : null}
}

const runFixture = (fixture: Fixture, corpusDir: string, rigsDir: string): FixtureReport => {
  const logPath = join(rigsDir, 'logs', `${fixture.id}.log`)
  const report: FixtureReport = {
    id: fixture.id,
    flow: fixture.flow,
    tool: fixture.tool,
    materialised: false,
    files: 0,
    commit: null,
    tests: 'cannot-decide',
    reason: null,
    log: relative(repoRoot, logPath),
  }
  const dest = join(rigsDir, fixture.id)
  try {
    const result = materialise(fixture, join(corpusDir, 'fixtures', fixture.id), dest)
    report.materialised = true
    report.files = result.files
    report.commit = result.commit
  } catch (error) {
    report.tests = 'fail'
    report.reason = `materialise: ${error instanceof Error ? error.message : String(error)}`
    writeFileSync(logPath, `${report.reason}\n`)
    return report
  }
  if (which(fixture.tool) === null) {
    report.reason = `tool-absent:${fixture.tool}`
    writeFileSync(logPath, `${report.reason}\n`)
    return report
  }
  const tmp = join(rigsDir, '.tmp')
  const cache = join(rigsDir, '.cache')
  mkdirSync(tmp, {recursive: true})
  const [command, ...commandArgs] = fixture.test
  const run = spawnSync(command, commandArgs, {
    cwd: join(dest, fixture.cwd),
    encoding: 'utf8',
    timeout: 600000,
    stdio: ['ignore', 'pipe', 'pipe'],
    env: {
      ...process.env,
      TMPDIR: tmp,
      GOTMPDIR: tmp,
      GOCACHE: join(cache, 'go-build'),
      GOPATH: join(cache, 'gopath'),
      GOMODCACHE: join(cache, 'gomod'),
      GOTOOLCHAIN: 'local',
      GOPROXY: 'off',
      GOFLAGS: '',
      CARGO_TARGET_DIR: join(cache, 'cargo-target', fixture.id),
      PYTHONDONTWRITEBYTECODE: '1',
      NO_COLOR: '1',
    },
  })
  writeFileSync(logPath, `$ ${fixture.test.join(' ')}\n${run.stdout ?? ''}${run.stderr ?? ''}`)
  if (run.error) {
    report.tests = 'cannot-decide'
    report.reason = `infra: ${run.error.message}`
    return report
  }
  report.tests = run.status === 0 ? 'pass' : 'fail'
  report.reason = run.status === 0 ? null : `tests exited ${run.status ?? run.signal ?? 'unknown'}`
  return report
}

const thresholdsFor = (expected: Counts): Counts => ({
  sequences: expected.sequences ?? 0,
  prompts: expected.prompts ?? 0,
  amend: expected.amend ?? 0,
  'amend-cf': expected['amend-cf'] ?? 0,
  'amend-sas': expected['amend-sas'] ?? 0,
  transient: expected.transient ?? 0,
  deferred: expected.deferred ?? 0,
  'corpus-errors': 0,
})

const dryRun = (options: Options, corpusDir: string): never => {
  const errors: string[] = []
  const {corpus, metrics} = loadCorpus(corpusDir, options.corpus, errors)
  const thresholds = thresholdsFor(corpus.expected)
  metrics['corpus-errors'] = errors.length
  if (errors.length > 0) {
    errors.forEach((error) => log(`corpus: ${error}`))
    return finish('fail', 'corpus-invalid', metrics, thresholds)
  }
  log(`corpus ${options.corpus}: ${metrics.prompts} prompts in ${metrics.sequences} sequences, schema and examples ok`)
  const rigsDir = join(repoRoot, 'target', 'rigs', options.corpus)
  mkdirSync(join(rigsDir, 'logs'), {recursive: true})
  if (which('git') === null) {
    return finish('cannot-decide', 'tool-absent:git', metrics, thresholds)
  }
  const reports = corpus.fixtures.map((fixture) => {
    const report = runFixture(fixture, corpusDir, rigsDir)
    log(
      `fixture ${report.id}: materialised ${report.materialised}, tests ${report.tests}${report.reason ? ` (${report.reason})` : ''}`,
    )
    return report
  })
  writeFileSync(
    join(rigsDir, 'dry-run.json'),
    `${JSON.stringify({corpus: options.corpus, fixtures: reports}, null, 2)}\n`,
  )
  metrics.fixtures = reports.length
  metrics['fixtures-materialised'] = reports.filter((report) => report.materialised).length
  metrics['fixtures-tests-pass'] = reports.filter((report) => report.tests === 'pass').length
  metrics['fixtures-tests-fail'] = reports.filter((report) => report.tests === 'fail').length
  metrics['fixtures-cannot-decide'] = reports.filter((report) => report.tests === 'cannot-decide').length
  thresholds.fixtures = corpus.fixtures.length
  thresholds['fixtures-tests-pass'] = corpus.fixtures.length
  if (metrics['fixtures-tests-fail'] > 0) {
    return finish('fail', 'fixture-tests-failed', metrics, thresholds)
  }
  const undecided = reports.find((report) => report.tests === 'cannot-decide')
  if (undecided) {
    return finish('cannot-decide', undecided.reason ?? 'infra', metrics, thresholds)
  }
  return finish('pass', null, metrics, thresholds)
}

const ownHarnessHomes = (): string[] => {
  const home = homedir()
  return [home, join(home, '.claude'), join(home, '.codex'), join(home, '.config', 'claude')].map((path) =>
    existsSync(path) ? realpathSync(path) : path,
  )
}

const harnessConfigured = (harness: string): string | null => {
  const prefix = `NAPL_REPLAY_${harness.toUpperCase().replace(/-/g, '_')}`
  const bin = process.env[`${prefix}_BIN`] ?? ''
  const home = process.env[`${prefix}_HOME`] ?? ''
  if (!isAbsolute(bin) || !existsSync(bin)) {
    return `${prefix}_BIN is not an absolute path to the dedicated harness`
  }
  if (!isAbsolute(home) || !existsSync(home) || !statSync(home).isDirectory()) {
    return `${prefix}_HOME is not a directory holding the dedicated account`
  }
  if (ownHarnessHomes().includes(realpathSync(home))) {
    return `${prefix}_HOME is the user's own harness configuration, which a replay never uses`
  }
  return null
}

const live = (options: Options, corpusDir: string): never => {
  const harnesses = options.harness === null ? harnessNames : [options.harness]
  const harnessProblems = harnesses.map(harnessConfigured).filter((problem) => problem !== null)
  const problems = [...harnessProblems]
  const cap = Number(process.env.NAPL_LIVE_TOKEN_CAP ?? '')
  if (!Number.isInteger(cap) || cap <= 0) {
    problems.push('NAPL_LIVE_TOKEN_CAP is not a positive integer')
  }
  const metrics: Counts = {
    harnesses: harnesses.length,
    'harnesses-configured': harnesses.length - harnessProblems.length,
  }
  if (problems.length > 0) {
    problems.forEach((problem) => log(`harness: ${problem}`))
    return finish('cannot-decide', 'tool-absent:harness', metrics, {'harnesses-configured': harnesses.length})
  }
  const errors: string[] = []
  const loaded = loadCorpus(corpusDir, options.corpus, errors)
  if (errors.length > 0) {
    errors.forEach((error) => log(`corpus: ${error}`))
    return finish('fail', 'corpus-invalid', loaded.metrics, thresholdsFor(loaded.corpus.expected))
  }
  log('the live replay driver arrives with the S-01 prototype (C-06 MCP server and amendment engine)')
  return finish('cannot-decide', 'not-built', metrics, {'harnesses-configured': harnesses.length})
}

const options = parseArgs(args)
const corpusDir = join(repoRoot, 'corpora', options.corpus)
if (!existsSync(join(corpusDir, 'corpus.json'))) {
  usage(`no corpus at ${relative(repoRoot, corpusDir)}`)
}
if (options.dryRun) {
  dryRun(options, corpusDir)
} else {
  live(options, corpusDir)
}
TS
