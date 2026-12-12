import assert from 'node:assert/strict'
import {createServer, type Server} from 'node:http'
import type {AddressInfo} from 'node:net'
import {after, before, test} from 'node:test'
import {createHandler} from '../src/server.ts'
import {createStore} from '../src/tasks.ts'

let server: Server
let base = ''

before(async () => {
  server = createServer(createHandler(createStore()))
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

test('POST creates a task and GET lists it', async () => {
  const created = await fetch(`${base}/api/tasks`, {method: 'POST', body: JSON.stringify({title: ' buy milk '})})
  assert.equal(created.status, 201)
  const listed = await fetch(`${base}/api/tasks`)
  const tasks: unknown = await listed.json()
  assert.ok(Array.isArray(tasks))
  assert.equal(tasks.length, 1)
})

test('PATCH marks a task done and DELETE removes it', async () => {
  const patched = await fetch(`${base}/api/tasks/1`, {method: 'PATCH', body: JSON.stringify({done: true})})
  assert.equal(patched.status, 200)
  const done = await fetch(`${base}/api/tasks?filter=done`)
  const doneTasks: unknown = await done.json()
  assert.ok(Array.isArray(doneTasks))
  assert.equal(doneTasks.length, 1)
  assert.equal((await fetch(`${base}/api/tasks/1`, {method: 'DELETE'})).status, 200)
  assert.equal((await fetch(`${base}/api/tasks/1`, {method: 'DELETE'})).status, 404)
})

test('POST without a title is a 400 and the page renders', async () => {
  assert.equal((await fetch(`${base}/api/tasks`, {method: 'POST', body: '{}'})).status, 400)
  const page = await fetch(`${base}/`)
  assert.equal(page.status, 200)
  assert.match(await page.text(), /<h1>Tasks<\/h1>/)
})
