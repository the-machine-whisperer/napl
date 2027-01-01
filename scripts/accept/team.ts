import {spawn, spawnSync} from 'node:child_process'
import {cpSync, mkdirSync, readFileSync} from 'node:fs'
import {createServer, request as forward, type IncomingMessage, type Server} from 'node:http'
import {join} from 'node:path'
import {atSignal} from '../verify/migrate-processes.ts'
import {commitAll, must, parse, put, run, text, Undecided, type Env, type Rig} from './rig.ts'

function listen(server: Server): Promise<number> {
  return new Promise((resolve) =>
    server.listen(0, '127.0.0.1', () => {
      const address = server.address()
      resolve(typeof address === 'object' && address ? address.port : 0)
    }),
  )
}

async function freePort(): Promise<number> {
  const probe = createServer()
  const port = await listen(probe)
  await new Promise((resolve) => probe.close(resolve))
  return port
}

async function body(incoming: IncomingMessage): Promise<Buffer> {
  const chunks: Buffer[] = []
  for await (const chunk of incoming) if (Buffer.isBuffer(chunk)) chunks.push(chunk)
  return Buffer.concat(chunks)
}

async function database(work: string, env: Env) {
  const binary = (name: string) => {
    const path = process.env[name]
    if (!path) throw new Undecided('tool-absent:team', `team cells need ${name}`)
    return path
  }
  const sync = binary('NAPL_SYNC_BIN')
  const api = binary('NAPL_SYNC_API_BIN')
  const dir = join(work, 'hosted')
  mkdirSync(dir, {recursive: true})
  const data = join(dir, 'pg')
  const at = {cwd: dir, env}
  const listening = await freePort()
  const ran = await run('initdb', ['-D', data, '-U', 'napl', '--auth=trust', '--no-sync'], at)
  if (ran.code !== 0) throw new Undecided('tool-absent:postgresql', `initdb: ${ran.err}`)
  const options = `-p ${listening} -h 127.0.0.1 -c unix_socket_directories= -c fsync=off`
  const stopping = ['-D', data, '-w', '-m', 'immediate', 'stop']
  const release = atSignal(() => spawnSync('pg_ctl', stopping, {env, stdio: 'ignore'}))
  await must('pg_ctl', ['-D', data, '-w', '-l', join(dir, 'pg.log'), '-o', options, 'start'], at)
  const halt = async () => {
    await must('pg_ctl', stopping, at)
    release()
  }
  return {sync, api, dir, database: listening, halt}
}

export async function startTeam(work: string, env: Env) {
  const base = await database(work, env)
  try {
    return await hosted(env, base)
  } catch (error) {
    await base.halt()
    throw error
  }
}

async function hosted(env: Env, base: Awaited<ReturnType<typeof database>>) {
  const {sync, api, dir, halt} = base
  const at = {cwd: dir, env}
  const held = new Map<string, Buffer>()
  const sent: Buffer[] = []
  const store = createServer(async (incoming, response) => {
    const key = (incoming.url ?? '').split('?')[0] ?? ''
    const chunk = await body(incoming)
    sent.push(chunk)
    const found = held.get(key)
    if (incoming.method === 'PUT') {
      if (found) return response.writeHead(412).end()
      held.set(key, chunk)
      return response.writeHead(200).end()
    }
    if (incoming.method === 'DELETE') held.delete(key)
    if (incoming.method === 'DELETE') return response.writeHead(204).end()
    return found ? response.writeHead(200).end(found) : response.writeHead(404).end()
  })
  await must('createdb', ['-h', '127.0.0.1', '-p', `${base.database}`, '-U', 'napl', 'napl_sync'], at)
  const settings = {
    ...env,
    SYNC_CAS_DATABASE_URL: `postgres://napl_sync_service:svc-password@127.0.0.1:${base.database}/napl_sync`,
    SYNC_CAS_ADMIN_DATABASE_URL: `postgres://napl@127.0.0.1:${base.database}/napl_sync`,
    SYNC_CAS_S3_ENDPOINT: `http://127.0.0.1:${await listen(store)}`,
    SYNC_CAS_S3_BUCKET: 'napl-objects',
    SYNC_CAS_S3_ACCESS_KEY: 'rig',
    SYNC_CAS_S3_SECRET_KEY: 'rig-secret',
  }
  await must(api, ['migrate'], {cwd: dir, env: settings})
  const port = await freePort()
  const child = spawn(api, ['serve', '--listen', `127.0.0.1:${port}`], {env: settings, stdio: 'ignore'})
  const proxy = createServer(async (incoming, response) => {
    const chunk = await body(incoming)
    sent.push(chunk)
    const onward = forward(
      {host: '127.0.0.1', port, path: incoming.url, method: incoming.method, headers: incoming.headers},
      (answer) => {
        response.writeHead(answer.statusCode ?? 502, answer.headers)
        answer.pipe(response)
      },
    )
    onward.on('error', () => response.writeHead(502).end())
    onward.end(chunk)
  })
  const server = `http://127.0.0.1:${await listen(proxy)}`
  const stop = async () => {
    child.kill()
    proxy.close()
    store.close()
    await halt()
  }
  let up = false
  for (let attempt = 0; attempt < 300 && !up; attempt += 1) {
    up = await fetch(`http://127.0.0.1:${port}/healthz`).then(
      (answer) => answer.ok,
      () => false,
    )
    if (!up) await new Promise((resolve) => setTimeout(resolve, 100))
  }
  if (!up) {
    await stop()
    throw new Undecided('infra', 'the sync server never answered')
  }
  let projects = 0
  const joinProject = async (rig: Rig, teammate: string) => {
    projects += 1
    const project = `task-${projects}`
    const token = (
      await must(api, ['provision', '--project', project, '--org', project], {cwd: dir, env: settings})
    ).trim()
    put(join(rig.workspace, '.napl/remote.json'), `${JSON.stringify({v: 1, server, project})}\n`)
    const client = {...rig.env, NAPL_SYNC_TOKEN: token, NAPL_SYNC_SERVER: server, NAPL_SYNC_CREDENTIALS: 'file'}
    await commitAll(rig.workspace, rig.env, 'link')
    cpSync(rig.workspace, teammate, {recursive: true})
    return async (prompts: string[]): Promise<string[]> => {
      const pushed = await run(sync, ['push'], {cwd: rig.workspace, env: client})
      const outcome = text(parse(pushed.out)['outcome'])
      if (pushed.code !== 0 || !['pushed', 'up-to-date'].includes(outcome)) return [`push: ${pushed.out}${pushed.err}`]
      const head = readFileSync(join(rig.workspace, '.napl/store/HEAD'), 'utf8').trim()
      const pulled = await run(sync, ['pull'], {cwd: teammate, env: client})
      if (pulled.code !== 0) return [`teammate pull: ${pulled.out}${pulled.err}`]
      const got = await run(rig.napl, ['cat-file', head], {cwd: teammate, env: rig.env})
      const wrong = got.code === 0 ? [] : [`the teammate did not receive ${head}`]
      const bytes = Buffer.concat(sent)
      for (const prompt of prompts) if (bytes.includes(prompt)) wrong.push(`a raw prompt left the machine: ${prompt}`)
      return wrong
    }
  }
  return {join: joinProject, stop}
}

export type Team = Awaited<ReturnType<typeof startTeam>>
