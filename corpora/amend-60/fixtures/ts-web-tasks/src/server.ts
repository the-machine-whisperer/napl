import type {IncomingMessage, ServerResponse} from 'node:http'
import {renderPage} from './render.ts'
import {addTask, listTasks, parseFilter, removeTask, setDone, type TaskStore} from './tasks.ts'

const readBody = async (req: IncomingMessage): Promise<unknown> => {
  const chunks: Buffer[] = []
  for await (const chunk of req) {
    chunks.push(Buffer.from(chunk))
  }
  const text = Buffer.concat(chunks).toString('utf8')
  if (text.length === 0) {
    return null
  }
  try {
    return JSON.parse(text)
  } catch {
    return undefined
  }
}

const sendJson = (res: ServerResponse, status: number, body: unknown): void => {
  res.writeHead(status, {'content-type': 'application/json'})
  res.end(JSON.stringify(body))
}

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value)

const statusFor = (error: string): number => (error === 'not-found' ? 404 : 400)

const handleItem = async (store: TaskStore, req: IncomingMessage, res: ServerResponse, id: number): Promise<void> => {
  if (req.method === 'DELETE') {
    const result = removeTask(store, id)
    sendJson(res, result.ok ? 200 : statusFor(result.error), result.ok ? result.value : {error: result.error})
    return
  }
  if (req.method === 'PATCH') {
    const body = await readBody(req)
    if (!isRecord(body) || typeof body.done !== 'boolean') {
      sendJson(res, 400, {error: 'done-required'})
      return
    }
    const result = setDone(store, id, body.done)
    sendJson(res, result.ok ? 200 : statusFor(result.error), result.ok ? result.value : {error: result.error})
    return
  }
  sendJson(res, 405, {error: 'method-not-allowed'})
}

const handleCollection = async (store: TaskStore, req: IncomingMessage, res: ServerResponse, url: URL) => {
  if (req.method === 'GET') {
    const filter = parseFilter(url.searchParams.get('filter'))
    if (!filter) {
      sendJson(res, 400, {error: 'bad-filter'})
      return
    }
    sendJson(res, 200, listTasks(store, filter))
    return
  }
  if (req.method === 'POST') {
    const body = await readBody(req)
    if (!isRecord(body) || typeof body.title !== 'string') {
      sendJson(res, 400, {error: 'title-required'})
      return
    }
    const result = addTask(store, body.title, new Date())
    sendJson(res, result.ok ? 201 : statusFor(result.error), result.ok ? result.value : {error: result.error})
    return
  }
  sendJson(res, 405, {error: 'method-not-allowed'})
}

export const createHandler = (store: TaskStore) => async (req: IncomingMessage, res: ServerResponse) => {
  const url = new URL(req.url ?? '/', 'http://localhost')
  if (url.pathname === '/' && req.method === 'GET') {
    res.writeHead(200, {'content-type': 'text/html; charset=utf-8'})
    res.end(renderPage(listTasks(store, 'all')))
    return
  }
  if (url.pathname === '/api/tasks') {
    await handleCollection(store, req, res, url)
    return
  }
  const match = /^\/api\/tasks\/(\d+)$/.exec(url.pathname)
  if (match) {
    await handleItem(store, req, res, Number(match[1]))
    return
  }
  sendJson(res, 404, {error: 'not-found'})
}
