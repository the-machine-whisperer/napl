import {spawn, type ChildProcess} from 'node:child_process'
import {createServer, type Server} from 'node:http'
import {createServer as createSocket} from 'node:net'
import {existsSync, readFileSync} from 'node:fs'
import {join} from 'node:path'
import {must, put, type Run} from './version-skew-lib.ts'

export type Seen = {agent: string; headers: string[]}
export type Hosted = {push: string; pushed: boolean; misses: string[]; clientHeaders: string[]}

const CLIENT_FORM = /^napl-sync\/\d+\.\d+\.\d+(; released=\d{4}-\d{2}-\d{2})?$/

const released = (days: number) => new Date(Date.now() - days * 86_400_000).toISOString().slice(0, 10)

const announced = (headers: Headers) =>
  /^@\d+$/.test(headers.get('deprecation') ?? '') && (headers.get('link') ?? '').includes('rel="deprecation"')

export function listen(server: Server): Promise<number> {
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

function relay(target: number, seen: Seen[], age: {days: number}, misses: string[]): Server {
  return createServer(async (request, response) => {
    seen.push({agent: request.headers['user-agent'] ?? '', headers: Object.keys(request.headers)})
    const chunks: Buffer[] = []
    for await (const chunk of request) if (Buffer.isBuffer(chunk)) chunks.push(chunk)
    const headers = new Headers()
    for (const name of ['authorization', 'content-type']) {
      const value = request.headers[name]
      if (typeof value === 'string') headers.set(name, value)
    }
    const client = request.headers['napl-client']
    if (typeof client !== 'string' || !CLIENT_FORM.test(client))
      misses.push(`napl-sync sent napl-client ${JSON.stringify(client)}`)
    else headers.set('napl-client', `${client.split(';')[0]}; released=${released(age.days)}`)
    const body = chunks.length > 0 ? Buffer.concat(chunks) : undefined
    const answer = await fetch(`http://127.0.0.1:${target}${request.url ?? '/'}`, {
      method: request.method ?? 'GET',
      headers,
      body,
    })
    const passed: Record<string, string> = {'content-type': answer.headers.get('content-type') ?? 'application/json'}
    for (const name of ['deprecation', 'link']) {
      const value = answer.headers.get(name)
      if (value) passed[name] = value
    }
    response.writeHead(answer.status, passed)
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
    const provision = (project: string) => operator(['provision', '--project', project, '--org', project])
    const tokens = {recent: await provision('rig'), old: await provision('rig-old')}
    const served = await freePort()
    child = spawn(api, ['serve', '--listen', `127.0.0.1:${served}`], {env: {...process.env, ...env}, stdio: 'ignore'})
    if (!(await answers(`http://127.0.0.1:${served}/healthz`))) throw new Error('setup: the server never answered')
    const misses: string[] = []
    const age = {days: 0}
    proxy = relay(served, seen, age, misses)
    const server = `http://127.0.0.1:${await listen(proxy)}`
    const notice = join(workspace, '.napl/sync-notice.json')
    const push = async (days: number, project: string, token: string) => {
      age.days = days
      put(workspace, '.napl/remote.json', `${JSON.stringify({v: 1, server, project})}\n`)
      const client = {NAPL_SYNC_TOKEN: token, NAPL_SYNC_SERVER: server, NAPL_SYNC_CREDENTIALS: 'file'}
      const result = await run(sync, ['push'], workspace, '', client)
      if (result.code !== 0 || result.body['outcome'] !== 'pushed')
        misses.push(
          `push of a migrated branch with v4 and v5 objects by the ${days}-day client answered ${result.code}: napl-sync push: ${result.stdout.slice(0, 200)}`,
        )
      return result
    }
    const recentPush = await push(170, 'rig', tokens.recent)
    if (recentPush.stderr.includes('support for this version') || existsSync(notice))
      misses.push('napl-sync gave the 170-day client a notice')
    const oldPush = await push(200, 'rig-old', tokens.old)
    if (!oldPush.stderr.includes('support for this version'))
      misses.push('napl-sync said nothing to the 200-day client')
    const kept = existsSync(notice) ? readFileSync(notice, 'utf8') : ''
    if (!kept.includes('"supportEnded"') || kept.includes(tokens.old) || kept.includes('?'))
      misses.push(`napl-sync kept this notice for the 200-day client: ${JSON.stringify(kept)}`)
    const ask = async (days: number) => {
      const answer = await fetch(`http://127.0.0.1:${served}/v1/p/rig/refs`, {
        headers: {
          authorization: `Bearer ${tokens.recent}`,
          'napl-client': `napl-sync/0.0.1; released=${released(days)}`,
        },
      })
      return {status: answer.status, noticed: answer.headers.has('deprecation'), announced: announced(answer.headers)}
    }
    const recent = await ask(170)
    const old = await ask(200)
    if (recent.status !== 200 || recent.noticed)
      misses.push(
        `the 170-day client was answered ${recent.status}${recent.noticed ? ' with a Deprecation header' : ''}`,
      )
    if (old.status !== 200 || !old.announced)
      misses.push(`the 200-day client was answered ${old.status} without the Deprecation and Link headers`)
    const clientHeaders = [...new Set(seen.flatMap((request) => request.headers))].toSorted()
    const said = (result: typeof recentPush) => `${result.code} ${String(result.body['outcome'] ?? '')}`
    return {
      push: `170 days: ${said(recentPush)}, 200 days: ${said(oldPush)}`,
      pushed: seen.length > 0,
      misses: [...new Set(misses)],
      clientHeaders,
    }
  } finally {
    child?.kill('SIGKILL')
    proxy?.close()
    s3.close()
    await run('pg_ctl', ['-D', data, '-m', 'immediate', 'stop'], scratch)
  }
}
