import {readdirSync, readFileSync, writeFileSync} from 'node:fs'
import {join} from 'node:path'

export const CREDENTIALS = {
  'claude-code': ['ANTHROPIC_API_KEY', 'CLAUDE_CODE_OAUTH_TOKEN'],
  codex: ['CODEX_API_KEY', 'OPENAI_API_KEY'],
}

const SHORTEST = 8
const HIDDEN = '[credential]'
const NAMES: string[] = Object.values(CREDENTIALS).flat()

function values(): string[] {
  return NAMES.map((name) => process.env[name] ?? '')
    .filter((value) => value.length >= SHORTEST)
    .toSorted((a, b) => b.length - a.length)
}

export function scrub(text: string): string {
  return values().reduce((left, value) => left.replaceAll(value, HIDDEN), text)
}

export function withheld(env: NodeJS.ProcessEnv): Record<string, string> {
  return Object.fromEntries(
    Object.entries(env).flatMap(([name, value]) => (NAMES.includes(name) ? [] : [[name, value ?? '']])),
  )
}

export function say(text: string): void {
  process.stderr.write(`${scrub(text)}\n`)
}

export function show(text: string): void {
  process.stdout.write(`${scrub(text)}\n`)
}

function cleared(path: string, held: Buffer[]): void {
  try {
    const content = readFileSync(path)
    if (!held.some((value) => content.includes(value))) return
    writeFileSync(path, Buffer.from(scrub(content.toString('latin1')), 'latin1'))
  } catch (error) {
    say(`cannot clear the credentials from ${path}: ${error instanceof Error ? error.message : String(error)}`)
  }
}

function walk(dir: string, held: Buffer[]): void {
  for (const entry of readdirSync(dir, {withFileTypes: true})) {
    const path = join(dir, entry.name)
    if (entry.isDirectory()) walk(path, held)
    if (entry.isFile()) cleared(path, held)
  }
}

export function scrubFiles(root: string): void {
  const held = values().map((value) => Buffer.from(value))
  if (held.length > 0) walk(root, held)
}
