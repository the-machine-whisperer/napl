import {execFileSync} from 'node:child_process'
import {existsSync, readdirSync, readFileSync, type Dirent} from 'node:fs'
import {join, relative} from 'node:path'

const ROOT = process.cwd()

const CONTENT_ROOT = join(ROOT, 'apps/site/content')

const LANDING_ROOT = join(ROOT, 'apps/site/src/components')

const NPM_ROOT = join(ROOT, 'npm')

const COMMAND_LIST_FILES = ['README.md', 'AGENTS.md']

const MARKDOWN_RE = /\.mdx?$/

const ALLOWED_EMOJI = new Set(['\u{1F9D1}', '\u{1F916}'])

const NAPL_BIN = process.env.NAPL_BIN ?? 'napl'

const MISSING_BINARY =
  `the napl binary could not be run as "${NAPL_BIN}". Set NAPL_BIN to an absolute path ` +
  'to a built napl binary, or put napl on PATH. This check never skips: the documented ' +
  'command list is compared against the registry that binary prints.'

const DISPATCH_VERBS = new Set(['help'])

const HISTORY_OPENER = /^\s*>\s*History:/

const BLOCKQUOTE_LINE = /^\s*>/

const FENCE_LINE = /^\s*(```|~~~)/

const HEADING_LINE = /^(#{1,6})\s+(.*?)\s*#*\s*$/

const LIST_OR_TABLE_LINE = /^\s*(\||[-*+]\s|\d+\.\s)/

const LISTED_COMMAND = /`napl ([a-z][a-z0-9-]*)[^`]*`/g

const INLINE_SPAN = /`([^`]+)`/g

type Matcher = {pattern: RegExp; message: string; allow?: Set<string>}

const MATCHERS: Matcher[] = [
  {pattern: /\u2014/g, message: 'Em dash is not allowed. Use a comma, colon, or period.'},
  {
    pattern: /\p{Extended_Pictographic}/gu,
    message: 'Emoji is not allowed. Only NAPL file-extension aliases are permitted.',
    allow: ALLOWED_EMOJI,
  },
]

const DRIFT_TERMS: Matcher[] = [
  {pattern: /\bnapl gen(?![\w-])/g, message: 'Retired command "napl gen" outside a "> History:" note.'},
  {pattern: /(?<![\w.-])rust\//g, message: 'Retired path "rust/" outside a "> History:" note.'},
  {pattern: /(?<![\w.-])conformance\//g, message: 'Retired path "conformance/" outside a "> History:" note.'},
]

type Violation = {file: string; line: number; column: number; message: string}

const VERIFY_ROOT = join(ROOT, 'scripts/verify')

const UNWIRED_HEADING = '## Not run by a workflow'

type VerifyDocs = {readme: string; unwired: string; wired: string}

function readVerifyDocs(readmeFile: string): VerifyDocs {
  const readme = readFileSync(readmeFile, 'utf8')
  const unwired = (readme.split(`\n${UNWIRED_HEADING}\n`)[1] ?? '').split('\n## ')[0] ?? ''
  const workflows = join(ROOT, '.github/workflows')
  const wired = readdirSync(workflows)
    .map((name) => readFileSync(join(workflows, name), 'utf8'))
    .join('\n')
    .split('\n')
    .filter((line) => !line.trimStart().startsWith('#'))
    .join('\n')
  return {readme, unwired, wired}
}

function isListed(name: string, docs: VerifyDocs): boolean {
  return docs.readme.includes(`\`${name}`)
}

function runsOrSaysWhyNot(name: string, docs: VerifyDocs): boolean {
  if (docs.wired.includes(`scripts/verify/${name}`)) return true
  return new RegExp(`^- \`${name.replace('.', '\\.')}\`: \\S`, 'm').test(docs.unwired)
}

function checkVerifyScripts(): Violation[] {
  const file = join(VERIFY_ROOT, 'README.md')
  const docs = readVerifyDocs(file)
  const report = (message: string): Violation => ({file: relative(ROOT, file), line: 1, column: 1, message})
  const entries = readdirSync(VERIFY_ROOT, {withFileTypes: true})
  const scripts = entries.map((entry) => entry.name).filter((name) => name.endsWith('.sh'))
  const directories = entries.filter((entry) => entry.isDirectory()).map((entry) => `${entry.name}/`)
  const unlisted = [...directories, ...scripts].filter((name) => !isListed(name, docs))
  const unexplained = scripts.filter((name) => isListed(name, docs) && !runsOrSaysWhyNot(name, docs))
  return [
    ...unlisted.map((name) => report(`scripts/verify/${name} is not listed in this README.`)),
    ...unexplained.map((name) =>
      report(`scripts/verify/${name} is in no workflow and "${UNWIRED_HEADING}" gives no reason for it.`),
    ),
  ]
}

type Line = {number: number; text: string}

function isMarkdownFile(entry: Dirent): boolean {
  return entry.isFile() && MARKDOWN_RE.test(entry.name)
}

