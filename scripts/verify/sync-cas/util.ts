import {createHash} from 'node:crypto'
import {appendFileSync, existsSync, mkdirSync, readFileSync, renameSync, writeFileSync} from 'node:fs'
import {dirname} from 'node:path'

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

export function asString(value: unknown): string | null {
  return typeof value === 'string' ? value : null
}

export function asNumber(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null
}

export function asNullableString(value: unknown): string | null | undefined {
  if (value === null) return null
  return typeof value === 'string' ? value : undefined
}

export function asStringArray(value: unknown): string[] | null {
  if (!Array.isArray(value)) return null
  const out: string[] = []
  for (const item of value) {
    if (typeof item !== 'string') return null
    out.push(item)
  }
  return out
}

export function parseJson(text: string): unknown {
  try {
    return JSON.parse(text)
  } catch {
    return undefined
  }
}

export function sha256(text: string): string {
  return createHash('sha256').update(text).digest('hex')
}

export function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

export type Rng = {
  next: () => number
  int: (low: number, high: number) => number
  pick: <T>(items: readonly T[]) => T
  chance: (probability: number) => boolean
  weighted: <T>(items: readonly {item: T; weight: number}[]) => T
}

export function makeRng(seed: number): Rng {
  let state = seed >>> 0
  const next = (): number => {
    state = (state + 0x6d2b79f5) >>> 0
    let t = state
    t = Math.imul(t ^ (t >>> 15), t | 1)
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61)
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296
  }
  const int = (low: number, high: number): number => low + Math.floor(next() * (high - low + 1))
  const pick = <T>(items: readonly T[]): T => {
    const chosen = items[int(0, items.length - 1)]
    if (chosen === undefined) throw new Error('pick from an empty list')
    return chosen
  }
  const chance = (probability: number): boolean => next() < probability
  const weighted = <T>(items: readonly {item: T; weight: number}[]): T => {
    const total = items.reduce((sum, entry) => sum + entry.weight, 0)
    let ticket = next() * total
    for (const entry of items) {
      ticket -= entry.weight
      if (ticket < 0) return entry.item
    }
    const last = items[items.length - 1]
    if (last === undefined) throw new Error('weighted pick from an empty list')
    return last.item
  }
  return {next, int, pick, chance, weighted}
}

export function walkAncestors(head: string, parentsOf: (name: string) => string[]): Set<string> {
  const seen = new Set<string>()
  const stack = [head]
  for (let name = stack.pop(); name !== undefined; name = stack.pop()) {
    if (seen.has(name)) continue
    seen.add(name)
    stack.push(...parentsOf(name))
  }
  return seen
}

export function ensureDir(dir: string): void {
  mkdirSync(dir, {recursive: true})
}

export function writeAtomic(file: string, text: string): void {
  ensureDir(dirname(file))
  const temp = `${file}.${process.pid}.tmp`
  writeFileSync(temp, text)
  renameSync(temp, file)
}

export function appendLine(file: string, value: unknown): void {
  ensureDir(dirname(file))
  appendFileSync(file, `${JSON.stringify(value)}\n`)
}

function jsonLines(buffer: Buffer): string[] {
  return buffer
    .toString('utf8')
    .split('\n')
    .filter((line) => line.trim() !== '')
}

export function isDefined<T>(value: T | undefined): value is T {
  return value !== undefined
}

export function isString(value: unknown): value is string {
  return typeof value === 'string'
}

export function readJsonl(file: string, fromByte = 0): {rows: unknown[]; nextByte: number} {
  if (!existsSync(file)) return {rows: [], nextByte: fromByte}
  const buffer = readFileSync(file).subarray(fromByte)
  const complete = buffer.lastIndexOf(10) + 1
  const rows = jsonLines(buffer.subarray(0, complete)).map(parseJson).filter(isDefined)
  return {rows, nextByte: fromByte + complete}
}

export function needObject(value: unknown, what: string): Record<string, unknown> {
  if (!isRecord(value)) throw new Error(`${what} is not an object`)
  return value
}

export function needArray(value: unknown, what: string): unknown[] {
  if (!Array.isArray(value)) throw new Error(`${what} is not a list`)
  return value
}

export function needString(raw: Record<string, unknown>, key: string): string {
  const value = asString(raw[key])
  if (value === null) throw new Error(`${key} is not a string`)
  return value
}

export function needNumber(raw: Record<string, unknown>, key: string): number {
  const value = asNumber(raw[key])
  if (value === null) throw new Error(`${key} is not a number`)
  return value
}

export function needNullableString(raw: Record<string, unknown>, key: string): string | null {
  const value = asNullableString(raw[key])
  if (value === undefined) throw new Error(`${key} is neither a string nor null`)
  return value
}

export function needStringArray(raw: Record<string, unknown>, key: string): string[] {
  const value = asStringArray(raw[key])
  if (value === null) throw new Error(`${key} is not a list of strings`)
  return value
}

export function optionalString(raw: Record<string, unknown>, key: string): string | null {
  return asString(raw[key])
}

export function percentile(values: readonly number[], p: number): number | null {
  if (values.length === 0) return null
  const sorted = values.toSorted((a, b) => a - b)
  const index = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1))
  return sorted[index] ?? null
}

export function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

export function log(message: string): void {
  process.stderr.write(`${message}\n`)
}
