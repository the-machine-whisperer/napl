import {spawn, type ChildProcess} from 'node:child_process'
import {createServer, type Server} from 'node:http'
import {createServer as createSocket} from 'node:net'
import {join} from 'node:path'
import {must, put, type Run} from './version-skew-lib.ts'

export type Seen = {agent: string; headers: string[]}
export type Hosted = {push: string; pushed: boolean; misses: string[]; clientHeaders: string[]}

function listen(server: Server): Promise<number> {
  return new Promise((resolve) =>
    server.listen(0, '127.0.0.1', () => {
      const address = server.address()
      resolve(typeof address === 'object' && address ? address.port : 0)
    }),
  )
}

async function freePort(): Promise<number> {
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

function relay(target: number, seen: Seen[]): Server {
  return createServer(async (request, response) => {
    seen.push({agent: request.headers['user-agent'] ?? '', headers: Object.keys(request.headers)})
    const chunks: Buffer[] = []
    for await (const chunk of request) if (Buffer.isBuffer(chunk)) chunks.push(chunk)
    const headers = new Headers()
    for (const name of ['authorization', 'content-type']) {
      const value = request.headers[name]
      if (typeof value === 'string') headers.set(name, value)
    }
    const body = chunks.length > 0 ? Buffer.concat(chunks) : undefined
    const answer = await fetch(`http://127.0.0.1:${target}${request.url ?? '/'}`, {
      method: request.method ?? 'GET',
      headers,
      body,
    })
    response.writeHead(answer.status, {'content-type': answer.headers.get('content-type') ?? 'application/json'})
    response.end(Buffer.from(await answer.arrayBuffer()))
  })
}

async function answers(url: string): Promise<boolean> {
  for (let attempt = 0; attempt < 300; attempt += 1) {
    const reached = await fetch(url).then(
      () => true,
      () => false,
    )
    if (reached) return true
    await new Promise((resolve) => setTimeout(resolve, 100))
  }
  return false
}

export async function hosted(run: Run, scratch: string, workspace: string, sync: string, api: string): Promise<Hosted> {
  const data = join(scratch, 'pg')
  const port = await freePort()
  const s3 = objectStore()
  const seen: Seen[] = []
  let child: ChildProcess | undefined
  let proxy: Server | undefined
  try {
    await must(run, 'initdb', ['-D', data, '-U', 'napl', '--auth=trust', '--no-sync'], scratch)
    const options = `-p ${port} -h 127.0.0.1 -c unix_socket_directories= -c fsync=off`
    const started = await run(
      'pg_ctl',
      ['-D', data, '-w', '-l', join(scratch, 'pg.log'), '-o', options, 'start'],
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
    const token = await operator(['provision', '--project', 'rig', '--org', 'rig'])
    const served = await freePort()
    child = spawn(api, ['serve', '--listen', `127.0.0.1:${served}`], {env: {...process.env, ...env}, stdio: 'ignore'})
    if (!(await answers(`http://127.0.0.1:${served}/healthz`))) throw new Error('setup: the server never answered')
    proxy = relay(served, seen)
    const server = `http://127.0.0.1:${await listen(proxy)}`
    put(workspace, '.napl/remote.json', `${JSON.stringify({v: 1, server, project: 'rig'})}\n`)
    const client = {NAPL_SYNC_TOKEN: token, NAPL_SYNC_SERVER: server, NAPL_SYNC_CREDENTIALS: 'file'}
    const push = await run(sync, ['push'], workspace, '', client)
    const age = (days: number) => new Date(Date.now() - days * 86_400_000).toISOString().slice(0, 10)
    const ask = async (days: number) => {
      const answer = await fetch(`http://127.0.0.1:${served}/v1/p/rig/refs`, {
        headers: {authorization: `Bearer ${token}`, 'user-agent': `napl-sync/0.0.1 (released ${age(days)})`},
      })
      return {
        status: answer.status,
        notice: [...answer.headers.keys()].filter((name) => /deprecat|sunset|warning/i.test(name)),
      }
    }
    const recent = await ask(170)
    const old = await ask(200)
    const misses: string[] = []
    if (push.code !== 0)
      misses.push(
        `push of a migrated branch with v4 and v5 objects answered ${push.code}: napl-sync push: ${push.stdout.slice(0, 200)}`,
      )
    if (recent.status !== 200) misses.push(`the 170-day client was answered ${recent.status}`)
    if (old.notice.length === 0) {
      misses.push(
        `the 200-day client gets no deprecation response: curl -sD- -H 'authorization: Bearer <token>' -H 'user-agent: napl-sync/0.0.1 (released ${age(200)})' <server>/v1/p/<project>/refs answers ${old.status} with no Deprecation or Sunset header, and napl-sync sends no release date or version header`,
      )
    }
    const clientHeaders = [...new Set(seen.flatMap((request) => request.headers))].toSorted()
    return {push: `${push.code} ${String(push.body['outcome'] ?? '')}`, pushed: seen.length > 0, misses, clientHeaders}
  } finally {
    child?.kill('SIGKILL')
    proxy?.close()
    s3.close()
    await run('pg_ctl', ['-D', data, '-m', 'immediate', 'stop'], scratch)
  }
}
