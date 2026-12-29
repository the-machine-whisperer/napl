import {execFile, spawn, type ChildProcess} from 'node:child_process'
import {accessSync, constants, mkdirSync, openSync, readFileSync} from 'node:fs'
import {createServer, type IncomingMessage, type Server} from 'node:http'
import {createServer as createListener} from 'node:net'
import {delimiter, join} from 'node:path'
import process from 'node:process'
import {promisify} from 'node:util'

const run = promisify(execFile)

const SEED_TIMEOUT = 600_000
const COMMAND_TIMEOUT = 60_000

export type Tools = {initdb: string; pgCtl: string; createdb: string; cargo: string}

export type Stack = {
  base: string
  elsewhere: string
  operator: (args: string[]) => Promise<string>
  seed: (repo: string) => Promise<void>
  stop: () => Promise<void>
}

export const executable = (path: string): boolean => {
  try {
    accessSync(path, constants.X_OK)
    return true
  } catch {
    return false
  }
}

const onPath = (name: string): string | null =>
  (process.env.PATH ?? '')
    .split(delimiter)
    .map((directory) => join(directory, name))
    .find(executable) ?? null

const postgresDirectory = async (): Promise<string | null> => {
  const config = onPath('pg_config')
  if (config === null) return null
  const {stdout} = await run(config, ['--bindir'])
  return stdout.trim()
}

const locate = (name: string, directory: string): string | null =>
  onPath(name) ?? [join(directory, name)].find(executable) ?? null

export const findTools = async (): Promise<Tools | {missing: string}> => {
  const directory = (await postgresDirectory()) ?? ''
  const found = [
    ['initdb', locate('initdb', directory)],
    ['pg_ctl', locate('pg_ctl', directory)],
    ['createdb', locate('createdb', directory)],
    ['cargo', onPath('cargo')],
  ]
  const missing = found.find(([, path]) => path === null)
  if (missing !== undefined) return {missing: String(missing[0])}
  const [initdb = '', pgCtl = '', createdb = '', cargo = ''] = found.map(([, path]) => String(path))
  return {initdb, pgCtl, createdb, cargo}
}

const freePort = (): Promise<number> =>
  new Promise((resolve, reject) => {
    const listener = createListener()
    listener.once('error', reject)
    listener.listen(0, '127.0.0.1', () => {
      const address = listener.address()
      listener.close(() => {
        if (address === null || typeof address === 'string') reject(new Error('no port'))
        else resolve(address.port)
      })
    })
  })

const listen = (server: Server): Promise<number> =>
  new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', () => {
      const address = server.address()
      if (address === null || typeof address === 'string') reject(new Error('no port'))
      else resolve(address.port)
    })
  })

const elsewherePage = (target: string): string =>
  `<!doctype html><title>Elsewhere</title><form method="post" action="${target.replaceAll('"', '&quot;')}"><button>Send</button></form>`

type Reply = {status: number; body?: Buffer | string}

const put = (objects: Map<string, Buffer>, key: string, sent: Buffer, once: boolean): Reply => {
  if (once && objects.has(key)) return {status: 412}
  objects.set(key, sent)
  return {status: 200}
}

const got = (body: Buffer | undefined): Reply => (body === undefined ? {status: 404} : {status: 200, body})

const stored = (objects: Map<string, Buffer>, request: IncomingMessage, key: string, sent: Buffer): Reply => {
  if (request.method === 'PUT') return put(objects, key, sent, request.headers['if-none-match'] === '*')
  if (request.method !== 'DELETE') return got(objects.get(key))
  objects.delete(key)
  return {status: 204}
}

const standIn = (): Server => {
  const objects = new Map<string, Buffer>()
  return createServer((request, response) => {
    const url = new URL(request.url ?? '/', 'http://127.0.0.1')
    if (url.pathname === '/elsewhere') {
      response.writeHead(200, {'content-type': 'text/html'}).end(elsewherePage(url.searchParams.get('to') ?? ''))
      return
    }
    const chunks: Buffer[] = []
    request.on('data', (chunk: Buffer) => chunks.push(chunk))
    request.on('end', () => {
      const reply = stored(objects, request, url.pathname, Buffer.concat(chunks))
      response.writeHead(reply.status).end(reply.body)
    })
  })
}

const answers = async (url: string): Promise<boolean> => {
  try {
    return (await fetch(url)).ok
  } catch {
    return false
  }
}

