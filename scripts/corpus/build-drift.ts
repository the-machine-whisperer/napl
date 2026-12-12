import {spawn, spawnSync} from 'node:child_process'
import {createHash} from 'node:crypto'
import {existsSync, mkdirSync, readFileSync, renameSync, writeFileSync} from 'node:fs'
import {dirname, join, posix} from 'node:path'
import {createInterface} from 'node:readline'
import {fileURLToPath} from 'node:url'

const SEED = 20261212
const CLASSIFIER_VERSION = 'v3'
const ROOT = fileURLToPath(new URL('../..', import.meta.url))
const FIXTURE = join(ROOT, 'fixtures', 'drift')
const DEFAULT_CLONES = join(ROOT, 'target', 'rigs', 'drift')

const PINNED = {
  repos: 20,
  languages: {typescript: 8, python: 6, rust: 3, go: 3},
  commits: 500,
  formatOnly: 100,
  claimsPerCommit: 5,
  singleClaims: 2500,
  chains: 50,
  chainLength: 10,
  claimsPerChain: 10,
  chainClaims: 500,
  pairs: 100,
  pairMix: {consistent: 40, 'code-deviates': 30, 'spec-outdated': 20, unclear: 10},
  minPerCategory: 40,
}

type Language = 'typescript' | 'python' | 'rust' | 'go'
type Syntax = 'script' | 'python' | 'rust' | 'go' | 'text'

const SPDX_ALLOWLIST = ['MIT', 'Apache-2.0', 'BSD-2-Clause', 'BSD-3-Clause', 'ISC', 'MPL-2.0']
const CATEGORY_ORDER = ['rename', 'move', 'format', 'extract', 'unrelated']
const QUOTA_ORDER = ['format', 'rename', 'move', 'extract', 'unrelated']
const CATEGORY_TARGET = 100
const LANGUAGES: Language[] = ['typescript', 'python', 'rust', 'go']
const CLAIM_STATUSES = new Set(['M', 'R', 'D'])

const LICENCE_MARKERS: Record<string, string[]> = {
  MIT: ['Permission is hereby granted, free of charge'],
  'Apache-2.0': ['Apache License', 'Version 2.0'],
  'BSD-2-Clause': ['Redistribution and use in source and binary forms'],
  'BSD-3-Clause': ['Redistribution and use in source and binary forms', 'Neither the name'],
  ISC: ['Permission to use, copy, modify, and'],
  'MPL-2.0': ['Mozilla Public License Version 2.0'],
}

const SCRIPT_EXT = /\.(ts|tsx|mts|cts|js|jsx|mjs|cjs)$/
const SOURCE_EXT = /\.(ts|tsx|mts|cts|js|jsx|mjs|cjs|py|rs|go)$/
const EXCLUDED_PATH = /(^|\/)(node_modules|vendor|dist|third_party)\/|\.min\.js$|\.d\.ts$/
const UNSAFE_PATH = /\s|"|\\/
const IDENTIFIER_START = /^[A-Za-z_$]/
const TOKEN = /[A-Za-z_$][\w$]*|\S/g
const QUOTED_HEADER = /^(rename|copy) (from|to) "|^(---|\+\+\+) "/

const SYNTAX_BY_EXT: Array<[RegExp, Syntax]> = [
  [SCRIPT_EXT, 'script'],
  [/\.py$/, 'python'],
  [/\.rs$/, 'rust'],
  [/\.go$/, 'go'],
]

const DEF_PATTERNS: Array<{ext: RegExp; pattern: RegExp}> = [
  {ext: /\.py$/, pattern: /^\s*(?:async\s+)?def\s+([A-Za-z_]\w*)/},
  {ext: /\.rs$/, pattern: /^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+([A-Za-z_]\w*)/},
  {ext: /\.go$/, pattern: /^func\s+(?:\([^)]*\)\s*)?([A-Za-z_]\w*)/},
  {ext: SCRIPT_EXT, pattern: /^\s*(?:export\s+)?(?:default\s+)?(?:async\s+)?function\s*\*?\s*([A-Za-z_$][\w$]*)/},
  {
    ext: SCRIPT_EXT,
    pattern:
      /^\s*(?:export\s+)?(?:const|let)\s+([A-Za-z_$][\w$]*)\s*(?::[^=]+)?=\s*(?:async\s*)?(?:\([^)]*\)|[A-Za-z_$][\w$]*)\s*(?::[^=]+)?=>/,
  },
]

