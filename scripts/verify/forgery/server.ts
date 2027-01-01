import {spawn, type ChildProcess} from 'node:child_process'
import {rmSync} from 'node:fs'
import {createServer, type Server} from 'node:http'
import {createServer as createSocket} from 'node:net'
import {join} from 'node:path'
import {parse, runner, text, type Json, type Result} from '../version-skew-lib.ts'

export const WAIT_MILLIS = 60_000

export async function succeeded(running: Promise<Result>, what: string): Promise<Result> {
  const result = await running
  if (result.code !== 0) {
    throw new Error(`setup: ${what} answered ${result.code}: ${result.stdout}${result.stderr}`.trim())
  }
  return result
}

export async function freePort(): Promise<number> {
  const socket = createSocket()
  const port = await new Promise<number>((resolve) =>
    socket.listen(0, '127.0.0.1', () => {
      const address = socket.address()
      resolve(typeof address === 'object' && address ? address.port : 0)
    }),
  )
  await new Promise((resolve) => socket.close(resolve))
  return port
}

function bucket(held: Map<string, Buffer>): Server {
  return createServer((request, response) => {
    const key = (request.url ?? '').split('?')[0] ?? ''
    const chunks: Buffer[] = []
    request.on('data', (chunk: Buffer) => chunks.push(chunk))
    request.on('end', () => {
      if (request.method === 'PUT') {
        if (held.has(key) && request.headers['if-none-match'] === '*') return response.writeHead(412).end()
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

async function listen(server: Server): Promise<number> {
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', () => resolve()))
  const address = server.address()
  return typeof address === 'object' && address ? address.port : 0
}

export type Answer = {status: number; body: Json}

export type Hosted = {
  url: string
  provision: (project: string) => Promise<string>
  call: (method: string, path: string, options?: {token?: string; body?: unknown; bytes?: Buffer}) => Promise<Answer>
  signIn: (principal: string) => Promise<string>
  sql: (query: string) => Promise<string>
  held: (project: string, name: string) => boolean
  keep: (project: string, name: string, bytes: Buffer) => Promise<void>
  forget: (project: string, name: string) => Promise<void>
  stop: () => Promise<void>
}

async function healthy(url: string, child: ChildProcess): Promise<boolean> {
  for (let attempt = 0; attempt < 600; attempt += 1) {
    if (child.exitCode !== null) return false
    const reached = await fetch(`${url}/healthz`).then(
      (answer) => answer.ok,
      () => false,
    )
    if (reached) return true
    await new Promise((resolve) => setTimeout(resolve, 100))
  }
  return false
}

export async function startHosted(scratch: string, api: string): Promise<Hosted> {
  const execute = runner(scratch)
  const program = (bin: string, args: string[], env: Record<string, string> = {}) =>
    succeeded(execute(bin, args, scratch, '', env), `${bin} ${args.join(' ')}`)
  const data = join(scratch, 'pg')
  const held = new Map<string, Buffer>()
  const s3 = bucket(held)
  let child: ChildProcess | undefined
  let started = false
  const stop = async (): Promise<void> => {
    if (child && child.exitCode === null) {
      const gone = new Promise((resolve) => child?.once('close', resolve))
      child.kill('SIGKILL')
      await gone
    }
    s3.closeAllConnections()
    s3.close()
    if (started) await execute('pg_ctl', ['-D', data, '-m', 'immediate', '-w', 'stop'], scratch)
    started = false
    rmSync(data, {recursive: true, force: true})
  }
  for (const signal of ['SIGINT', 'SIGTERM']) {
    process.once(signal, () => void stop().finally(() => process.exit(3)))
  }
  try {
    const port = await freePort()
    await program('initdb', ['-D', data, '-U', 'napl', '--auth=trust', '--no-sync', '-E', 'UTF8', '--locale=C'])
    const pgOptions = `-p ${port} -c listen_addresses=127.0.0.1 -c unix_socket_directories= -c fsync=off`
    started = true
    await program('pg_ctl', ['-D', data, '-w', '-l', join(scratch, 'pg.log'), '-o', pgOptions, 'start'])
    await program('createdb', ['-h', '127.0.0.1', '-p', `${port}`, '-U', 'napl', 'napl_sync'])
    const admin = `postgres://napl@127.0.0.1:${port}/napl_sync`
    const env = {
      SYNC_CAS_DATABASE_URL: `postgres://napl_sync_service:svc-password@127.0.0.1:${port}/napl_sync`,
      SYNC_CAS_ADMIN_DATABASE_URL: admin,
      SYNC_CAS_S3_ENDPOINT: `http://127.0.0.1:${await listen(s3)}`,
      SYNC_CAS_S3_BUCKET: 'napl-objects',
      SYNC_CAS_S3_ACCESS_KEY: 'rig',
      SYNC_CAS_S3_SECRET_KEY: 'rig-secret',
    }
    const operator = async (args: string[]): Promise<string> => (await program(api, args, env)).stdout.trim()
    await operator(['migrate'])
    const served = await freePort()
    const url = `http://127.0.0.1:${served}`
    const own = {PATH: process.env['PATH'] ?? '/usr/bin:/bin', LC_ALL: 'C', HOME: scratch, XDG_DATA_HOME: scratch}
    child = spawn(api, ['serve', '--listen', `127.0.0.1:${served}`], {env: {...own, ...env}, stdio: 'ignore'})
    child.on('error', () => undefined)
    if (!(await healthy(url, child))) throw new Error('setup: napl-sync-api did not answer on /healthz')
    const call: Hosted['call'] = async (method, route, options = {}) => {
      const headers = new Headers()
      if (options.token) headers.set('authorization', `Bearer ${options.token}`)
      let body: Buffer | string | undefined = options.bytes
      if (options.bytes) headers.set('content-type', 'application/octet-stream')
      if (options.body !== undefined) {
        headers.set('content-type', 'application/json')
        body = JSON.stringify(options.body)
      }
      const request: RequestInit = {method, headers, signal: AbortSignal.timeout(WAIT_MILLIS)}
      if (body !== undefined) request.body = body
      const answer = await fetch(`${url}${route}`, request)
      return {status: answer.status, body: parse(await answer.text())}
    }
    const signIn = async (principal: string): Promise<string> => {
      const device = await call('POST', '/v1/auth/device', {body: {client: 'napl-sync'}})
      await operator(['approve', text(device.body['userCode']), '--principal', principal])
      const token = await call('POST', '/v1/auth/token', {body: {deviceCode: text(device.body['deviceCode'])}})
      if (token.status !== 200) throw new Error(`setup: no sign-in for ${principal}: ${JSON.stringify(token.body)}`)
      return text(token.body['accessToken'])
    }
    const sql = async (query: string): Promise<string> =>
      (await program('psql', ['-X', '-A', '-t', '-q', '-d', admin, '-c', query])).stdout.trim()
    const key = (project: string, name: string): string => `/${env.SYNC_CAS_S3_BUCKET}/objects/${project}/${name}`
    const has = (project: string, name: string): boolean => held.has(key(project, name))
    const keep = async (project: string, name: string, bytes: Buffer): Promise<void> => {
      held.set(key(project, name), bytes)
      const kind = bytes.subarray(0, bytes.indexOf('\n')).toString().split(' ')[1] ?? ''
      const columns = 'org, project, hash, kind, size, uploaded_by'
      const figures = `'${project}', '${project}', '${name}', '${kind}', ${bytes.length}, 'stand-in'`
      await sql(`insert into objects (${columns}) values (${figures}) on conflict do nothing`)
    }
    const forget = async (project: string, name: string): Promise<void> => {
      held.delete(key(project, name))
      await sql(`delete from objects where project = '${project}' and hash = '${name}'`)
    }
    const provision = (project: string): Promise<string> =>
      operator(['provision', '--project', project, '--org', project, '--owner', 'owner'])
    return {url, provision, call, signIn, sql, held: has, keep, forget, stop}
  } catch (error) {
    await stop()
    throw error
  }
}
