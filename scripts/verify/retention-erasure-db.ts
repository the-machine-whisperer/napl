import {createServer} from 'node:net'
import {dirname, join} from 'node:path'
import {must, onPath, run} from './retention-erasure-lib.ts'

export type Database = {
  port: number
  provider: string
  sql: (statement: string) => Promise<string>
  stop: () => Promise<void>
}

export type Provider = {kind: 'tools'; initdb: string} | {kind: 'container'; docker: string} | {missing: string}

const IMAGE = 'postgres:17-alpine'
const OLDEST = 17
const NAME = 'napl'
const DATABASE = 'napl_sync'
const PSQL = ['-X', '-A', '-t', '-q', '-v', 'ON_ERROR_STOP=1', '-U', NAME, '-d', DATABASE]

const shellEnv = (): Record<string, string> => ({
  PATH: process.env['PATH'] ?? '/usr/bin:/bin',
  HOME: process.env['HOME'] ?? '/',
  LC_ALL: 'C',
})

export function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const socket = createServer()
    socket.once('error', reject)
    socket.listen(0, '127.0.0.1', () => {
      const address = socket.address()
      socket.close(() => resolve(typeof address === 'object' && address ? address.port : 0))
    })
  })
}

async function version(bin: string, cwd: string): Promise<number> {
  const ran = await run(bin, ['--version'], {cwd, env: shellEnv()})
  return Number(/(\d+)(\.\d+)?/.exec(ran.stdout)?.[1] ?? 0)
}

export async function provider(cwd: string): Promise<Provider> {
  const initdb = onPath('initdb')
  if (initdb !== null && (await version(initdb, cwd)) >= OLDEST) return {kind: 'tools', initdb}
  const docker = onPath('docker')
  if (docker !== null) {
    const image = await run(docker, ['image', 'inspect', IMAGE], {cwd, env: shellEnv()})
    if (image.code === 0) return {kind: 'container', docker}
  }
  return {missing: initdb === null ? 'initdb' : `postgresql-${OLDEST}`}
}

async function fromTools(initdb: string, scratch: string): Promise<Database> {
  const env = shellEnv()
  const bin = dirname(initdb)
  const data = join(scratch, 'pg')
  const port = await freePort()
  const options = {cwd: scratch, env}
  await must(initdb, ['-D', data, '-U', NAME, '--auth=trust', '-E', 'UTF8', '--locale=C', '--no-sync'], options)
  const settings = `-p ${port} -c listen_addresses=127.0.0.1 -c unix_socket_directories='' -c fsync=off`
  const control = join(bin, 'pg_ctl')
  const stop = async () => {
    await run(control, ['-D', data, '-m', 'immediate', '-w', 'stop'], options)
  }
  const started = await run(
    control,
    ['-D', data, '-w', '-l', join(scratch, 'pg.log'), '-o', settings, 'start'],
    options,
  )
  if (started.code !== 0) throw new Error(`setup: PostgreSQL did not start: ${started.stderr.slice(0, 300)}`)
  await must(join(bin, 'createdb'), ['-h', '127.0.0.1', '-p', `${port}`, '-U', NAME, DATABASE], options)
  const psql = join(bin, 'psql')
  return {
    port,
    provider: 'initdb and pg_ctl on PATH',
    sql: (statement) => must(psql, ['-h', '127.0.0.1', '-p', `${port}`, ...PSQL], {...options, input: statement}),
    stop,
  }
}

async function fromContainer(docker: string, scratch: string): Promise<Database> {
  const options = {cwd: scratch, env: shellEnv()}
  const name = `napl-v41-${process.pid}`
  const stop = async () => {
    await run(docker, ['rm', '-f', '-v', name], options)
  }
  try {
    await must(
      docker,
      [
        'run',
        '-d',
        '--pull',
        'never',
        '--name',
        name,
        '-e',
        `POSTGRES_USER=${NAME}`,
        '-e',
        'POSTGRES_HOST_AUTH_METHOD=trust',
        '-e',
        `POSTGRES_DB=${DATABASE}`,
        '-p',
        '127.0.0.1::5432',
        IMAGE,
        '-c',
        'fsync=off',
      ],
      options,
    )
    const mapped = await must(docker, ['port', name, '5432/tcp'], options)
    const port = Number(mapped.trim().split('\n')[0]?.split(':').pop())
    for (let attempt = 0; attempt < 150; attempt += 1) {
      const ready = await run(docker, ['exec', name, 'pg_isready', '-h', '127.0.0.1', '-U', NAME], options)
      if (ready.code === 0) break
      await new Promise((resolve) => setTimeout(resolve, 200))
    }
    return {
      port,
      provider: `a container of the local image ${IMAGE}`,
      sql: (statement) => must(docker, ['exec', '-i', name, 'psql', ...PSQL], {...options, input: statement}),
      stop,
    }
  } catch (error) {
    await stop()
    throw error
  }
}

export function database(found: Exclude<Provider, {missing: string}>, scratch: string): Promise<Database> {
  return found.kind === 'tools' ? fromTools(found.initdb, scratch) : fromContainer(found.docker, scratch)
}
