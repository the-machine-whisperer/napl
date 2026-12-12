import {spawn, type ChildProcess, type StdioOptions} from 'node:child_process'
import {closeSync, openSync} from 'node:fs'
import type {CrashKind} from './kinds.ts'
import type {Proxy, RequestMeta} from './proxy.ts'
import {errorText, sleep, type Rng} from './util.ts'

export type ApiControl = {
  start: () => Promise<void>
  kill: () => Promise<void>
  stop: () => Promise<void>
  alive: () => boolean
}

export type ApiLaunch = {
  command: string
  args: string[]
  shell: boolean
  env: NodeJS.ProcessEnv
  logFile: string
  readyUrl: string
  readyTimeoutMs: number
}

async function answers(url: string): Promise<boolean> {
  try {
    const response = await fetch(url, {signal: AbortSignal.timeout(1500)})
    await response.text()
    return response.status < 500
  } catch {
    return false
  }
}

export async function waitForHttp(url: string, timeoutMs: number): Promise<boolean> {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    if (await answers(url)) return true
    await sleep(100)
  }
  return false
}

function signalGroup(child: ChildProcess): void {
  try {
    process.kill(-(child.pid ?? 0), 'SIGKILL')
  } catch {
    child.kill('SIGKILL')
  }
}

function launchProcess(launch: ApiLaunch): ChildProcess {
  const fd = openSync(launch.logFile, 'a')
  const stdio: StdioOptions = ['ignore', fd, fd]
  const options = {detached: true, stdio, env: launch.env}
  const spawned = launch.shell
    ? spawn('sh', ['-c', launch.command], options)
    : spawn(launch.command, launch.args, options)
  closeSync(fd)
  return spawned
}

export function makeApiControl(launch: ApiLaunch): ApiControl {
  let child: ChildProcess | null = null

  const alive = (): boolean => child !== null && child.exitCode === null && child.signalCode === null

  const kill = async (): Promise<void> => {
    const current = child
    if (current === null || !alive()) return
    const exited = new Promise<void>((resolve) => current.once('exit', () => resolve()))
    signalGroup(current)
    await exited
  }

  const start = async (): Promise<void> => {
    if (alive()) return
    child = launchProcess(launch)
    if (await waitForHttp(launch.readyUrl, launch.readyTimeoutMs)) return
    await kill()
    throw new Error(`the API did not answer ${launch.readyUrl} within ${launch.readyTimeoutMs} ms`)
  }

  return {start, kill, stop: kill, alive}
}

export type Fired = {kind: CrashKind; fired: boolean; midflight: boolean; error: string | null}

export type Injector = {onRequest: (meta: RequestMeta) => void; finish: () => Promise<Fired>}

export type InjectorContext = {
  rng: Rng
  clientIds: string[]
  clients: Map<string, ChildProcess>
  proxy: Proxy
  api: ApiControl | null
  restartDb: () => Promise<void>
  blackholeMs: number
}

const TRIGGER_RANGE: Record<CrashKind, [number, number]> = {
  none: [1, 3],
  client: [1, 3],
  api: [1, 3],
  postgres: [1, 2],
  blackhole: [2, 6],
}

const MATCHERS: Record<CrashKind, (meta: RequestMeta, victim: string) => boolean> = {
  none: () => false,
  client: (meta, victim) => meta.client === victim && (meta.kind === 'cas' || meta.kind === 'put'),
  api: (meta) => meta.kind === 'cas',
  postgres: (meta) => meta.kind === 'cas',
  blackhole: () => true,
}

function killVictim(ctx: InjectorContext, victim: string): void {
  const child = ctx.clients.get(victim)
  if (child !== undefined && child.exitCode === null && child.signalCode === null) child.kill('SIGKILL')
}

async function bounceApi(api: ApiControl | null): Promise<void> {
  if (api === null) throw new Error('the API crash needs an API control')
  await api.kill()
  await sleep(250)
  await api.start()
}

async function holdBlackhole(ctx: InjectorContext): Promise<void> {
  ctx.proxy.setBlackhole(ctx.blackholeMs)
  await sleep(ctx.blackholeMs)
}

function crashAction(kind: CrashKind, ctx: InjectorContext, victim: string): () => Promise<void> {
  const actions: Record<CrashKind, () => Promise<void>> = {
    none: async () => undefined,
    client: async () => killVictim(ctx, victim),
    api: () => bounceApi(ctx.api),
    postgres: () => ctx.restartDb(),
    blackhole: () => holdBlackhole(ctx),
  }
  return actions[kind]
}

export function makeInjector(kind: CrashKind, ctx: InjectorContext): Injector {
  const victim = ctx.clientIds.length > 0 ? ctx.rng.pick(ctx.clientIds) : ''
  const [low, high] = TRIGGER_RANGE[kind]
  const nth = ctx.rng.int(low, high)
  const jitter = ctx.rng.int(0, 15)
  const action = crashAction(kind, ctx, victim)
  const pending: Promise<void>[] = []
  const progress: {count: number; fired: boolean; midflight: boolean; error: string | null} = {
    count: 0,
    fired: false,
    midflight: false,
    error: null,
  }

  const run = async (): Promise<void> => {
    await sleep(jitter)
    await action()
  }

  const fire = (midflight: boolean): void => {
    if (progress.fired || kind === 'none') return
    progress.fired = true
    progress.midflight = midflight
    pending.push(
      run().catch((error: unknown) => {
        progress.error = errorText(error)
      }),
    )
  }

  const armed = (meta: RequestMeta): boolean => !progress.fired && MATCHERS[kind](meta, victim)

  const onRequest = (meta: RequestMeta): void => {
    if (!armed(meta)) return
    progress.count += 1
    if (progress.count === nth) fire(true)
  }

  const finish = async (): Promise<Fired> => {
    fire(false)
    await Promise.all(pending)
    return {kind, fired: progress.fired || kind === 'none', midflight: progress.midflight, error: progress.error}
  }

  return {onRequest, finish}
}