function entryPath(entry: Dirent): string {
  return join(entry.parentPath, entry.name)
}

function collectFiles(root: string, keep: (entry: Dirent) => boolean): string[] {
  const entries = readdirSync(root, {withFileTypes: true, recursive: true})
  return entries
    .filter(keep)
    .map(entryPath)
    .toSorted((a, b) => a.localeCompare(b))
}

function isFile(entry: Dirent): boolean {
  return entry.isFile()
}

function isAllowed(character: string, allow: Set<string> | undefined): boolean {
  return allow !== undefined && allow.has(character)
}

function scanLineWithMatcher(file: string, lineNumber: number, line: string, matcher: Matcher): Violation[] {
  const violations: Violation[] = []
  matcher.pattern.lastIndex = 0
  let match = matcher.pattern.exec(line)
  while (match !== null) {
    if (!isAllowed(match[0], matcher.allow)) {
      violations.push({file, line: lineNumber, column: match.index + 1, message: matcher.message})
    }
    match = matcher.pattern.exec(line)
  }
  return violations
}

function scanLines(file: string, lines: Line[], matchers: Matcher[]): Violation[] {
  return lines.flatMap((line) =>
    matchers.flatMap((matcher) => scanLineWithMatcher(file, line.number, line.text, matcher)),
  )
}

function readLines(path: string): Line[] {
  return readFileSync(path, 'utf8')
    .split('\n')
    .map((text, index) => ({number: index + 1, text}))
}

function relativeName(path: string): string {
  return relative(ROOT, path)
}

function scanStyle(path: string): Violation[] {
  return scanLines(relativeName(path), readLines(path), MATCHERS)
}

function outsideHistoryNotes(lines: Line[]): Line[] {
  const kept: Line[] = []
  let inNote = false
  for (const line of lines) {
    inNote = inNote ? BLOCKQUOTE_LINE.test(line.text) : HISTORY_OPENER.test(line.text)
    if (!inNote) kept.push(line)
  }
  return kept
}

function driftLines(path: string): Line[] {
  const lines = readLines(path)
  return MARKDOWN_RE.test(path) ? outsideHistoryNotes(lines) : lines
}

function scanDrift(path: string): Violation[] {
  return scanLines(relativeName(path), driftLines(path), DRIFT_TERMS)
}

function npmReadmes(): string[] {
  return readdirSync(NPM_ROOT, {withFileTypes: true})
    .filter((entry) => entry.isDirectory())
    .map((entry) => join(NPM_ROOT, entry.name, 'README.md'))
    .filter((path) => existsSync(path))
    .toSorted((a, b) => a.localeCompare(b))
}

function driftScope(): string[] {
  return [
    ...COMMAND_LIST_FILES.map((name) => join(ROOT, name)),
    ...collectFiles(CONTENT_ROOT, isFile),
    ...collectFiles(LANDING_ROOT, isFile),
    ...npmReadmes(),
  ]
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null
}

function stringField(value: unknown, key: string): string | null {
  if (!isRecord(value)) return null
  const field = value[key]
  return typeof field === 'string' ? field : null
}

function packageDescription(): string {
  const parsed: unknown = JSON.parse(readFileSync(join(ROOT, 'package.json'), 'utf8'))
  return stringField(parsed, 'description') ?? ''
}

function scanPackageDescription(): Violation[] {
  return scanLines('package.json (description)', [{number: 1, text: packageDescription()}], DRIFT_TERMS)
}

function commandName(entry: unknown): string | null {
  return stringField(entry, 'name')
}

function isName(name: string | null): name is string {
  return name !== null
}

function parseHelp(help: string): unknown {
  try {
    return JSON.parse(help)
  } catch (error) {
    throw new Error(`"${NAPL_BIN} --help" printed no JSON registry`, {cause: error})
  }
}

function registryEntries(parsed: unknown): unknown[] {
  const commands: unknown = isRecord(parsed) ? parsed.commands : undefined
  if (!Array.isArray(commands) || commands.length === 0) {
    throw new Error(`"${NAPL_BIN} --help" printed no commands[] array`)
  }
  return commands
}

function parseRegistry(help: string): Set<string> {
  const names = registryEntries(parseHelp(help)).map(commandName)
  const valid = names.filter(isName)
  if (valid.length !== names.length) {
    throw new Error(`"${NAPL_BIN} --help" printed a commands[] entry without a name`)
  }
  return new Set(valid)
}

