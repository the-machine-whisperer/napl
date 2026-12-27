import {execFile} from 'node:child_process'
import {readFileSync, readdirSync} from 'node:fs'
import {join, relative, resolve} from 'node:path'
import {promisify} from 'node:util'
import {beforeAll, describe, expect, it} from 'vitest'

const run = promisify(execFile)
const contentDir = resolve(import.meta.dirname, '../../content')
const naplBin = process.env.NAPL_BIN ?? 'napl'
const MISSING_BINARY =
  `the napl binary could not be run as "${naplBin}". Set NAPL_BIN to an absolute path ` +
  'to a built napl binary, or put napl on PATH. This gate never skips: docs that spell ' +
  'commands the binary does not have are the exact failure it exists to catch.'

const ALWAYS_VALID_FLAGS: ReadonlySet<string> = new Set(['--help', '-h', '--version', '-V'])

const FORWARDING_COMMANDS: ReadonlyArray<string> = ['agent']

const FORWARDS_VERBATIM = /forwarded verbatim/

interface CommandSummary {
  name: string
  usage: string
}

interface FlagSummary {
  name: string
  short: string | null
  arity: number
}

interface Spelling {
  file: string
  line: number
  command: string
  flags: string[]
  bare: boolean
}

const mdxFiles = (dir: string, out: string[] = []): string[] => {
  for (const entry of readdirSync(dir, {withFileTypes: true})) {
    const full = join(dir, entry.name)
    if (entry.isDirectory()) mdxFiles(full, out)
    else if (entry.name.endsWith('.mdx')) out.push(full)
  }
  return out.toSorted((a, b) => a.localeCompare(b))
}

const tokenize = (segment: string): string[] => {
  const tokens = segment.match(/(?:[^\s'"]|'[^']*'|"[^"]*")+/g) ?? []
  return tokens.map((token) => token.replace(/^['"]|['"]$/g, ''))
}

const segmentsOf = (line: string): string[] =>
  line
    .replace(/\s+#\s.*$/, '')
    .split(/\|\||&&|[|;]/)
    .map((segment) => segment.trim().replace(/^\$\s*/, ''))

const spelledIn = (segment: string): Pick<Spelling, 'command' | 'flags' | 'bare'> | null => {
  if (!segment.startsWith('napl ')) return null
  const [, named, ...rest] = tokenize(segment)
  if (named === undefined || named.startsWith('-')) return null
  if (named.endsWith(':')) return {command: named.slice(0, -1), flags: [], bare: false}
  const flags = rest.filter((token) => token.startsWith('-') && token !== '-')
  return {command: named, flags, bare: rest.length === 0}
}

const spellingsIn = (file: string): Spelling[] => {
  const source = readFileSync(file, 'utf8')
  const rel = relative(contentDir, file)
  const found: Spelling[] = []
  let fenced = false
  source.split('\n').forEach((raw, index) => {
    if (/^\s*(```|~~~)/.test(raw)) {
      fenced = !fenced
      return
    }
    if (!fenced) return
    for (const segment of segmentsOf(raw)) {
      const spelled = spelledIn(segment)
      if (spelled !== null) found.push({file: rel, line: index + 1, ...spelled})
    }
  })
  return found
}

const at = (spelling: Spelling): string => `${spelling.file}:${spelling.line}`

const acceptedFlagNames = (flags: readonly FlagSummary[]): ReadonlySet<string> => {
  const accepted = new Set<string>(ALWAYS_VALID_FLAGS)
  for (const flag of flags) {
    accepted.add(flag.name)
    if (flag.short !== null) accepted.add(flag.short)
  }
  return accepted
}

const misspelledFlags = (spelling: Spelling, flags: readonly FlagSummary[]): string[] => {
  const accepted = acceptedFlagNames(flags)
  return spelling.flags
    .map((spelled) => spelled.split('=')[0] ?? spelled)
    .filter((name) => !accepted.has(name))
    .map((name) => `${at(spelling)} napl ${spelling.command} ${name}`)
}

describe('documented napl commands exist in the binary', () => {
  let realCommands: ReadonlySet<string>
  const usageByCommand = new Map<string, string>()
  const flagsByCommand = new Map<string, FlagSummary[]>()
  let spellings: Spelling[] = []

  beforeAll(async () => {
    let rootHelp: string
    try {
      rootHelp = (await run(naplBin, ['--help'])).stdout
    } catch (error) {
      throw new Error(MISSING_BINARY, {cause: error})
    }
    const parsed = JSON.parse(rootHelp) as {commands: CommandSummary[]}
    realCommands = new Set(parsed.commands.map((command) => command.name))
    for (const command of parsed.commands) usageByCommand.set(command.name, command.usage)
    spellings = mdxFiles(contentDir).flatMap(spellingsIn)
    const spelled = new Set([...spellings.map((spelling) => spelling.command), ...FORWARDING_COMMANDS])
    for (const command of spelled) {
      if (!realCommands.has(command)) continue
      const help = (await run(naplBin, [command, '--help'])).stdout
      flagsByCommand.set(command, (JSON.parse(help) as {flags: FlagSummary[]}).flags)
    }
  })

  it('finds napl invocations in fenced blocks to check', () => {
    expect(spellings.length).toBeGreaterThan(0)
  })

  it('spells only real commands', () => {
    const ghosts = spellings
      .filter((spelling) => !realCommands.has(spelling.command))
      .map((spelling) => `${spelling.file} :: napl ${spelling.command}`)
    expect(ghosts.toSorted()).toStrictEqual([])
  })

  it('exempts only the verbs the binary forwards verbatim, which own no flag table to check against', () => {
    for (const command of FORWARDING_COMMANDS.filter((candidate) => realCommands.has(candidate))) {
      expect(realCommands.has(command)).toBe(true)
      expect(usageByCommand.get(command)).toMatch(FORWARDS_VERBATIM)
      expect(flagsByCommand.get(command)).toStrictEqual([])
    }
  })

  it('spells only flags the command actually accepts, except after a verb that forwards them elsewhere', () => {
    const invalid = spellings.flatMap((spelling) => {
      const flags = flagsByCommand.get(spelling.command)
      if (!flags || FORWARDING_COMMANDS.includes(spelling.command)) return []
      return misspelledFlags(spelling, flags)
    })
    expect(invalid).toStrictEqual([])
  })

  it('never documents a bare napl q, which the binary rejects with exit 2', async () => {
    const bareQ = spellings.filter((spelling) => spelling.command === 'q' && spelling.bare).map(at)
    expect(bareQ).toStrictEqual([])
    const exitCode = await run(naplBin, ['q']).then(
      () => 0,
      (error: unknown) => (error as {code?: number}).code ?? -1,
    )
    expect(exitCode).toBe(2)
  })
})
