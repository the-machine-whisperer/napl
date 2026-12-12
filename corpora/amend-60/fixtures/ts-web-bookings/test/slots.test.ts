import assert from 'node:assert/strict'
import {test} from 'node:test'
import {book, bookingsFor, createBook, formatTime, overlaps, parseTime} from '../src/slots.ts'

const request = (start: string, end: string) => ({
  room: 'atlas',
  date: '2026-03-02',
  start: parseTime(start) ?? -1,
  end: parseTime(end) ?? -1,
  owner: 'dana',
})

test('parseTime and formatTime round trip', () => {
  assert.equal(parseTime('09:30'), 570)
  assert.equal(parseTime('24:00'), null)
  assert.equal(formatTime(570), '09:30')
})

test('overlaps treats touching slots as free', () => {
  assert.equal(overlaps({start: 60, end: 120}, {start: 120, end: 180}), false)
  assert.equal(overlaps({start: 60, end: 121}, {start: 120, end: 180}), true)
})

test('book enforces hours, length and order', () => {
  const ledger = createBook()
  assert.deepEqual(book(ledger, request('07:30', '09:00')), {ok: false, error: 'outside-opening-hours'})
  assert.deepEqual(book(ledger, request('10:00', '09:00')), {ok: false, error: 'start-after-end'})
  assert.deepEqual(book(ledger, request('09:00', '13:30')), {ok: false, error: 'too-long'})
})

test('book refuses an overlapping slot in the same room', () => {
  const ledger = createBook()
  assert.equal(book(ledger, request('09:00', '10:00')).ok, true)
  assert.deepEqual(book(ledger, request('09:30', '10:30')), {ok: false, error: 'overlap'})
  assert.equal(book(ledger, {...request('09:30', '10:30'), room: 'cygnus'}).ok, true)
  assert.equal(bookingsFor(ledger, 'atlas', '2026-03-02').length, 1)
})