function registeredCommands(): Set<string> {
  let help: string
  try {
    help = execFileSync(NAPL_BIN, ['--help'], {encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe']})
  } catch (error) {
    throw new Error(MISSING_BINARY, {cause: error})
  }
  return parseRegistry(help)
}

function isFenceLine(line: Line): boolean {
  return FENCE_LINE.test(line.text)
}

function withFenceState(lines: Line[]): {line: Line; fenced: boolean}[] {
  let fenced = false
  return lines.map((line) => {
    if (isFenceLine(line)) {
      fenced = !fenced
      return {line, fenced: true}
    }
    return {line, fenced}
  })
}

function headingOf(line: Line): {level: number; title: string} | null {
  const match = HEADING_LINE.exec(line.text)
  if (match === null) return null
  return {level: (match[1] ?? '').length, title: match[2] ?? ''}
}

type ProseLine = {line: Line; heading: {level: number; title: string} | null}

function closesSection(entry: ProseLine, level: number): boolean {
  return entry.heading !== null && entry.heading.level <= level
}

function sectionBody(rest: ProseLine[], level: number): Line[] {
  const end = rest.findIndex((entry) => closesSection(entry, level))
  return (end === -1 ? rest : rest.slice(0, end)).map((entry) => entry.line)
}

function commandsSection(lines: Line[]): Line[] | null {
  const prose = withFenceState(lines)
    .filter((entry) => !entry.fenced)
    .map((entry) => ({line: entry.line, heading: headingOf(entry.line)}))
  const start = prose.findIndex((entry) => entry.heading?.title === 'Commands')
  const heading = prose[start]?.heading
  if (heading === undefined || heading === null) return null
  return sectionBody(prose.slice(start + 1), heading.level)
}

function isListLine(line: Line): boolean {
  return LIST_OR_TABLE_LINE.test(line.text)
}

function listedOnLine(line: Line): [string, number][] {
  return [...line.text.matchAll(LISTED_COMMAND)].map((match): [string, number] => [match[1] ?? '', line.number])
}

function listedCommands(section: Line[]): Map<string, number> {
  return new Map(section.filter(isListLine).flatMap(listedOnLine).toReversed())
}

function checkCommandList(file: string, registry: Set<string>): Violation[] {
  const section = commandsSection(outsideHistoryNotes(readLines(join(ROOT, file))))
  if (section === null) {
    return [{file, line: 1, column: 1, message: 'No "Commands" section listing the registered napl commands.'}]
  }
  const listed = listedCommands(section)
  const firstLine = section[0]?.number ?? 1
  const unregistered = [...listed]
    .filter(([name]) => !registry.has(name))
    .map(([name, line]) => ({
      file,
      line,
      column: 1,
      message: `Lists "napl ${name}", which napl --help does not register.`,
    }))
  const missing = [...registry]
    .filter((name) => !listed.has(name))
    .toSorted((a, b) => a.localeCompare(b))
    .map((name) => ({file, line: firstLine, column: 1, message: `The command list omits registered "napl ${name}".`}))
  return [...unregistered, ...missing]
}

function fencedSpellings(text: string): string[] {
  return text
    .replace(/\s+#\s.*$/, '')
    .split(/\|\||&&|[|;]/)
    .map((segment) => segment.trim().replace(/^\$\s*/, ''))
    .filter((segment) => segment.startsWith('napl '))
}

function inlineSpellings(text: string): string[] {
  return [...text.matchAll(INLINE_SPAN)]
    .map((match) => (match[1] ?? '').trim())
    .filter((span) => span.startsWith('napl '))
}

function spelledVerb(spelling: string): string | null {
  const verb = spelling.split(/\s+/)[1] ?? ''
  return /^[a-z][a-z0-9-]*$/.test(verb) ? verb : null
}

function checkSpellings(file: string, registry: Set<string>): Violation[] {
  const lines = withFenceState(outsideHistoryNotes(readLines(join(ROOT, file))))
  return lines.flatMap(({line, fenced}) => {
    if (isFenceLine(line)) return []
    const spellings = fenced ? fencedSpellings(line.text) : inlineSpellings(line.text)
    return spellings
      .map(spelledVerb)
      .filter((verb) => verb !== null && !registry.has(verb) && !DISPATCH_VERBS.has(verb))
      .map((verb) => ({
        file,
        line: line.number,
        column: 1,
        message: `Spells "napl ${verb}", which napl --help does not register.`,
      }))
  })
}

function checkRegistry(): Violation[] {
  const registry = registeredCommands()
  return COMMAND_LIST_FILES.flatMap((file) => [...checkCommandList(file, registry), ...checkSpellings(file, registry)])
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

function checkRegistryOrExit(): Violation[] {
  try {
    return checkRegistry()
  } catch (error) {
    process.stderr.write(`${errorMessage(error)}\n`)
    process.exit(1)
  }
}

function main(): void {
  const registryViolations = checkRegistryOrExit()
  const violations = [
    ...checkVerifyScripts(),
    ...collectFiles(CONTENT_ROOT, isMarkdownFile).flatMap(scanStyle),
    ...driftScope().flatMap(scanDrift),
    ...scanPackageDescription(),
    ...registryViolations,
  ]
  for (const violation of violations) {
    process.stdout.write(`${violation.file}:${violation.line}:${violation.column} ${violation.message}\n`)
  }
  if (violations.length > 0) {
    process.stdout.write(`\n${violations.length} content violation(s) found.\n`)
    process.exit(1)
  }
}

main()
