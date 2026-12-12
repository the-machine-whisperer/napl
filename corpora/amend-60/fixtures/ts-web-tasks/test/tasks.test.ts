import assert from 'node:assert/strict'
import {test} from 'node:test'
import {addTask, createStore, listTasks, parseFilter, removeTask, setDone} from '../src/tasks.ts'

const now = new Date('2026-01-05T09:00:00Z')

test('addTask trims the title and assigns increasing ids', () => {
  const store = createStore()
  const first = addTask(store, '  write tests  ', now)
  const second = addTask(store, 'ship', now)
  assert.deepEqual(first, {ok: true, value: {id: 1, title: 'write tests', done: false, createdAt: now.toISOString()}})
  assert.equal(second.ok && second.value.id, 2)
})

test('addTask rejects an empty title', () => {
  assert.deepEqual(addTask(createStore(), '   ', now), {ok: false, error: 'title-required'})
})

test('setDone and listTasks filter by state', () => {
  const store = createStore()
  addTask(store, 'a', now)
  addTask(store, 'b', now)
  setDone(store, 2, true)
  assert.deepEqual(
    listTasks(store, 'open').map((task) => task.title),
    ['a'],
  )
  assert.deepEqual(
    listTasks(store, 'done').map((task) => task.title),
    ['b'],
  )
  assert.equal(listTasks(store, 'all').length, 2)
})

test('removeTask reports a missing id', () => {
  const store = createStore()
  addTask(store, 'a', now)
  assert.equal(removeTask(store, 1).ok, true)
  assert.deepEqual(removeTask(store, 1), {ok: false, error: 'not-found'})
})

test('parseFilter accepts the three filters and rejects others', () => {
  assert.equal(parseFilter(null), 'all')
  assert.equal(parseFilter('done'), 'done')
  assert.equal(parseFilter('late'), null)
})
