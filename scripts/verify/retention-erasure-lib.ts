import {spawn} from 'node:child_process'
import {createHash, randomBytes} from 'node:crypto'
import {accessSync, constants, readdirSync, readFileSync, statSync} from 'node:fs'
import {delimiter, join, relative} from 'node:path'

export type Json = Record<string, unknown>
export type Verdict = 'pass' | 'fail' | 'cannot-decide'
export type Part = {verdict: Verdict; misses: string[]; reason?: string; measured: Json}
export type Ran = {code: number; stdout: string; stderr: string}

export function isRecord(value: unknown): value is Json {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

export function record(value: unknown): Json {
  return isRecord(value) ? value : {}
}

export function list(value: unknown): unknown[] {
  return Array.isArray(value) ? value : []
}

export function text(value: unknown): string {
  return typeof value === 'string' ? value : ''
}

export function parse(source: string): Json {
  try {
    return record(JSON.parse(source))
  } catch {
    return {}
  }
}

export function run(
  bin: string,
  args: string[],
  options: {cwd: string; env: Record<string, string>; input?: string; timeout?: number},
): Promise<Ran> {
  return new Promise((resolve) => {
    const child = spawn(bin, args, {
      cwd: options.cwd,
      env: options.env,
      timeout: options.timeout ?? 60_000,
      killSignal: 'SIGKILL',
    })
    const out: Buffer[] = []
    const err: Buffer[] = []
    child.stdout.on('data', (chunk: Buffer) => out.push(chunk))
    child.stderr.on('data', (chunk: Buffer) => err.push(chunk))
    child.on('error', (error) => resolve({code: 127, stdout: '', stderr: error.message}))
    child.on('close', (code) =>
      resolve({
        code: code ?? 1,
        stdout: Buffer.concat(out).toString('utf8'),
        stderr: Buffer.concat(err).toString('utf8'),
      }),
    )
    child.stdin.on('error', () => undefined)
    child.stdin.end(options.input ?? '')
  })
}

export async function must(
  bin: string,
  args: string[],
  options: {cwd: string; env: Record<string, string>; input?: string; timeout?: number},
): Promise<string> {
  const ran = await run(bin, args, options)
  if (ran.code !== 0) {
    throw new Error(
      `setup: ${bin.split('/').pop()} ${args.join(' ')} answered ${ran.code}: ${ran.stderr.slice(0, 400)}`,
    )
  }
  return ran.stdout
}

export function executable(path: string): boolean {
  try {
    accessSync(path, constants.X_OK)
    return statSync(path).isFile()
  } catch {
    return false
  }
}

export function onPath(tool: string): string | null {
  const found = (process.env['PATH'] ?? '')
    .split(delimiter)
    .map((directory) => join(directory, tool))
    .find(executable)
  return found ?? null
}

export function filesUnder(root: string): string[] {
  const entries = (() => {
    try {
      return readdirSync(root, {withFileTypes: true})
    } catch {
      return []
    }
  })()
  return entries.flatMap((entry) => {
    const path = join(root, entry.name)
    return entry.isDirectory() ? filesUnder(path) : [path]
  })
}

export function tree(root: string): Map<string, Buffer> {
  return new Map(filesUnder(root).map((path) => [relative(root, path), readFileSync(path)]))
}

export function differences(before: Map<string, Buffer>, after: Map<string, Buffer>): string[] {
  const changed = [...before].filter(([name, bytes]) => !after.get(name)?.equals(bytes)).map(([name]) => name)
  const added = [...after.keys()].filter((name) => !before.has(name))
  return [...changed, ...added].toSorted()
}

export function holding(root: string, needles: string[]): Map<string, string[]> {
  const files = filesUnder(root).map((path) => ({path: relative(root, path), bytes: readFileSync(path)}))
  return new Map(
    needles.map((needle) => [
      needle,
      files.filter((file) => file.bytes.includes(needle) || file.path.includes(needle)).map((file) => file.path),
    ]),
  )
}

export function sha256(bytes: Buffer | string): string {
  return createHash('sha256').update(bytes).digest('hex')
}

export function canary(label: string): string {
  return `canary-${label}-${randomBytes(6).toString('hex')}`
}

export function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

export function judged(misses: string[], measured: Json): Part {
  return {verdict: misses.length === 0 ? 'pass' : 'fail', misses, measured}
}

export function undecided(reason: string, measured: Json = {}): Part {
  return {verdict: 'cannot-decide', misses: [], reason, measured}
}
