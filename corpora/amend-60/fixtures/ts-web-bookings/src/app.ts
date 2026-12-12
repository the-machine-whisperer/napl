import type {IncomingMessage, ServerResponse} from 'node:http'
import {renderGrid} from './page.ts'
import {findRoom, rooms} from './rooms.ts'
import {book, bookingsFor, parseTime, type BookingBook} from './slots.ts'

const sendJson = (res: ServerResponse, status: number, body: unknown): void => {
  res.writeHead(status, {'content-type': 'application/json'})
  res.end(JSON.stringify(body))
}

const readJson = async (req: IncomingMessage): Promise<unknown> => {
  const chunks: Buffer[] = []
  for await (const chunk of req) {
    chunks.push(Buffer.from(chunk))
  }
  try {
    return JSON.parse(Buffer.concat(chunks).toString('utf8'))
  } catch {
    return null
  }
}

const isDate = (text: string): boolean => /^\d{4}-\d{2}-\d{2}$/.test(text)

const field = (body: unknown, key: string): string | null => {
  if (typeof body !== 'object' || body === null || !(key in body)) {
    return null
  }
  const value: unknown = Reflect.get(body, key)
  return typeof value === 'string' ? value : null
}

const createBooking = async (ledger: BookingBook, req: IncomingMessage, res: ServerResponse): Promise<void> => {
  const body = await readJson(req)
  const room = field(body, 'room')
  const date = field(body, 'date')
  const start = parseTime(field(body, 'start') ?? '')
  const end = parseTime(field(body, 'end') ?? '')
  const owner = field(body, 'owner')
  if (!room || !findRoom(room)) {
    sendJson(res, 404, {error: 'unknown-room'})
    return
  }
  if (!date || !isDate(date) || start === null || end === null || owner === null) {
    sendJson(res, 400, {error: 'bad-request'})
    return
  }
  const result = book(ledger, {room, date, start, end, owner})
  if (!result.ok) {
    sendJson(res, result.error === 'overlap' ? 409 : 400, {error: result.error})
    return
  }
  sendJson(res, 201, result.booking)
}

export const createApp =
  (ledger: BookingBook, today: () => string) =>
  async (req: IncomingMessage, res: ServerResponse): Promise<void> => {
    const url = new URL(req.url ?? '/', 'http://localhost')
    if (req.method === 'GET' && url.pathname === '/') {
      const date = today()
      res.writeHead(200, {'content-type': 'text/html; charset=utf-8'})
      res.end(renderGrid(date, rooms, (room) => bookingsFor(ledger, room, date)))
      return
    }
    if (req.method === 'GET' && url.pathname === '/api/rooms') {
      sendJson(res, 200, rooms)
      return
    }
    const match = /^\/api\/rooms\/([a-z]+)\/bookings$/.exec(url.pathname)
    if (req.method === 'GET' && match) {
      const date = url.searchParams.get('date') ?? today()
      if (!findRoom(match[1])) {
        sendJson(res, 404, {error: 'unknown-room'})
        return
      }
      sendJson(res, 200, bookingsFor(ledger, match[1], date))
      return
    }
    if (req.method === 'POST' && url.pathname === '/api/bookings') {
      await createBooking(ledger, req, res)
      return
    }
    sendJson(res, 404, {error: 'not-found'})
  }