const untilUp = async (base: string, child: ChildProcess, log: string): Promise<void> => {
  const deadline = Date.now() + COMMAND_TIMEOUT
  while (!(await answers(`${base}/healthz`))) {
    if (child.exitCode !== null || Date.now() > deadline) {
      throw new Error(`the server did not start: ${readFileSync(log, 'utf8').slice(-600)}`)
    }
    await new Promise((resolve) => setTimeout(resolve, 100))
  }
}

export const startStack = async (server: string, tools: Tools, scratch: string): Promise<Stack> => {
  const data = join(scratch, 'pg')
  const temporary = join(scratch, 'tmp')
  mkdirSync(temporary)
  const undo: (() => Promise<unknown>)[] = []
  const stop = async (): Promise<void> => {
    for (const step of undo.splice(0).toReversed()) await step().catch(() => undefined)
  }
  try {
    const databasePort = await freePort()
    await run(tools.initdb, ['-D', data, '-U', 'napl', '--auth=trust', '-E', 'UTF8', '--locale=C', '--no-sync'], {
      timeout: COMMAND_TIMEOUT,
    })
    const settings = `-p ${databasePort} -c listen_addresses=127.0.0.1 -c unix_socket_directories='' -c fsync=off`
    await new Promise<void>((resolve, reject) => {
      const started = spawn(tools.pgCtl, ['-D', data, '-l', join(scratch, 'pg.log'), '-w', '-o', settings, 'start'], {
        stdio: 'ignore',
      })
      started.once('error', reject)
      started.once('exit', (code) => (code === 0 ? resolve() : reject(new Error('PostgreSQL did not start'))))
    })
    undo.push(() => run(tools.pgCtl, ['-D', data, '-m', 'immediate', '-w', 'stop'], {timeout: COMMAND_TIMEOUT}))
    await run(tools.createdb, ['-h', '127.0.0.1', '-p', String(databasePort), '-U', 'napl', 'napl_sync'], {
      timeout: COMMAND_TIMEOUT,
    })

    const bucket = standIn()
    const bucketPort = await listen(bucket)
    undo.push(async () => {
      bucket.closeAllConnections()
      bucket.close()
    })

    const environment = {
      ...process.env,
      TMPDIR: temporary,
      SYNC_CAS_DATABASE_URL: `postgres://napl@127.0.0.1:${databasePort}/napl_sync`,
      SYNC_CAS_S3_ENDPOINT: `http://127.0.0.1:${bucketPort}`,
      SYNC_CAS_S3_BUCKET: 'objects',
      SYNC_CAS_S3_ACCESS_KEY: 'stand-in',
      SYNC_CAS_S3_SECRET_KEY: 'stand-in',
    }
    const operator = async (args: string[]): Promise<string> => {
      const {stdout} = await run(server, args, {env: environment, timeout: COMMAND_TIMEOUT})
      return stdout.trim()
    }
    await operator(['migrate'])

    const port = await freePort()
    const base = `http://127.0.0.1:${port}`
    const log = join(scratch, 'server.log')
    const output = openSync(log, 'w')
    const child = spawn(server, ['serve', '--listen', `127.0.0.1:${port}`, '--q-timeout', '60'], {
      env: environment,
      stdio: ['ignore', output, output],
    })
    undo.push(
      () =>
        new Promise<void>((resolve) => {
          if (child.exitCode !== null || child.signalCode !== null) resolve()
          else child.once('exit', () => resolve())
          child.kill('SIGKILL')
        }),
    )
    await untilUp(base, child, log)

    const seed = async (repo: string): Promise<void> => {
      await run(
        tools.cargo,
        [
          'test',
          '--locked',
          '--offline',
          '--quiet',
          '-p',
          'napl-sync-api',
          '--features',
          'it',
          '--test',
          'a11y_seed',
          '--',
          '--ignored',
        ],
        {
          cwd: repo,
          env: {...environment, NAPL_SYNC_API_BIN: server, NAPL_A11Y_BASE: base},
          timeout: SEED_TIMEOUT,
          maxBuffer: 16 * 1024 * 1024,
        },
      )
    }
    return {base, elsewhere: `http://127.0.0.1:${bucketPort}/elsewhere`, operator, seed, stop}
  } catch (error) {
    await stop()
    throw error
  }
}
