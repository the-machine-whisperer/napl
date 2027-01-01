import {spawnSync} from 'node:child_process'
import {type Run} from './version-skew-lib.ts'

const SIGNALS = ['SIGINT', 'SIGTERM', 'SIGHUP', 'SIGQUIT'] as const
const OUT_OF_TIME = 'a call ran out of time'
const ROUNDS = 5

export function limited(width: number) {
  const waiting: (() => void)[] = []
  let running = 0
  return async <T>(task: () => Promise<T>): Promise<T> => {
    if (running >= width) await new Promise<void>((wake) => waiting.push(wake))
    else running += 1
    try {
      return await task()
    } finally {
      const next = waiting.shift()
      if (next) next()
      else running -= 1
    }
  }
}

export function ranOutOfTime(error: unknown): boolean {
  return error instanceof Error && error.message.startsWith(OUT_OF_TIME)
}

export function timed(run: Run, seconds: number): Run {
  return async (bin, args, cwd, input, env) => {
    const result = await run('timeout', ['-v', '-k', '5', `${seconds}`, bin, ...args], cwd, input, env)
    const killed = result.code === 137 && result.stderr.includes('timeout: sending signal KILL')
    if (result.code !== 124 && !killed) return result
    throw new Error(`${OUT_OF_TIME} (${seconds} s): ${bin.split('/').pop()} ${args.join(' ')}`.slice(0, 300))
  }
}

const stops = new Set<() => void>()

export function atSignal(stop: () => void): () => void {
  stops.add(stop)
  return () => {
    stops.delete(stop)
  }
}

function descendants(): number[] {
  const listed = spawnSync('ps', ['-A', '-o', 'pid=', '-o', 'ppid='], {encoding: 'utf8'})
  const children = new Map<number, number[]>()
  for (const line of (listed.stdout ?? '').split('\n')) {
    const [pid = 0, parent = 0] = line.trim().split(/\s+/).map(Number)
    if (pid > 0 && pid !== listed.pid) children.set(parent, [...(children.get(parent) ?? []), pid])
  }
  const found = [process.pid]
  for (const one of found) found.push(...(children.get(one) ?? []))
  return found.slice(1)
}

function send(pid: number, signal: NodeJS.Signals): boolean {
  try {
    return process.kill(pid, signal)
  } catch {
    return false
  }
}

function killStarted(): void {
  const seen = new Set<number>()
  for (let round = 0; round < ROUNDS; round += 1) {
    const fresh = descendants().filter((pid) => !seen.has(pid))
    if (fresh.length === 0) break
    for (const pid of fresh) {
      seen.add(pid)
      send(pid, 'SIGSTOP')
    }
  }
  for (const pid of seen) send(pid, 'SIGKILL')
}

export function endOnSignals(last: (signal: string) => void): void {
  for (const signal of SIGNALS)
    process.on(signal, () => {
      for (const stop of stops) stop()
      killStarted()
      last(signal)
      process.exit()
    })
}
