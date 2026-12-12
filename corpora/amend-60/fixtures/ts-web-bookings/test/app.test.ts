import assert from 'node:assert/strict'
import {createServer, type Server} from 'node:http'
import type {AddressInfo} from 'node:net'
import {after, before, test} from 'node:test'
import {createApp} from '../src/app.ts'
import {createBook} from '../src/slots.ts'

let server: Server
let base = ''

before(async () => {
  server = createServer(createApp(createBook(), () => '2026-03-02'))
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
  const address: AddressInfo | string | null = server.address()
  if (address === null || typeof address === 'string') {
    throw new Error('no port')
  }
  base = `http://127.0.0.1:${address.port}`
})

after(async () => {
  await new Promise<void>((resolve) => server.close(() => resolve()))
})

const post = (body: unknown) => fetch(`${base}/api/bookings`, {method: 'POST', body: JSON.stringify(body)})

test('a booking is created, listed and blocks an overlap', async () => {
  const slot = {room: 'borealis', date: '2026-03-02', start: '14:00', end: '15:00', owner: 'lee'}
  assert.equal((await post(slot)).status, 201)
  assert.equal((await post({...slot, start: '14:30', end: '15:30'})).status, 409)
  const listed: unknown = await (await fetch(`${base}/api/rooms/borealis/bookings?date=2026-03-02`)).json()
  assert.ok(Array.isArray(listed))
  assert.equal(listed.length, 1)
})

test('unknown rooms are 404 and the grid renders', async () => {
  assert.equal((await post({room: 'nova', date: '2026-03-02', start: '09:00', end: '10:00', owner: 'x'})).status, 404)
  const page = await fetch(`${base}/`)
  assert.match(await page.text(), /Rooms on 2026-03-02/)
})
