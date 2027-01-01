import {spawn, spawnSync, type ChildProcess} from 'node:child_process'
import {createServer, type Server} from 'node:http'
import {join} from 'node:path'
import {atSignal} from './migrate-processes.ts'
import {freePort} from './retention-erasure-db.ts'
import {must, type Run} from './version-skew-lib.ts'

export type Hosted = {
  url: string
  provision: (project: string) => Promise<string>
  stop: () => Promise<void>
}

const IDLE_MILLISECONDS = 600_000

async function listen(server: Server): Promise<number> {
  return new Promise((resolve) =>
    server.listen(0, '127.0.0.1', () => {
      const address = server.address()
      resolve(typeof address === 'object' && address ? address.port : 0)
    }),
  )
}

function objectStore(): Server {
  const held = new Map<string, Buffer>()
  return createServer((request, response) => {
    const key = (request.url ?? '').split('?')[0] ?? ''
    const chunks: Buffer[] = []
    request.on('data', (chunk: Buffer) => chunks.push(chunk))
    request.on('end', () => {
      if (request.method === 'PUT') {
        if (held.has(key)) return response.writeHead(412).end()
        held.set(key, Buffer.concat(chunks))
        return response.writeHead(200).end()
      }
      if (request.method === 'DELETE') {
        held.delete(key)
        return response.writeHead(204).end()
      }
      const found = held.get(key)
      return found ? response.writeHead(200).end(found) : response.writeHead(404).end()
    })
  })
}

async function answers(url: string, child: ChildProcess): Promise<boolean> {
  for (let attempt = 0; attempt < 600 && child.exitCode === null; attempt += 1) {
    const reached = await fetch(url).then(
      () => true,
      () => false,
    )
    if (reached) return true
    await new Promise((resolve) => setTimeout(resolve, 100))
  }
  return false
}

export async function serve(run: Run, scratch: string, api: string): Promise<Hosted> {
  const data = join(scratch, 'pg')
  const port = await freePort()
  const s3 = objectStore()
  s3.keepAliveTimeout = IDLE_MILLISECONDS
  let child: ChildProcess | undefined
  const halt = ['-D', data, '-m', 'immediate', 'stop']
  const release = atSignal(() => spawnSync('pg_ctl', halt, {stdio: 'ignore'}))
  const stop = async () => {
    child?.kill('SIGKILL')
    s3.closeAllConnections()
    s3.close()
    await run('pg_ctl', halt, scratch)
    release()
  }
  try {
    await must(run, 'initdb', ['-D', data, '-U', 'napl', '--auth=trust', '--no-sync'], scratch)
    const options = `-p ${port} -h 127.0.0.1 -c unix_socket_directories= -c fsync=off`
    const started = await run(
      'pg_ctl',
      ['-D', data, '-w', '-t', '120', '-l', join(scratch, 'pg.log'), '-o', options, 'start'],
      scratch,
    )
    if (started.code !== 0) throw new Error(`setup: postgres did not start: ${started.stderr.slice(0, 300)}`)
    await must(run, 'createdb', ['-h', '127.0.0.1', '-p', `${port}`, '-U', 'napl', 'napl_sync'], scratch)
    const env = {
      SYNC_CAS_DATABASE_URL: `postgres://napl_sync_service:svc-password@127.0.0.1:${port}/napl_sync`,
      SYNC_CAS_ADMIN_DATABASE_URL: `postgres://napl@127.0.0.1:${port}/napl_sync`,
      SYNC_CAS_S3_ENDPOINT: `http://127.0.0.1:${await listen(s3)}`,
      SYNC_CAS_S3_BUCKET: 'napl-objects',
      SYNC_CAS_S3_ACCESS_KEY: 'rig',
      SYNC_CAS_S3_SECRET_KEY: 'rig-secret',
    }
    const operator = async (args: string[]): Promise<string> => {
      const result = await run(api, args, scratch, '', env)
      if (result.code !== 0)
        throw new Error(`setup: napl-sync-api ${args[0]} answered ${result.code}: ${result.stderr.slice(0, 300)}`)
      return result.stdout.trim()
    }
    await operator(['migrate'])
    const served = await freePort()
    child = spawn(api, ['serve', '--listen', `127.0.0.1:${served}`, '--q-timeout', '600'], {
      env: {
        PATH: process.env['PATH'] ?? '/usr/bin:/bin',
        HOME: join(scratch, 'home'),
        TMPDIR: join(scratch, 'tmp'),
        ...env,
      },
      stdio: 'ignore',
    })
    const url = `http://127.0.0.1:${served}`
    if (!(await answers(`${url}/healthz`, child))) throw new Error('setup: napl-sync-api never answered')
    const provision = (project: string) => operator(['provision', '--project', project, '--org', project])
    return {url, provision, stop}
  } catch (error) {
    await stop()
    throw error
  }
}