const LOOSE_NORMALIZERS: Record<Syntax, (text: string) => string> = {
  script: (text) => text.replace(/[\s,;]/g, '').replace(/'/g, '"'),
  python: (text) => text.replace(/[\s,;]/g, '').replace(/'/g, '"'),
  rust: (text) => text.replace(/[\s,]/g, ''),
  go: (text) => text.replace(/[\s,]/g, ''),
  text: (text) => text.replace(/\s/g, ''),
}

const DROPPED_CHARS: Record<Syntax, RegExp> = {
  script: /[\s,;]/,
  python: /[\s,;]/,
  rust: /[\s,]/,
  go: /[\s,]/,
  text: /\s/,
}

const COMMENT_MARKERS: Record<Syntax, Array<[string, string]>> = {
  script: [
    ['//', '\n'],
    ['/*', '*/'],
  ],
  python: [['#', '\n']],
  rust: [
    ['//', '\n'],
    ['/*', '*/'],
  ],
  go: [
    ['//', '\n'],
    ['/*', '*/'],
  ],
  text: [],
}

const BRACE_DELTA: Record<string, number> = {'{': 1, '}': -1}
const PAREN_DELTA: Record<string, number> = {'(': 1, '[': 1, '{': 1, ')': -1, ']': -1, '}': -1}

type Repo = {id: string; url: string; sha: string; spdx: string; language: Language}
type Status = 'A' | 'D' | 'M' | 'R' | 'C'
type Hunk = {oldStart: number; oldCount: number; newStart: number; newCount: number; lines: string[]}
type FilePatch = {
  status: Status
  oldPath: string | null
  newPath: string | null
  binary: boolean
  quoted: boolean
  hunks: Hunk[]
}
type PairedPatch = FilePatch & {oldPath: string; newPath: string}
type CommitRow = {repo: string; parent: string; commit: string; categories: string[]}
type ClaimRow = {
  id: string
  repo: string
  commit: string
  file: string
  start: number
  end: number
  chain: string | null
}
type ChainRow = {id: string; repo: string; commits: string[]; claims: string[]}
type TruthRow = {claim: string; file: string; start: number; end: number} | {claim: string; deleted: true}
type PoolEntry = {sha: string; parent: string; categories: string[]}
type Pool = {sha: string; version: string; commits: PoolEntry[]; parents: Record<string, string[]>}
type Diagnostics = {failures: string[]}
type Revs = {gitDir: string; parent: string; commit: string}
type Lexer = {text: string; index: number; out: string[]; syntax: Syntax; stack: number[]; depth: number}
type LexState = {braces: number; logicalStart: boolean}
type Opener = (lexer: Lexer) => boolean | null
type ChangedLine = {path: string; sign: string; text: string}
type Block = {removed: string[]; added: string[]}
type Range = {start: number; end: number}
type Source = {path: string; patch: FilePatch | undefined}
type Draw = {claims: Array<{file: string; start: number; end: number}>; seen: Set<string>; cache: Map<string, string[]>}
type Span = {line: number; offset: number; size: number}
type Walk = {map: Map<number, number>; removed: Span[]; spans: Span[]}
type WalkCursor = {oldLine: number; newLine: number; oldOffset: number; newOffset: number}
type LineState = {path: string; lines: number[]}
type Step = {patches: FilePatch[]; format: boolean}
type ParserState = {
  patches: FilePatch[]
  current: FilePatch | null
  hunk: Hunk | null
  oldLeft: number
  newLeft: number
}
type Candidate = {repo: Repo; entry: PoolEntry}
type Selection = {
  clones: string
  repoOrder: Repo[]
  pools: Map<string, Pool>
  chosen: Map<string, CommitRow>
  counts: Map<string, number>
  rejected: Set<string>
}
type ChainQueue = {repo: Repo; runs: string[][]; cursor: number}
type ChosenChain = {repo: string; commits: string[]; base: string}
type ChainContext = {clones: string; used: Set<string>; chosen: ChosenChain[]}
type TruthContext = {
  clones: string
  repoById: Map<string, Repo>
  parentOf: Map<string, string>
  chainById: Map<string, ChainRow>
  cache: {key: string; steps: Step[]}
}
type PairContext = {
  clones: string
  repoById: Map<string, Repo>
  sampled: Set<string>
  targetById: Map<string, string>
  diagnostics: Diagnostics
}
type PairRow = {id: string; repo: string; commit: string; file: string; start: number; end: number; sentence: string}

const GIT_ENV = {
  ...process.env,
  GIT_CONFIG_NOSYSTEM: '1',
  GIT_CONFIG_GLOBAL: '/dev/null',
  LC_ALL: 'C',
  GIT_TERMINAL_PROMPT: '0',
}

const DIFF_OPTIONS = ['-c', 'core.quotePath=off', '-c', 'diff.renameLimit=100000']

const DIFF_FLAGS = [
  '-M50%',
  '-C50%',
  '-U0',
  '--inter-hunk-context=3',
  '--no-color',
  '--no-ext-diff',
  '--no-textconv',
  '--diff-algorithm=myers',
  '--indent-heuristic',
  '--src-prefix=a/',
  '--dst-prefix=b/',
]

const HEADER_RULES: Array<[string, (patch: FilePatch, rest: string) => void]> = [
  [
    'new file mode',
    (patch) => {
      patch.status = 'A'
    },
  ],
  [
    'deleted file mode',
    (patch) => {
      patch.status = 'D'
    },
  ],
  [
    'rename from ',
    (patch, rest) => {
      patch.status = 'R'
      patch.oldPath = rest
    },
  ],
  [
    'rename to ',
    (patch, rest) => {
      patch.newPath = rest
    },
  ],
  [
    'copy from ',
    (patch, rest) => {
      patch.status = 'C'
      patch.oldPath = rest
    },
  ],
  [
    'copy to ',
    (patch, rest) => {
      patch.newPath = rest
    },
  ],
  [
    '--- ',
    (patch, rest) => {
      patch.oldPath = stripPrefix(rest, 'a/')
    },
  ],
  [
    '+++ ',
    (patch, rest) => {
      patch.newPath = stripPrefix(rest, 'b/')
    },
  ],
  [
    'Binary files ',
    (patch) => {
      patch.binary = true
    },
  ],
  [
    'GIT binary patch',
    (patch) => {
      patch.binary = true
    },
  ],
]

function log(message: string): void {
  process.stderr.write(`${message}\n`)
}

function cloneDir(clones: string, repo: Repo): string {
  return join(clones, `${repo.id}.git`)
}

function git(gitDir: string, args: string[]): {ok: boolean; out: string} {
  const result = spawnSync('git', [...DIFF_OPTIONS, `--git-dir=${gitDir}`, ...args], {
    env: GIT_ENV,
    encoding: 'utf8',
    maxBuffer: 1024 * 1024 * 1024,
  })
  return {ok: result.status === 0, out: result.stdout ?? ''}
}

function gitOut(gitDir: string, args: string[]): string {
  const result = git(gitDir, args)
  if (!result.ok) {
    throw new Error(`git ${args.join(' ')} failed in ${gitDir}`)
  }
  return result.out
}

function rnd(...parts: Array<string | number>): number {
  const digest = createHash('sha256')
    .update(`${SEED}:${parts.join(':')}`)
    .digest('hex')
  return Number.parseInt(digest.slice(0, 12), 16) / 2 ** 48
}

function pick(length: number, ...parts: Array<string | number>): number {
  return Math.min(length - 1, Math.floor(rnd(...parts) * length))
}

function bySeed<T>(items: T[], key: (item: T) => string, salt: string): T[] {
  return items
    .map((item) => ({item, order: rnd(salt, key(item))}))
    .toSorted((a, b) => a.order - b.order)
    .map((entry) => entry.item)
}

function compareText(a: string, b: string): number {
  if (a < b) {
    return -1
  }
  return a > b ? 1 : 0
}

function compareRows(a: CommitRow, b: CommitRow): number {
  return compareText(a.repo, b.repo) || compareText(a.commit, b.commit)
}

function cached<K, V>(map: Map<K, V>, key: K, make: () => V): V {
  const hit = map.get(key)
  if (hit !== undefined) {
    return hit
  }
  const value = make()
  map.set(key, value)
  return value
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function field(record: Record<string, unknown>, key: string): string {
  const value = record[key]
  if (typeof value !== 'string') {
    throw new Error(`field ${key} is not a string`)
  }
  return value
}

function numberField(record: Record<string, unknown>, key: string): number {
  const value = record[key]
  if (typeof value !== 'number' || !Number.isInteger(value)) {
    throw new Error(`field ${key} is not an integer`)
  }
  return value
}

function asString(item: unknown): string {
  if (typeof item !== 'string') {
    throw new Error('list holds a non-string')
  }
  return item
}

function stringList(record: Record<string, unknown>, key: string): string[] {
  const value = record[key]
  if (!Array.isArray(value)) {
    throw new Error(`field ${key} is not an array`)
  }
  return value.map(asString)
}

function isLanguage(value: string): value is Language {
  return LANGUAGES.some((language) => language === value)
}

function readRecords(path: string): Record<string, unknown>[] {
  const text = readFileSync(path, 'utf8')
  const lines = text.split('\n').filter((line) => line.length > 0)
  return lines.map((line) => {
    const parsed: unknown = JSON.parse(line)
    if (!isRecord(parsed)) {
      throw new Error(`${path}: row is not an object`)
    }
    return parsed
  })
}

function repoRow(entry: unknown): Repo {
  if (!isRecord(entry)) {
    throw new Error('repos.json row is not an object')
  }
  const language = field(entry, 'language')
  if (!isLanguage(language)) {
    throw new Error(`unknown language ${language}`)
  }
  return {
    id: field(entry, 'id'),
    url: field(entry, 'url'),
    sha: field(entry, 'sha'),
    spdx: field(entry, 'spdx'),
    language,
  }
}

function readRepos(): Repo[] {
  const parsed: unknown = JSON.parse(readFileSync(join(FIXTURE, 'repos.json'), 'utf8'))
  if (!Array.isArray(parsed)) {
    throw new Error('repos.json is not an array')
  }
  return parsed.map(repoRow)
}

function readCommits(): CommitRow[] {
  return readRecords(join(FIXTURE, 'commits.jsonl')).map((row) => ({
    repo: field(row, 'repo'),
    parent: field(row, 'parent'),
    commit: field(row, 'commit'),
    categories: stringList(row, 'categories'),
  }))
}

function chainField(row: Record<string, unknown>): string | null {
  const chain = row.chain
  if (chain !== null && typeof chain !== 'string') {
    throw new Error('claim chain is neither null nor a string')
  }
  return chain
}

function readClaims(): ClaimRow[] {
  return readRecords(join(FIXTURE, 'claims.jsonl')).map((row) => ({
    id: field(row, 'id'),
    repo: field(row, 'repo'),
    commit: field(row, 'commit'),
    file: field(row, 'file'),
    start: numberField(row, 'start'),
    end: numberField(row, 'end'),
    chain: chainField(row),
  }))
}

function readChains(): ChainRow[] {
  return readRecords(join(FIXTURE, 'chains.jsonl')).map((row) => ({
    id: field(row, 'id'),
    repo: field(row, 'repo'),
    commits: stringList(row, 'commits'),
    claims: stringList(row, 'claims'),
  }))
}

function writeAtomic(path: string, text: string): void {
  mkdirSync(dirname(path), {recursive: true})
  const temp = `${path}.tmp`
  writeFileSync(temp, text)
  renameSync(temp, path)
}

function jsonl(rows: unknown[]): string {
  return rows.map((row) => JSON.stringify(row)).join('\n') + '\n'
}

function repoMap(repos: Repo[]): Map<string, Repo> {
  return new Map(repos.map((repo) => [repo.id, repo]))
}

function repoOf(repoById: Map<string, Repo>, id: string): Repo {
  const repo = repoById.get(id)
  if (repo === undefined) {
    throw new Error(`unknown repo ${id}`)
  }
  return repo
}

function ensureClone(clones: string, repo: Repo): boolean {
  const dir = cloneDir(clones, repo)
  if (!existsSync(dir)) {
    mkdirSync(clones, {recursive: true})
    log(`clone ${repo.url}`)
    const result = spawnSync('git', ['clone', '--bare', '--quiet', repo.url, dir], {env: GIT_ENV, encoding: 'utf8'})
    if (result.status !== 0) {
      return false
    }
  }
  if (git(dir, ['cat-file', '-e', `${repo.sha}^{commit}`]).ok) {
    return true
  }
  spawnSync('git', [`--git-dir=${dir}`, 'fetch', '--quiet', 'origin', repo.sha], {env: GIT_ENV, encoding: 'utf8'})
  return git(dir, ['cat-file', '-e', `${repo.sha}^{commit}`]).ok
}

function stripPrefix(raw: string, prefix: string): string | null {
  const path = raw.replace(/\t$/, '')
  if (path === '/dev/null') {
    return null
  }
  return path.startsWith(prefix) ? path.slice(prefix.length) : path
}

function startFilePatch(header: string): FilePatch {
  const body = header.slice('diff --git '.length)
  const quoted = body.startsWith('"')
  const half = (body.length - 1) / 2
  const same = Number.isInteger(half) && body.slice(2, half) === body.slice(half + 3)
  const path = same ? body.slice(2, half) : null
  return {status: 'M', oldPath: path, newPath: path, binary: false, quoted, hunks: []}
}

function headerCount(value: string | undefined): number {
  return value === undefined ? 1 : Number(value)
}

function parseHunkHeader(line: string): Hunk {
  const match = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/.exec(line)
  if (match === null) {
    throw new Error(`bad hunk header ${line}`)
  }
  return {
    oldStart: Number(match[1]),
    oldCount: headerCount(match[2]),
    newStart: Number(match[3]),
    newCount: headerCount(match[4]),
    lines: [],
  }
}

function applyHeader(patch: FilePatch, line: string): void {
  const rule = HEADER_RULES.find(([prefix]) => line.startsWith(prefix))
  if (rule !== undefined) {
    rule[1](patch, line.slice(rule[0].length))
  }
  patch.quoted = patch.quoted || QUOTED_HEADER.test(line)
}

function inHunk(state: ParserState): boolean {
  return state.hunk !== null && (state.oldLeft > 0 || state.newLeft > 0)
}

function pushHunkLine(state: ParserState, hunk: Hunk, line: string): void {
  if (line.startsWith('\\')) {
    return
  }
  hunk.lines.push(line)
  const sign = line.charAt(0)
  state.oldLeft -= sign === '+' ? 0 : 1
  state.newLeft -= sign === '-' ? 0 : 1
}

function startHunk(state: ParserState, patch: FilePatch, line: string): void {
  const hunk = parseHunkHeader(line)
  state.hunk = hunk
  state.oldLeft = hunk.oldCount
  state.newLeft = hunk.newCount
  patch.hunks.push(hunk)
}

function pushHeaderLine(state: ParserState, line: string): void {
  if (line.startsWith('diff --git ')) {
    state.current = startFilePatch(line)
    state.patches.push(state.current)
    state.hunk = null
    return
  }
  if (state.current === null) {
    return
  }
  if (line.startsWith('@@ ')) {
    startHunk(state, state.current, line)
    return
  }
  applyHeader(state.current, line)
}

function pushPatchLine(state: ParserState, line: string): void {
  if (inHunk(state) && state.hunk !== null) {
    pushHunkLine(state, state.hunk, line)
    return
  }
  if (!line.startsWith('\\')) {
    pushHeaderLine(state, line)
  }
}

function createPatchParser(): {push: (line: string) => void; take: () => FilePatch[]} {
  const state: ParserState = {patches: [], current: null, hunk: null, oldLeft: 0, newLeft: 0}
  return {
    push: (line) => pushPatchLine(state, line),
    take: () => {
      const out = state.patches
      state.patches = []
      state.current = null
      state.hunk = null
      return out
    },
  }
}

function diffCommit(gitDir: string, parent: string, commit: string): FilePatch[] {
  const text = gitOut(gitDir, ['diff', ...DIFF_FLAGS, parent, commit])
  const parser = createPatchParser()
  for (const line of text.split('\n')) {
    parser.push(line)
  }
  return parser.take()
}

function isSourcePath(path: string | null): path is string {
  return path !== null && SOURCE_EXT.test(path) && !EXCLUDED_PATH.test(path) && !UNSAFE_PATH.test(path)
}

function isClaimSource(patch: FilePatch): boolean {
  return !patch.binary && !patch.quoted && CLAIM_STATUSES.has(patch.status) && isSourcePath(patch.oldPath)
}

function syntaxOf(path: string): Syntax {
  return SYNTAX_BY_EXT.find(([pattern]) => pattern.test(path))?.[1] ?? 'text'
}

function normalizeFor(path: string | null): (text: string) => string {
  return LOOSE_NORMALIZERS[path === null ? 'text' : syntaxOf(path)]
}

function hunkSides(hunk: Hunk): {before: string[]; after: string[]} {
  const before = hunk.lines.filter((line) => !line.startsWith('+')).map((line) => line.slice(1))
  const after = hunk.lines.filter((line) => !line.startsWith('-')).map((line) => line.slice(1))
  return {before, after}
}

function isInPlaceText(patch: FilePatch): boolean {
  return patch.status === 'M' && !patch.binary && !patch.quoted
}

function hasFormatShape(patches: FilePatch[]): boolean {
  return patches.some(isClaimSource) && patches.every(isInPlaceText)
}

function sameLoose(patch: FilePatch, hunk: Hunk): boolean {
  const normalize = normalizeFor(patch.newPath)
  const sides = hunkSides(hunk)
  return normalize(sides.before.join('\n')) === normalize(sides.after.join('\n'))
}

function isLooseFormat(patches: FilePatch[]): boolean {
  if (!hasFormatShape(patches)) {
    return false
  }
  const hunks = patches.flatMap((patch) => patch.hunks.map((hunk) => ({patch, hunk})))
  return hunks.length > 0 && hunks.every(({patch, hunk}) => sameLoose(patch, hunk))
}

function readEscape(lexer: Lexer): void {
  lexer.out.push(lexer.text.slice(lexer.index, lexer.index + 2))
  lexer.index += 2
}

function readChar(lexer: Lexer): void {
  lexer.out.push(lexer.text.charAt(lexer.index))
  lexer.index += 1
}

function endsQuote(lexer: Lexer, close: string, multiline: boolean, mark: string): boolean {
  if (lexer.text.startsWith(close, lexer.index)) {
    lexer.out.push(mark)
    lexer.index += close.length
    return true
  }
  return lexer.text.charAt(lexer.index) === '\n' && !multiline
}

function quotedStep(lexer: Lexer, close: string, multiline: boolean, mark: string): boolean {
  if (lexer.text.charAt(lexer.index) === '\\') {
    readEscape(lexer)
    return false
  }
  if (endsQuote(lexer, close, multiline, mark)) {
    return true
  }
  readChar(lexer)
  return false
}

function readQuoted(lexer: Lexer, close: string, multiline: boolean, mark: string): void {
  while (lexer.index < lexer.text.length) {
    if (quotedStep(lexer, close, multiline, mark)) {
      return
    }
  }
}

function templateStep(lexer: Lexer): boolean {
  const char = lexer.text.charAt(lexer.index)
  if (char === '\\') {
    readEscape(lexer)
    return false
  }
  if (char === '`') {
    lexer.out.push('"')
    lexer.index += 1
    return true
  }
  if (lexer.text.startsWith('${', lexer.index)) {
    lexer.out.push('${')
    lexer.index += 2
    lexCode(lexer, true)
    return false
  }
  readChar(lexer)
  return false
}

function readTemplate(lexer: Lexer): void {
  while (lexer.index < lexer.text.length) {
    if (templateStep(lexer)) {
      return
    }
  }
}

function readRaw(lexer: Lexer, close: string): void {
  const end = lexer.text.indexOf(close, lexer.index)
  const stop = end < 0 ? lexer.text.length : end
  lexer.out.push(lexer.text.slice(lexer.index, stop), '"')
  lexer.index = stop + close.length
}

function readComment(lexer: Lexer, open: string, close: string): void {
  const from = lexer.index + open.length
  const end = lexer.text.indexOf(close, from)
  const stop = end < 0 ? lexer.text.length : end
  lexer.out.push(`${lexer.text.slice(from, stop).replace(/\s+/g, ' ').trim()} `)
  lexer.index = close === '\n' ? stop : stop + close.length
}

function openTriple(lexer: Lexer): boolean | null {
  const quote = lexer.text.slice(lexer.index, lexer.index + 3)
  if (lexer.syntax !== 'python' || (quote !== '"""' && quote !== "'''")) {
    return null
  }
  lexer.out.push('"')
  lexer.index += 3
  readQuoted(lexer, quote, true, '"')
  return true
}

function openRustRaw(lexer: Lexer): boolean | null {
  const raw = /^r(#*)"/.exec(lexer.text.slice(lexer.index, lexer.index + 12))
  if (raw === null || /\w/.test(lexer.text.charAt(lexer.index - 1))) {
    return null
  }
  lexer.out.push('"')
  lexer.index += raw[0].length
  readRaw(lexer, `"${raw[1]}`)
  return true
}

function openRustChar(lexer: Lexer): boolean | null {
  if (lexer.text.charAt(lexer.index) !== "'") {
    return null
  }
  const char = /^'(\\.[^']*|[^\\'])'/.exec(lexer.text.slice(lexer.index, lexer.index + 16))
  if (char === null) {
    return false
  }
  lexer.out.push(char[0])
  lexer.index += char[0].length
  return true
}

function openRust(lexer: Lexer): boolean | null {
  if (lexer.syntax !== 'rust') {
    return null
  }
  return openRustRaw(lexer) ?? openRustChar(lexer)
}

const BACKTICK_READERS: Partial<Record<Syntax, (lexer: Lexer) => void>> = {
  go: (lexer) => readRaw(lexer, '`'),
  script: readTemplate,
}

function openBacktick(lexer: Lexer): boolean | null {
  const reader = BACKTICK_READERS[lexer.syntax]
  if (reader === undefined || lexer.text.charAt(lexer.index) !== '`') {
    return null
  }
  lexer.out.push('"')
  lexer.index += 1
  reader(lexer)
  return true
}

function quoteMark(syntax: Syntax, quote: string): string {
  return syntax === 'script' || syntax === 'python' ? '"' : quote
}

function openQuote(lexer: Lexer): boolean | null {
  const quote = lexer.text.charAt(lexer.index)
  if (quote !== '"' && quote !== "'") {
    return null
  }
  const mark = quoteMark(lexer.syntax, quote)
  lexer.out.push(mark)
  lexer.index += 1
  readQuoted(lexer, quote, lexer.syntax === 'rust' && quote === '"', mark)
  return true
}

const OPENERS: Opener[] = [openTriple, openRust, openBacktick, openQuote]

function openString(lexer: Lexer): boolean {
  if (lexer.syntax === 'text') {
    return false
  }
  for (const opener of OPENERS) {
    const result = opener(lexer)
    if (result !== null) {
      return result
    }
  }
  return false
}

function indentAt(text: string, from: number): {end: number; width: number} {
  let end = from
  let width = 0
  while (text.charAt(end) === ' ' || text.charAt(end) === '\t') {
    width += text.charAt(end) === '\t' ? 8 : 1
    end += 1
  }
  return {end, width}
}

function isLineBreak(char: string): boolean {
  return char === '\n' || char === '\r'
}

function nextCodeLine(text: string, from: number): {cursor: number; width: number | null} {
  let indent = indentAt(text, from)
  while (isLineBreak(text.charAt(indent.end))) {
    indent = indentAt(text, indent.end + 1)
  }
  const next = text.charAt(indent.end)
  return {cursor: indent.end, width: next === '#' || next === '' ? null : indent.width}
}

function top(stack: number[]): number {
  return stack[stack.length - 1] ?? 0
}

function setIndent(lexer: Lexer, width: number): void {
  const {stack} = lexer
  while (stack.length > 1 && width < top(stack)) {
    stack.pop()
  }
  if (width > top(stack)) {
    stack.push(width)
  }
  lexer.out.push(`\n${stack.length}|`)
}

function pythonIndent(lexer: Lexer): void {
  const line = nextCodeLine(lexer.text, lexer.index)
  lexer.index = line.cursor
  if (line.width !== null) {
    setIndent(lexer, line.width)
  }
}

function readCommentAt(lexer: Lexer): boolean {
  const marker = COMMENT_MARKERS[lexer.syntax].find(([open]) => lexer.text.startsWith(open, lexer.index))
  if (marker === undefined) {
    return false
  }
  readComment(lexer, marker[0], marker[1])
  return true
}

function trackPython(lexer: Lexer, char: string): boolean {
  lexer.depth = Math.max(0, lexer.depth + (PAREN_DELTA[char] ?? 0))
  return char === '\n' && lexer.depth === 0 && lexer.text.charAt(lexer.index - 1) !== '\\'
}

function consumeSpecial(lexer: Lexer, state: LexState): boolean {
  if (state.logicalStart) {
    state.logicalStart = false
    pythonIndent(lexer)
    return true
  }
  return readCommentAt(lexer) || openString(lexer)
}

function atTemplateEnd(lexer: Lexer, state: LexState): boolean {
  if (lexer.text.charAt(lexer.index) !== '}' || state.braces !== 0) {
    return false
  }
  lexer.out.push('}')
  lexer.index += 1
  return true
}

function lexPlain(lexer: Lexer, state: LexState): void {
  const char = lexer.text.charAt(lexer.index)
  state.braces += BRACE_DELTA[char] ?? 0
  state.logicalStart = lexer.syntax === 'python' && trackPython(lexer, char)
  if (!DROPPED_CHARS[lexer.syntax].test(char)) {
    lexer.out.push(char)
  }
  lexer.index += 1
}

function lexStep(lexer: Lexer, state: LexState, inTemplate: boolean): boolean {
  if (consumeSpecial(lexer, state)) {
    return false
  }
  if (inTemplate && atTemplateEnd(lexer, state)) {
    return true
  }
  lexPlain(lexer, state)
  return false
}

function lexCode(lexer: Lexer, inTemplate: boolean): void {
  const state: LexState = {braces: 0, logicalStart: lexer.syntax === 'python' && lexer.index === 0}
  while (lexer.index < lexer.text.length) {
    if (lexStep(lexer, state, inTemplate)) {
      return
    }
  }
}

function strictNormalize(path: string, text: string): string {
  const lexer: Lexer = {text, index: 0, out: [], syntax: syntaxOf(path), stack: [0], depth: 0}
  lexCode(lexer, false)
  return lexer.out.join('')
}

function hasBothSides(patch: FilePatch): patch is PairedPatch {
  return patch.oldPath !== null && patch.newPath !== null && patch.hunks.length > 0
}

function sameStrict(patch: PairedPatch, revs: Revs): boolean {
  const before = git(revs.gitDir, ['cat-file', 'blob', `${revs.parent}:${patch.oldPath}`])
  const after = git(revs.gitDir, ['cat-file', 'blob', `${revs.commit}:${patch.newPath}`])
  return (
    before.ok && after.ok && strictNormalize(patch.newPath, before.out) === strictNormalize(patch.newPath, after.out)
  )
}

function isStrictFormat(patches: FilePatch[], revs: Revs): boolean {
  return patches.filter(hasBothSides).every((patch) => sameStrict(patch, revs))
}

function isFormatOnly(patches: FilePatch[], revs: Revs): boolean {
  return isLooseFormat(patches) && isStrictFormat(patches, revs)
}

function isPresent(value: string | undefined): value is string {
  return value !== undefined
}

function defName(path: string, line: string): string | null {
  const names = DEF_PATTERNS.filter((def) => def.ext.test(path)).map((def) => def.pattern.exec(line)?.[1])
  return names.find(isPresent) ?? null
}

function isNontrivial(text: string): boolean {
  const trimmed = text.trim()
  return trimmed.length >= 12 && /[A-Za-z0-9]/.test(trimmed)
}

function patchPath(patch: FilePatch): string {
  return patch.newPath ?? patch.oldPath ?? ''
}

function isSourceText(patch: FilePatch): boolean {
  return !patch.binary && isSourcePath(patch.newPath ?? patch.oldPath)
}

function isChange(line: string): boolean {
  return line.startsWith('+') || line.startsWith('-')
}

function changedLines(patches: FilePatch[]): ChangedLine[] {
  return patches
    .filter(isSourceText)
    .flatMap((patch) =>
      patch.hunks.flatMap((hunk) =>
        hunk.lines
          .filter(isChange)
          .map((line) => ({path: patchPath(patch), sign: line.charAt(0), text: line.slice(1)})),
      ),
    )
}

function defsOf(lines: ChangedLine[], sign: string): Set<string> {
  const names = lines.filter((line) => line.sign === sign).map((line) => defName(line.path, line.text))
  return new Set(names.filter((name) => name !== null))
}

function takeOne(counts: Map<string, number>, key: string): boolean {
  const left = counts.get(key) ?? 0
  if (left === 0) {
    return false
  }
  counts.set(key, left - 1)
  return true
}

function countKeys(keys: Array<string | null>): Map<string, number> {
  const counts = new Map<string, number>()
  for (const key of keys) {
    if (key !== null) {
      counts.set(key, (counts.get(key) ?? 0) + 1)
    }
  }
  return counts
}

function nontrivialTexts(lines: ChangedLine[], sign: string): string[] {
  return lines.filter((line) => line.sign === sign && isNontrivial(line.text)).map((line) => line.text.trim())
}

function movedCount(lines: ChangedLine[]): number {
  const added = countKeys(nontrivialTexts(lines, '+'))
  return nontrivialTexts(lines, '-').filter((text) => takeOne(added, text)).length
}

function isExtract(patches: FilePatch[]): boolean {
  const lines = changedLines(patches)
  const removedDefs = defsOf(lines, '-')
  const newDefs = [...defsOf(lines, '+')].filter((name) => !removedDefs.has(name))
  return newDefs.length > 0 && movedCount(lines) >= 3
}

function emptyBlock(): Block {
  return {removed: [], added: []}
}

function addToBlocks(blocks: Block[], line: string): void {
  const block = blocks[blocks.length - 1] ?? emptyBlock()
  const sign = line.charAt(0)
  if (sign === '-') {
    block.removed.push(line.slice(1))
  } else if (sign === '+') {
    block.added.push(line.slice(1))
  } else {
    blocks.push(emptyBlock())
  }
}

function isNonEmptyBlock(block: Block): boolean {
  return block.removed.length > 0 || block.added.length > 0
}

function changeBlocks(hunk: Hunk): Block[] {
  const blocks = [emptyBlock()]
  for (const line of hunk.lines) {
    addToBlocks(blocks, line)
  }
  return blocks.filter(isNonEmptyBlock)
}

function tokenize(text: string): string[] {
  return text.match(TOKEN) ?? []
}

function pairedTokens(before: string, after: string): Array<[string, string]> | null {
  const left = tokenize(before)
  const right = tokenize(after)
  if (left.length !== right.length || left.length === 0) {
    return null
  }
  return left.map((token, index): [string, string] => [token, right[index] ?? ''])
}

function isIdentifierPair([a, b]: [string, string]): boolean {
  return IDENTIFIER_START.test(a) && IDENTIFIER_START.test(b) && a.length >= 3 && b.length >= 3
}

function singleKey(diffs: Array<[string, string]>): string | null {
  const keys = new Set(diffs.map(([a, b]) => `${a}>${b}`))
  return keys.size === 1 ? ([...keys][0] ?? null) : null
}

function substitution(before: string, after: string): string | null {
  const pairs = pairedTokens(before, after)
  if (pairs === null) {
    return null
  }
  const diffs = pairs.filter(([a, b]) => a !== b)
  if (!diffs.every(isIdentifierPair)) {
    return null
  }
  return singleKey(diffs)
}

function blockKeys(block: Block): Array<string | null> {
  if (block.removed.length !== block.added.length) {
    return []
  }
  return block.removed.map((before, index) => substitution(before, block.added[index] ?? ''))
}

function hasIdentifierRename(patches: FilePatch[]): boolean {
  const keys = patches
    .filter((patch) => !patch.binary && isSourcePath(patch.newPath))
    .flatMap((patch) => patch.hunks.flatMap(changeBlocks))
    .flatMap(blockKeys)
  return [...countKeys(keys).values()].some((count) => count >= 3)
}

function pathCategories(from: string, to: string): string[] {
  const move = posix.dirname(from) !== posix.dirname(to) ? ['move'] : []
  const rename = posix.basename(from) !== posix.basename(to) ? ['rename'] : []
  return [...move, ...rename]
}

function renameCategories(patch: FilePatch): string[] {
  if (patch.status !== 'R' || !isSourcePath(patch.oldPath) || !isSourcePath(patch.newPath)) {
    return []
  }
  return pathCategories(patch.oldPath, patch.newPath)
}

const DETECTORS: Array<[string, (patches: FilePatch[]) => boolean]> = [
  ['rename', hasIdentifierRename],
  ['extract', isExtract],
]

function classify(patches: FilePatch[], revs: Revs): string[] {
  if (isFormatOnly(patches, revs)) {
    return ['format']
  }
  const detected = DETECTORS.filter(([, detect]) => detect(patches)).map(([name]) => name)
  const categories = new Set([...patches.flatMap(renameCategories), ...detected])
  const ordered = CATEGORY_ORDER.filter((category) => categories.has(category))
  return ordered.length > 0 ? ordered : ['unrelated']
}

function isEligible(patches: FilePatch[]): boolean {
  return patches.some(isClaimSource)
}

function soleOf(parents: string[]): string | null {
  return parents.length === 1 ? (parents[0] ?? null) : null
}

function recordCommit(
  gitDir: string,
  head: {sha: string; parents: string[]},
  patches: FilePatch[],
  pool: {commits: PoolEntry[]; parents: Record<string, string[]>},
): void {
  pool.parents[head.sha] = head.parents
  const parent = soleOf(head.parents)
  if (parent === null || !isEligible(patches)) {
    return
  }
  pool.commits.push({sha: head.sha, parent, categories: classify(patches, {gitDir, parent, commit: head.sha})})
}

function parseHead(line: string): {sha: string; parents: string[]} {
  const parts = line
    .slice('COMMIT '.length)
    .trim()
    .split(' ')
    .filter((part) => part.length > 0)
  return {sha: parts[0] ?? '', parents: parts.slice(1)}
}

type Scan = {
  gitDir: string
  parser: {push: (line: string) => void; take: () => FilePatch[]}
  head: {sha: string; parents: string[]} | null
  pool: {commits: PoolEntry[]; parents: Record<string, string[]>}
}

function finishCommit(scan: Scan): void {
  const patches = scan.parser.take()
  if (scan.head !== null) {
    recordCommit(scan.gitDir, scan.head, patches, scan.pool)
  }
}

function handleLogLine(scan: Scan, line: string): void {
  if (line.startsWith('COMMIT ')) {
    finishCommit(scan)
    scan.head = parseHead(line)
    return
  }
  scan.parser.push(line)
}

async function scanRepo(gitDir: string, repo: Repo): Promise<Pool> {
  const child = spawn(
    'git',
    [...DIFF_OPTIONS, `--git-dir=${gitDir}`, 'log', '--no-merges', ...DIFF_FLAGS, '--format=COMMIT %H %P', repo.sha],
    {env: GIT_ENV, stdio: ['ignore', 'pipe', 'ignore']},
  )
  const reader = createInterface({input: child.stdout, crlfDelay: Number.POSITIVE_INFINITY})
  const scan: Scan = {gitDir, parser: createPatchParser(), head: null, pool: {commits: [], parents: {}}}
  for await (const line of reader) {
    handleLogLine(scan, line)
  }
  finishCommit(scan)
  return {sha: repo.sha, version: CLASSIFIER_VERSION, ...scan.pool}
}

function isPool(value: unknown): value is Pool {
  return isRecord(value) && typeof value.sha === 'string' && typeof value.version === 'string'
}

function isCurrentPool(value: unknown, repo: Repo): value is Pool {
  return isPool(value) && value.sha === repo.sha && value.version === CLASSIFIER_VERSION
}

function cachedPool(path: string, repo: Repo): Pool | null {
  if (!existsSync(path)) {
    return null
  }
  const parsed: unknown = JSON.parse(readFileSync(path, 'utf8'))
  return isCurrentPool(parsed, repo) ? parsed : null
}

async function loadPool(clones: string, repo: Repo): Promise<Pool> {
  const cache = join(clones, `pool-${repo.id}.json`)
  const hit = cachedPool(cache, repo)
  if (hit !== null) {
    return hit
  }
  log(`scan ${repo.id}`)
  const pool = await scanRepo(cloneDir(clones, repo), repo)
  writeAtomic(cache, JSON.stringify(pool))
  log(`scan ${repo.id}: ${pool.commits.length} eligible commits`)
  return pool
}

function licenceFile(gitDir: string, rev: string): string | null {
  const result = git(gitDir, ['ls-tree', '--name-only', rev])
  const names = result.out.split('\n').filter((name) => /^(licen[cs]e|copying)(\.(md|txt|rst))?$/i.test(name))
  return result.ok ? (names.toSorted(compareText)[0] ?? null) : null
}

function licenceHolds(gitDir: string, rev: string, spdx: string): boolean {
  const name = licenceFile(gitDir, rev)
  const markers = LICENCE_MARKERS[spdx]
  if (name === null || markers === undefined) {
    return false
  }
  const text = git(gitDir, ['cat-file', 'blob', `${rev}:${name}`])
  const flat = text.out.replace(/\s+/g, ' ')
  return text.ok && markers.every((marker) => flat.includes(marker))
}

function fileLines(gitDir: string, rev: string, path: string): string[] {
  const text = gitOut(gitDir, ['cat-file', 'blob', `${rev}:${path}`])
  const lines = text.split('\n')
  if (lines.length > 0 && lines[lines.length - 1] === '') {
    lines.pop()
  }
  return lines
}

function isAnchorable(line: string | undefined): boolean {
  return line !== undefined && /[A-Za-z0-9]/.test(line)
}

function nearHunkLine(patch: FilePatch | undefined, ...key: Array<string | number>): number | null {
  const hunks = patch?.hunks ?? []
  const hunk = hunks[pick(hunks.length, ...key, 'hunk')]
  if (hunk === undefined) {
    return null
  }
  return hunk.oldStart - 3 + pick(7, ...key, 'offset')
}

function rawStart(total: number, near: number | null, key: Array<string | number>): number {
  return near !== null && rnd(...key, 'mode') < 0.6 ? near : 1 + pick(total, ...key, 'line')
}

function firstAnchorable(lines: string[], from: number, to: number): number | null {
  for (let line = from; line <= to; line++) {
    if (isAnchorable(lines[line - 1])) {
      return line
    }
  }
  return null
}

function lastAnchorable(lines: string[], from: number, to: number): number | null {
  for (let line = to; line >= from; line--) {
    if (isAnchorable(lines[line - 1])) {
      return line
    }
  }
  return null
}

function shrink(lines: string[], start: number, end: number): Range | null {
  const first = firstAnchorable(lines, start, end)
  if (first === null) {
    return null
  }
  return {start: first, end: lastAnchorable(lines, first, end) ?? first}
}

function fallbackRange(lines: string[], raw: number): Range {
  const total = lines.length
  const probes = Array.from({length: total}, (_, step) => ((raw - 1 + step) % total) + 1)
  const line = probes.find((probe) => isAnchorable(lines[probe - 1])) ?? raw
  return {start: line, end: line}
}

function drawRange(lines: string[], near: number | null, ...key: Array<string | number>): Range | null {
  if (!lines.some(isAnchorable)) {
    return null
  }
  const total = lines.length
  const raw = rawStart(total, near, key)
  const start = Math.max(1, Math.min(total, raw))
  const end = Math.min(total, start + pick(8, ...key, 'length'))
  return shrink(lines, start, end) ?? fallbackRange(lines, raw)
}

function uniqueSorted(sources: Source[]): Source[] {
  return [...new Map(sources.map((source) => [source.path, source])).values()].toSorted((a, b) =>
    compareText(a.path, b.path),
  )
}

function drawOne(gitDir: string, base: string, source: Source, draw: Draw, key: string, index: number): void {
  const lines = cached(draw.cache, source.path, () => fileLines(gitDir, base, source.path))
  const range = drawRange(lines, nearHunkLine(source.patch, key, index), key, index)
  if (range === null) {
    return
  }
  const id = `${source.path}:${range.start}:${range.end}`
  if (draw.seen.has(id)) {
    return
  }
  draw.seen.add(id)
  draw.claims.push({file: source.path, start: range.start, end: range.end})
}

function drawClaims(
  gitDir: string,
  base: string,
  sources: Source[],
  count: number,
  key: string,
): Array<{file: string; start: number; end: number}> {
  const files = uniqueSorted(sources)
  const draw: Draw = {claims: [], seen: new Set(), cache: new Map()}
  if (files.length === 0) {
    return draw.claims
  }
  const offset = pick(files.length, key, 'files')
  for (let index = 0; draw.claims.length < count && index < count * 20; index++) {
    drawOne(gitDir, base, files[(offset + index) % files.length], draw, key, index)
  }
  return draw.claims
}

function claimSources(patches: FilePatch[]): Source[] {
  return patches
    .filter(isClaimSource)
    .flatMap((patch) => (patch.oldPath === null ? [] : [{path: patch.oldPath, patch}]))
}

function singleClaims(gitDir: string, row: CommitRow): ClaimRow[] {
  const patches = diffCommit(gitDir, row.parent, row.commit)
  const drawn = drawClaims(gitDir, row.parent, claimSources(patches), PINNED.claimsPerCommit, row.commit)
  return drawn.map((claim, index) => ({
    id: `s-${row.repo}-${row.commit.slice(0, 12)}-${index + 1}`,
    repo: row.repo,
    commit: row.commit,
    file: claim.file,
    start: claim.start,
    end: claim.end,
    chain: null,
  }))
}

function chainSteps(gitDir: string, commits: string[], base: string): Step[] {
  const parents = [base, ...commits]
  return commits.map((commit, index) => {
    const parent = parents[index] ?? base
    const patches = diffCommit(gitDir, parent, commit)
    return {patches, format: isFormatOnly(patches, {gitDir, parent, commit})}
  })
}

function chainPatches(gitDir: string, commits: string[], base: string): FilePatch[][] {
  const parents = [base, ...commits]
  return commits.map((commit, index) => diffCommit(gitDir, parents[index] ?? base, commit))
}

function pathExists(gitDir: string, rev: string, path: string): boolean {
  return git(gitDir, ['cat-file', '-e', `${rev}:${path}`]).ok
}

function firstSeen(sources: Source[]): Source[] {
  return sources.filter((source, index) => sources.findIndex((other) => other.path === source.path) === index)
}

function chainClaims(gitDir: string, chain: ChainRow, base: string): ClaimRow[] {
  const steps = chainPatches(gitDir, chain.commits, base)
  const sources = firstSeen(steps.flatMap(claimSources)).filter((source) => pathExists(gitDir, base, source.path))
  const drawn = drawClaims(gitDir, base, sources, PINNED.claimsPerChain, `${chain.repo}:${chain.commits[0] ?? ''}`)
  return drawn.map((claim, index) => ({
    id: `${chain.id}-${String(index + 1).padStart(2, '0')}`,
    repo: chain.repo,
    commit: chain.commits[0] ?? '',
    file: claim.file,
    start: claim.start,
    end: claim.end,
    chain: chain.id,
  }))
}

function hunkEnd(hunk: Hunk): number {
  return hunk.oldCount > 0 ? hunk.oldStart + hunk.oldCount - 1 : hunk.oldStart
}

function shiftLine(patch: FilePatch, line: number): number {
  const before = patch.hunks.filter((hunk) => hunkEnd(hunk) < line)
  return line + before.reduce((delta, hunk) => delta + hunk.newCount - hunk.oldCount, 0)
}

function containingHunk(patch: FilePatch, line: number): Hunk | undefined {
  return patch.hunks.find((hunk) => hunk.oldCount > 0 && line >= hunk.oldStart && line < hunk.oldStart + hunk.oldCount)
}

function stepWalk(walk: Walk, cursor: WalkCursor, sign: string, size: number): void {
  if (sign === '-') {
    walk.removed.push({line: cursor.oldLine, offset: cursor.oldOffset, size})
    cursor.oldOffset += size
    cursor.oldLine += 1
    return
  }
  walk.spans.push({line: cursor.newLine, offset: cursor.newOffset, size})
  cursor.newOffset += size
  cursor.newLine += 1
  if (sign !== '+') {
    walk.map.set(cursor.oldLine, cursor.newLine - 1)
    cursor.oldOffset += size
    cursor.oldLine += 1
  }
}

function firstLine(start: number, count: number): number {
  return count === 0 ? start + 1 : start
}

function walkLines(hunk: Hunk, normalize: (text: string) => string): Walk {
  const cursor: WalkCursor = {
    oldLine: firstLine(hunk.oldStart, hunk.oldCount),
    newLine: firstLine(hunk.newStart, hunk.newCount),
    oldOffset: 0,
    newOffset: 0,
  }
  const walk: Walk = {map: new Map(), removed: [], spans: []}
  for (const raw of hunk.lines) {
    stepWalk(walk, cursor, raw.charAt(0), normalize(raw.slice(1)).length)
  }
  return walk
}

function contains(span: Span, offset: number): boolean {
  return span.size > 0 && offset >= span.offset && offset < span.offset + span.size
}

function addFormatTargets(walk: Walk): void {
  for (const entry of walk.removed.filter((removed) => removed.size > 0)) {
    const target = walk.spans.find((span) => contains(span, entry.offset))
    if (target !== undefined) {
      walk.map.set(entry.line, target.line)
    }
  }
}

function walkHunk(hunk: Hunk, format: boolean, normalize: (text: string) => string): Map<number, number> {
  const walk = walkLines(hunk, normalize)
  if (format) {
    addFormatTargets(walk)
  }
  return walk.map
}

function mapLine(patch: FilePatch, line: number, walk: (hunk: Hunk) => Map<number, number>): number[] {
  const hunk = containingHunk(patch, line)
  if (hunk === undefined) {
    return [shiftLine(patch, line)]
  }
  const target = walk(hunk).get(line)
  return target === undefined ? [] : [target]
}

function mapLines(patch: FilePatch, format: boolean, lines: number[]): number[] {
  const normalize = normalizeFor(patch.newPath)
  const walked = new Map<Hunk, Map<number, number>>()
  const walk = (hunk: Hunk): Map<number, number> => cached(walked, hunk, () => walkHunk(hunk, format, normalize))
  return lines.flatMap((line) => mapLine(patch, line, walk))
}

function nonEmpty(path: string, lines: number[]): LineState | null {
  return lines.length === 0 ? null : {path, lines}
}

function mapPatch(patch: FilePatch, format: boolean, lines: number[]): LineState | null {
  if (patch.newPath === null || patch.status === 'D' || patch.binary) {
    return null
  }
  return nonEmpty(patch.newPath, mapLines(patch, format, lines))
}

function mapThrough(patches: FilePatch[], format: boolean, state: LineState): LineState | null {
  const patch = patches.find((entry) => entry.oldPath === state.path && CLAIM_STATUSES.has(entry.status))
  if (patch === undefined) {
    return state
  }
  return mapPatch(patch, format, state.lines)
}

function truthFor(claim: ClaimRow, steps: Step[]): TruthRow {
  const initial: LineState | null = {
    path: claim.file,
    lines: Array.from({length: claim.end - claim.start + 1}, (_, index) => claim.start + index),
  }
  const state = steps.reduce<LineState | null>(
    (current, step) => (current === null ? null : mapThrough(step.patches, step.format, current)),
    initial,
  )
  if (state === null) {
    return {claim: claim.id, deleted: true}
  }
  return {claim: claim.id, file: state.path, start: Math.min(...state.lines), end: Math.max(...state.lines)}
}

function claimCommits(context: TruthContext, claim: ClaimRow): string[] {
  const chain = claim.chain === null ? undefined : context.chainById.get(claim.chain)
  return chain === undefined ? [claim.commit] : chain.commits
}

function stepsFor(context: TruthContext, claim: ClaimRow): Step[] {
  const commitList = claimCommits(context, claim)
  const key = `${claim.repo}:${commitList.join(',')}`
  if (context.cache.key === key) {
    return context.cache.steps
  }
  const gitDir = cloneDir(context.clones, repoOf(context.repoById, claim.repo))
  const first = commitList[0] ?? ''
  const base = context.parentOf.get(`${claim.repo}:${first}`) ?? soleParent(gitDir, first)
  context.cache = {key, steps: chainSteps(gitDir, commitList, base)}
  return context.cache.steps
}

function computeTruth(
  clones: string,
  repos: Repo[],
  claims: ClaimRow[],
  commits: CommitRow[],
  chains: ChainRow[],
): TruthRow[] {
  const context: TruthContext = {
    clones,
    repoById: repoMap(repos),
    parentOf: new Map(commits.map((row) => [`${row.repo}:${row.commit}`, row.parent])),
    chainById: new Map(chains.map((chain) => [chain.id, chain])),
    cache: {key: '', steps: []},
  }
  return claims.map((claim) => truthFor(claim, stepsFor(context, claim)))
}

function soleParent(gitDir: string, commit: string): string {
  const parents = gitOut(gitDir, ['rev-list', '--parents', '-n', '1', commit]).trim().split(' ').slice(1)
  const parent = soleOf(parents)
  if (parent === null) {
    throw new Error(`${commit} does not have exactly one parent`)
  }
  return parent
}

function interleave<T>(lists: T[][]): T[] {
  const rounds = Math.max(0, ...lists.map((list) => list.length))
  return Array.from({length: rounds}, (_, round) => lists.flatMap((list) => list.slice(round, round + 1))).flat()
}

function isFormatOnlyCategories(categories: string[]): boolean {
  return categories.length === 1 && categories[0] === 'format'
}

function wantedFor(category: string): (categories: string[]) => boolean {
  if (category === 'format') {
    return isFormatOnlyCategories
  }
  return (categories) => categories.includes(category) && !categories.includes('format')
}

function goalFor(category: string): number {
  if (category === 'format') {
    return PINNED.formatOnly
  }
  return category === 'unrelated' ? PINNED.commits : CATEGORY_TARGET
}

function haveFor(selection: Selection, category: string): number {
  return category === 'unrelated' ? selection.chosen.size : (selection.counts.get(category) ?? 0)
}

function categoryQueue(selection: Selection, category: string, wanted: (categories: string[]) => boolean): Candidate[] {
  const lists = selection.repoOrder.map((repo) => {
    const entries = (selection.pools.get(repo.id)?.commits ?? []).filter((entry) => wanted(entry.categories))
    return bySeed(entries, (entry) => entry.sha, `pool:${category}`).map((entry) => ({repo, entry}))
  })
  return interleave(lists)
}

function isQualified(
  gitDir: string,
  candidate: Candidate,
  patches: FilePatch[],
  categories: string[],
  wanted: (categories: string[]) => boolean,
): boolean {
  return wanted(categories) && isEligible(patches) && licenceHolds(gitDir, candidate.entry.parent, candidate.repo.spdx)
}

function qualifiedRow(
  selection: Selection,
  candidate: Candidate,
  wanted: (categories: string[]) => boolean,
): CommitRow | null {
  const {entry, repo} = candidate
  const gitDir = cloneDir(selection.clones, repo)
  const patches = diffCommit(gitDir, entry.parent, entry.sha)
  const categories = classify(patches, {gitDir, parent: entry.parent, commit: entry.sha})
  if (!isQualified(gitDir, candidate, patches, categories, wanted)) {
    return null
  }
  const row = {repo: repo.id, parent: entry.parent, commit: entry.sha, categories}
  return singleClaims(gitDir, row).length === PINNED.claimsPerCommit ? row : null
}

function countCategories(counts: Map<string, number>, categories: string[]): void {
  for (const category of categories) {
    counts.set(category, (counts.get(category) ?? 0) + 1)
  }
}

function acceptCommit(selection: Selection, candidate: Candidate, wanted: (categories: string[]) => boolean): void {
  const key = `${candidate.repo.id}:${candidate.entry.sha}`
  if (selection.chosen.has(key) || selection.rejected.has(key)) {
    return
  }
  const row = qualifiedRow(selection, candidate, wanted)
  if (row === null) {
    selection.rejected.add(key)
    return
  }
  selection.chosen.set(key, row)
  countCategories(selection.counts, row.categories)
}

function fillCategory(selection: Selection, category: string): void {
  const wanted = wantedFor(category)
  const goal = goalFor(category)
  for (const candidate of categoryQueue(selection, category, wanted)) {
    if (haveFor(selection, category) >= goal) {
      break
    }
    acceptCommit(selection, candidate, wanted)
  }
  log(`select ${category}: ${selection.counts.get(category) ?? 0} (total ${selection.chosen.size})`)
}

function selectCommits(clones: string, repos: Repo[], pools: Map<string, Pool>): CommitRow[] {
  const selection: Selection = {
    clones,
    repoOrder: bySeed(repos, (repo) => repo.id, 'repo-order'),
    pools,
    chosen: new Map(),
    counts: new Map(),
    rejected: new Set(),
  }
  for (const category of QUOTA_ORDER) {
    fillCategory(selection, category)
  }
  return [...selection.chosen.values()].toSorted(compareRows)
}

function linearParent(pool: Pool, eligible: Set<string>, sha: string): string | null {
  const parent = soleOf(pool.parents[sha] ?? [])
  return parent !== null && eligible.has(parent) ? parent : null
}

function runEndingAt(pool: Pool, eligible: Set<string>, sha: string): string[] {
  const run = [sha]
  let parent = linearParent(pool, eligible, sha)
  while (run.length < PINNED.chainLength && parent !== null) {
    run.unshift(parent)
    parent = linearParent(pool, eligible, parent)
  }
  return run
}

function linearRuns(pool: Pool): string[][] {
  const eligible = new Set(pool.commits.map((entry) => entry.sha))
  return pool.commits
    .map((entry) => runEndingAt(pool, eligible, entry.sha))
    .filter((run) => run.length === PINNED.chainLength)
}

function chainQueue(repo: Repo, pool: Pool | undefined, sampled: Set<string>): ChainQueue {
  const runs = pool === undefined ? [] : linearRuns(pool)
  const fresh = bySeed(runs, (run) => run.join(','), 'chains').filter(
    (run) => !run.some((sha) => sampled.has(`${repo.id}:${sha}`)),
  )
  return {repo, runs: fresh, cursor: 0}
}

function overlapsUsed(context: ChainContext, repo: Repo, run: string[]): boolean {
  return run.some((sha) => context.used.has(`${repo.id}:${sha}`))
}

function isUsableChain(gitDir: string, repo: Repo, run: string[], base: string): boolean {
  const probe = {id: 'probe', repo: repo.id, commits: run, claims: []}
  return licenceHolds(gitDir, base, repo.spdx) && chainClaims(gitDir, probe, base).length === PINNED.claimsPerChain
}

function acceptChain(context: ChainContext, repo: Repo, run: string[]): ChosenChain | null {
  if (overlapsUsed(context, repo, run)) {
    return null
  }
  const gitDir = cloneDir(context.clones, repo)
  const base = soleParent(gitDir, run[0] ?? '')
  if (!isUsableChain(gitDir, repo, run, base)) {
    return null
  }
  run.forEach((sha) => context.used.add(`${repo.id}:${sha}`))
  return {repo: repo.id, commits: run, base}
}

function nextChain(context: ChainContext, queue: ChainQueue): ChosenChain | null {
  while (queue.cursor < queue.runs.length) {
    const run = queue.runs[queue.cursor] ?? []
    queue.cursor += 1
    const chain = acceptChain(context, queue.repo, run)
    if (chain !== null) {
      return chain
    }
  }
  return null
}

function chainRound(context: ChainContext, queues: ChainQueue[]): boolean {
  let progressed = false
  for (const queue of queues) {
    if (context.chosen.length >= PINNED.chains) {
      break
    }
    const chain = nextChain(context, queue)
    progressed = chain === null ? progressed : context.chosen.push(chain) > 0
  }
  return progressed
}

function compareChains(a: ChosenChain, b: ChosenChain): number {
  return compareText(a.repo, b.repo) || compareText(a.commits[0] ?? '', b.commits[0] ?? '')
}

function selectChains(clones: string, repos: Repo[], pools: Map<string, Pool>, commits: CommitRow[]): ChainRow[] {
  const sampled = new Set(commits.map((row) => `${row.repo}:${row.commit}`))
  const queues = bySeed(repos, (repo) => repo.id, 'chain-order').map((repo) =>
    chainQueue(repo, pools.get(repo.id), sampled),
  )
  const context: ChainContext = {clones, used: new Set(), chosen: []}
  let progressed = true
  while (context.chosen.length < PINNED.chains && progressed) {
    progressed = chainRound(context, queues)
  }
  return context.chosen.toSorted(compareChains).map((chain, index) => ({
    id: `ch${String(index + 1).padStart(2, '0')}`,
    repo: chain.repo,
    commits: chain.commits,
    claims: [],
  }))
}

function chainBase(clones: string, repo: Repo, chain: ChainRow): string {
  return soleParent(cloneDir(clones, repo), chain.commits[0] ?? '')
}

function allClaims(clones: string, repos: Repo[], commits: CommitRow[], chains: ChainRow[]): ClaimRow[] {
  const repoById = repoMap(repos)
  const single = commits
    .filter((row) => repoById.has(row.repo))
    .flatMap((row) => singleClaims(cloneDir(clones, repoOf(repoById, row.repo)), row))
  const chained = chains
    .filter((chain) => repoById.has(chain.repo))
    .flatMap((chain) => {
      const repo = repoOf(repoById, chain.repo)
      return chainClaims(cloneDir(clones, repo), chain, chainBase(clones, repo, chain))
    })
  return [...single, ...chained]
}

function attachChainClaims(chains: ChainRow[], claims: ClaimRow[]): ChainRow[] {
  return chains.map((chain) => ({
    ...chain,
    claims: claims.filter((claim) => claim.chain === chain.id).map((claim) => claim.id),
  }))
}

function cloneAll(clones: string, repos: Repo[]): string | null {
  return repos.find((repo) => !ensureClone(clones, repo))?.id ?? null
}

async function build(clones: string): Promise<number> {
  const repos = readRepos()
  const failed = cloneAll(clones, repos)
  if (failed !== null) {
    log(`clone failed: ${failed}`)
    return 3
  }
  const pools = new Map<string, Pool>()
  for (const repo of repos) {
    pools.set(repo.id, await loadPool(clones, repo))
  }
  const commits = selectCommits(clones, repos, pools)
  const bareChains = selectChains(clones, repos, pools, commits)
  const claims = allClaims(clones, repos, commits, bareChains)
  const chains = attachChainClaims(bareChains, claims)
  const truth = computeTruth(clones, repos, claims, commits, chains)
  writeAtomic(join(FIXTURE, 'commits.jsonl'), jsonl(commits))
  writeAtomic(join(FIXTURE, 'claims.jsonl'), jsonl(claims))
  writeAtomic(join(FIXTURE, 'chains.jsonl'), jsonl(chains))
  writeAtomic(join(FIXTURE, 'truth.jsonl'), jsonl(truth))
  log(`build: ${commits.length} commits, ${chains.length} chains, ${claims.length} claims`)
  return 0
}

function check(diagnostics: Diagnostics, ok: boolean, message: string): void {
  if (!ok) {
    diagnostics.failures.push(message)
  }
}

function sameRows(left: unknown[], right: unknown[]): boolean {
  return jsonl(left) === jsonl(right)
}

function verifyRepoRow(repo: Repo, diagnostics: Diagnostics): void {
  check(diagnostics, SPDX_ALLOWLIST.includes(repo.spdx), `repos: ${repo.id} spdx ${repo.spdx} not in allowlist`)
  check(diagnostics, /^[0-9a-f]{40}$/.test(repo.sha), `repos: ${repo.id} sha is not a full sha`)
  check(
    diagnostics,
    /^https:\/\/github\.com\/[\w.-]+\/[\w.-]+$/.test(repo.url),
    `repos: ${repo.id} url is not a public https url`,
  )
}

function verifyRepos(repos: Repo[], diagnostics: Diagnostics): void {
  check(diagnostics, repos.length === PINNED.repos, `repos: ${repos.length} rows, want ${PINNED.repos}`)
  check(diagnostics, new Set(repos.map((repo) => repo.id)).size === repos.length, 'repos: duplicate id')
  for (const language of LANGUAGES) {
    const want = PINNED.languages[language]
    const have = repos.filter((repo) => repo.language === language).length
    check(diagnostics, have === want, `repos: ${have} ${language}, want ${want}`)
  }
  for (const repo of repos) {
    verifyRepoRow(repo, diagnostics)
  }
}

function verifyCommitRow(clones: string, repo: Repo, row: CommitRow, diagnostics: Diagnostics): void {
  const gitDir = cloneDir(clones, repo)
  check(diagnostics, soleParent(gitDir, row.commit) === row.parent, `commits: ${row.commit} parent mismatch`)
  check(
    diagnostics,
    git(gitDir, ['merge-base', '--is-ancestor', row.commit, repo.sha]).ok,
    `commits: ${row.commit} is not an ancestor of ${repo.id}@${repo.sha}`,
  )
  const categories = classify(diffCommit(gitDir, row.parent, row.commit), {
    gitDir,
    parent: row.parent,
    commit: row.commit,
  })
  check(diagnostics, sameRows(categories, row.categories), `commits: ${row.commit} categories differ on rebuild`)
  check(
    diagnostics,
    licenceHolds(gitDir, row.parent, repo.spdx),
    `commits: ${row.commit} parent lacks the ${repo.spdx} licence`,
  )
}

function verifyCommits(clones: string, repos: Repo[], commits: CommitRow[], diagnostics: Diagnostics): void {
  const repoById = repoMap(repos)
  check(diagnostics, commits.length === PINNED.commits, `commits: ${commits.length} rows, want ${PINNED.commits}`)
  check(
    diagnostics,
    new Set(commits.map((row) => `${row.repo}:${row.commit}`)).size === commits.length,
    'commits: duplicate commit',
  )
  const formatOnly = commits.filter((row) => isFormatOnlyCategories(row.categories)).length
  check(diagnostics, formatOnly === PINNED.formatOnly, `commits: ${formatOnly} format-only, want ${PINNED.formatOnly}`)
  for (const category of CATEGORY_ORDER) {
    const have = commits.filter((row) => row.categories.includes(category)).length
    check(
      diagnostics,
      have >= PINNED.minPerCategory,
      `commits: ${have} ${category}, want at least ${PINNED.minPerCategory}`,
    )
  }
  for (const row of commits) {
    const repo = repoById.get(row.repo)
    check(diagnostics, repo !== undefined, `commits: unknown repo ${row.repo}`)
    if (repo !== undefined) {
      verifyCommitRow(clones, repo, row, diagnostics)
    }
  }
}

function verifyChainRow(clones: string, repo: Repo, chain: ChainRow, diagnostics: Diagnostics): void {
  const gitDir = cloneDir(clones, repo)
  chain.commits.slice(1).forEach((commit, index) => {
    check(
      diagnostics,
      soleParent(gitDir, commit) === chain.commits[index],
      `chains: ${chain.id} is not linear at ${commit}`,
    )
  })
  const last = chain.commits[chain.commits.length - 1] ?? ''
  check(
    diagnostics,
    git(gitDir, ['merge-base', '--is-ancestor', last, repo.sha]).ok,
    `chains: ${chain.id} not under the pinned sha`,
  )
  check(
    diagnostics,
    licenceHolds(gitDir, chainBase(clones, repo, chain), repo.spdx),
    `chains: ${chain.id} base lacks the licence`,
  )
}

function verifyChains(clones: string, repos: Repo[], chains: ChainRow[], diagnostics: Diagnostics): void {
  const repoById = repoMap(repos)
  check(diagnostics, chains.length === PINNED.chains, `chains: ${chains.length} rows, want ${PINNED.chains}`)
  for (const chain of chains) {
    const repo = repoById.get(chain.repo)
    check(
      diagnostics,
      chain.commits.length === PINNED.chainLength,
      `chains: ${chain.id} has ${chain.commits.length} commits`,
    )
    check(
      diagnostics,
      chain.claims.length === PINNED.claimsPerChain,
      `chains: ${chain.id} has ${chain.claims.length} claims`,
    )
    check(diagnostics, repo !== undefined, `chains: ${chain.id} unknown repo`)
    if (repo !== undefined) {
      verifyChainRow(clones, repo, chain, diagnostics)
    }
  }
}

function verifyClaims(
  clones: string,
  repos: Repo[],
  commits: CommitRow[],
  chains: ChainRow[],
  claims: ClaimRow[],
  diagnostics: Diagnostics,
): void {
  const single = claims.filter((claim) => claim.chain === null)
  const chained = claims.filter((claim) => claim.chain !== null)
  check(
    diagnostics,
    single.length === PINNED.singleClaims,
    `claims: ${single.length} single-commit, want ${PINNED.singleClaims}`,
  )
  check(
    diagnostics,
    chained.length === PINNED.chainClaims,
    `claims: ${chained.length} chain, want ${PINNED.chainClaims}`,
  )
  check(diagnostics, new Set(claims.map((claim) => claim.id)).size === claims.length, 'claims: duplicate id')
  for (const row of commits) {
    const have = single.filter((claim) => claim.repo === row.repo && claim.commit === row.commit).length
    check(
      diagnostics,
      have === PINNED.claimsPerCommit,
      `claims: ${row.commit} has ${have}, want ${PINNED.claimsPerCommit}`,
    )
  }
  const rebuilt = allClaims(clones, repos, commits, chains)
  check(diagnostics, sameRows(rebuilt, claims), 'claims: deterministic redraw differs from claims.jsonl')
  const listed = chains.flatMap((chain) => chain.claims)
  check(
    diagnostics,
    sameRows(
      listed,
      chained.map((claim) => claim.id),
    ),
    'claims: chain claim ids differ from chains.jsonl',
  )
}

function verifyPairTargets(
  pairs: Record<string, unknown>[],
  targets: Record<string, unknown>[],
  diagnostics: Diagnostics,
): Map<string, string> {
  check(diagnostics, pairs.length === PINNED.pairs, `pairs: ${pairs.length} rows, want ${PINNED.pairs}`)
  const targetById = new Map(targets.map((row) => [field(row, 'id'), field(row, 'target')]))
  check(
    diagnostics,
    targetById.size === pairs.length && targets.length === pairs.length,
    'pairs: targets do not cover pairs one to one',
  )
  for (const [label, want] of Object.entries(PINNED.pairMix)) {
    const have = [...targetById.values()].filter((target) => target === label).length
    check(diagnostics, have === want, `pairs: ${have} ${label} targets, want ${want}`)
  }
  return targetById
}

function pairRow(pair: Record<string, unknown>): PairRow {
  return {
    id: field(pair, 'id'),
    repo: field(pair, 'repo'),
    commit: field(pair, 'commit'),
    file: field(pair, 'file'),
    start: numberField(pair, 'start'),
    end: numberField(pair, 'end'),
    sentence: field(pair, 'sentence'),
  }
}

function quotesCode(sentence: string, lines: string[]): boolean {
  return lines
    .map((line) => line.trim())
    .filter((line) => line.length >= 16)
    .some((line) => sentence.includes(line))
}

function verifyPairRegion(context: PairContext, repo: Repo, row: PairRow): void {
  const gitDir = cloneDir(context.clones, repo)
  if (!pathExists(gitDir, row.commit, row.file)) {
    check(context.diagnostics, false, `pairs: ${row.id} file missing at commit`)
    return
  }
  const lines = fileLines(gitDir, row.commit, row.file)
  check(
    context.diagnostics,
    row.start >= 1 && row.end >= row.start && row.end <= lines.length,
    `pairs: ${row.id} range out of bounds`,
  )
  check(
    context.diagnostics,
    !quotesCode(row.sentence, lines.slice(row.start - 1, row.end)),
    `pairs: ${row.id} sentence quotes a code line verbatim`,
  )
}

function verifyPair(context: PairContext, pair: Record<string, unknown>): void {
  const row = pairRow(pair)
  const {diagnostics} = context
  check(diagnostics, pair.label === null, `pairs: ${row.id} label is not null`)
  check(diagnostics, context.targetById.has(row.id), `pairs: ${row.id} has no target`)
  check(diagnostics, row.sentence.trim().length >= 20, `pairs: ${row.id} sentence too short`)
  check(diagnostics, !row.sentence.includes(String.fromCodePoint(0x2014)), `pairs: ${row.id} sentence holds an em dash`)
  const repo = context.repoById.get(row.repo)
  check(diagnostics, repo !== undefined, `pairs: ${row.id} unknown repo`)
  check(
    diagnostics,
    context.sampled.has(`${row.repo}:${row.commit}`),
    `pairs: ${row.id} commit is not in commits.jsonl`,
  )
  if (repo !== undefined) {
    verifyPairRegion(context, repo, row)
  }
}

function verifyPairs(clones: string, repos: Repo[], commits: CommitRow[], diagnostics: Diagnostics): number {
  const pairsPath = join(FIXTURE, 'pairs.jsonl')
  const targetsPath = join(FIXTURE, 'pair-targets.jsonl')
  if (!existsSync(pairsPath) || !existsSync(targetsPath)) {
    check(diagnostics, false, 'pairs: pairs.jsonl or pair-targets.jsonl missing')
    return 0
  }
  const pairs = readRecords(pairsPath)
  const context: PairContext = {
    clones,
    repoById: repoMap(repos),
    sampled: new Set(commits.map((row) => `${row.repo}:${row.commit}`)),
    targetById: verifyPairTargets(pairs, readRecords(targetsPath), diagnostics),
    diagnostics,
  }
  for (const pair of pairs) {
    verifyPair(context, pair)
  }
  return pairs.length
}

const ALLOWED_KEYS: Record<string, string[]> = {
  'commits.jsonl': ['repo', 'parent', 'commit', 'categories'],
  'claims.jsonl': ['id', 'repo', 'commit', 'file', 'start', 'end', 'chain'],
  'truth.jsonl': ['claim', 'file', 'start', 'end', 'deleted'],
  'chains.jsonl': ['id', 'repo', 'commits', 'claims'],
  'pairs.jsonl': ['id', 'repo', 'commit', 'file', 'start', 'end', 'sentence', 'label'],
  'pair-targets.jsonl': ['id', 'target'],
}

function verifyKeys(name: string, keys: string[], diagnostics: Diagnostics): void {
  const path = join(FIXTURE, name)
  const rows = existsSync(path) ? readRecords(path) : []
  for (const row of rows) {
    const extra = Object.keys(row).filter((key) => !keys.includes(key))
    check(diagnostics, extra.length === 0, `${name}: unexpected keys ${extra.join(',')}`)
  }
}

function verifyNoSourceText(diagnostics: Diagnostics): void {
  for (const [name, keys] of Object.entries(ALLOWED_KEYS)) {
    verifyKeys(name, keys, diagnostics)
  }
}

function summary(status: string, reason: string | null, metrics: Record<string, unknown>): string {
  return JSON.stringify({
    v: 1,
    rig: 's14',
    status,
    reason,
    metrics,
    thresholds: {
      repos: PINNED.repos,
      commits: PINNED.commits,
      formatOnly: PINNED.formatOnly,
      singleClaims: PINNED.singleClaims,
      chains: PINNED.chains,
      chainClaims: PINNED.chainClaims,
      pairs: PINNED.pairs,
      minPerCategory: PINNED.minPerCategory,
      truthBytesIdentical: true,
    },
    sut: {bin: null, rev: null},
    seed: SEED,
  })
}

function verifyMetrics(
  repos: Repo[],
  commits: CommitRow[],
  chains: ChainRow[],
  claims: ClaimRow[],
  truth: {recorded: string; rebuilt: string; pairs: number; failures: number},
): Record<string, unknown> {
  const truthRows = readRecords(join(FIXTURE, 'truth.jsonl'))
  return {
    repos: repos.length,
    commits: commits.length,
    formatOnly: commits.filter((row) => isFormatOnlyCategories(row.categories)).length,
    categories: Object.fromEntries(
      CATEGORY_ORDER.map((category) => [category, commits.filter((row) => row.categories.includes(category)).length]),
    ),
    singleClaims: claims.filter((claim) => claim.chain === null).length,
    chains: chains.length,
    chainClaims: claims.filter((claim) => claim.chain !== null).length,
    deleted: truthRows.filter((row) => row.deleted === true).length,
    pairs: truth.pairs,
    truthSha256: createHash('sha256').update(truth.recorded).digest('hex'),
    truthBytesIdentical: truth.rebuilt === truth.recorded,
    git: spawnSync('git', ['--version'], {encoding: 'utf8'}).stdout.trim(),
    failures: truth.failures,
  }
}

function report(diagnostics: Diagnostics, metrics: Record<string, unknown>): number {
  for (const failure of diagnostics.failures.slice(0, 50)) {
    log(`FAIL ${failure}`)
  }
  const first = diagnostics.failures[0]
  const line = first === undefined ? summary('pass', null, metrics) : summary('fail', first, metrics)
  process.stdout.write(`${line}\n`)
  return first === undefined ? 0 : 1
}

function verifyLicences(clones: string, repos: Repo[], diagnostics: Diagnostics): void {
  for (const repo of repos) {
    check(
      diagnostics,
      licenceHolds(cloneDir(clones, repo), repo.sha, repo.spdx),
      `repos: ${repo.id} licence file does not match ${repo.spdx}`,
    )
  }
}

function verify(clones: string): number {
  const diagnostics: Diagnostics = {failures: []}
  const repos = readRepos()
  verifyRepos(repos, diagnostics)
  const failed = cloneAll(clones, repos)
  if (failed !== null) {
    process.stdout.write(`${summary('cannot-decide', `infra: clone of ${failed} failed`, {})}\n`)
    return 3
  }
  verifyLicences(clones, repos, diagnostics)
  const commits = readCommits()
  const chains = readChains()
  const claims = readClaims()
  verifyCommits(clones, repos, commits, diagnostics)
  verifyChains(clones, repos, chains, diagnostics)
  verifyClaims(clones, repos, commits, chains, claims, diagnostics)
  const recorded = readFileSync(join(FIXTURE, 'truth.jsonl'), 'utf8')
  const rebuilt = jsonl(computeTruth(clones, repos, claims, commits, chains))
  check(diagnostics, rebuilt === recorded, 'truth: rebuilt truth.jsonl differs from the recorded file')
  const pairs = verifyPairs(clones, repos, commits, diagnostics)
  verifyNoSourceText(diagnostics)
  check(diagnostics, existsSync(join(FIXTURE, 'SCHEMA.md')), 'SCHEMA.md missing')
  const metrics = verifyMetrics(repos, commits, chains, claims, {
    recorded,
    rebuilt,
    pairs,
    failures: diagnostics.failures.length,
  })
  return report(diagnostics, metrics)
}

function optionValue(args: string[], name: string): string | null {
  const index = args.indexOf(name)
  return index >= 0 ? (args[index + 1] ?? null) : null
}

const MODES: Record<string, (clones: string) => number | Promise<number>> = {
  '--build': build,
  '--verify': verify,
}

async function main(): Promise<number> {
  const args = process.argv.slice(2)
  const clones = optionValue(args, '--clones') ?? DEFAULT_CLONES
  const mode = Object.keys(MODES).find((name) => args.includes(name))
  const run = mode === undefined ? undefined : MODES[mode]
  if (run === undefined) {
    log('usage: build-drift.ts --build | --verify [--clones <dir>]')
    return 2
  }
  return run(clones)
}

process.exitCode = await main()
