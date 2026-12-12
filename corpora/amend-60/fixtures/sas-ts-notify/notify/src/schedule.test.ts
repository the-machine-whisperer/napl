import assert from 'node:assert/strict'
import {test} from 'node:test'
import {decide, inQuietHours} from './schedule.ts'

test('quiet hours wrap midnight', () => {
  assert.equal(inQuietHours(22 * 60), true)
  assert.equal(inQuietHours(3 * 60), true)
  assert.equal(inQuietHours(7 * 60), false)
})

test('a quiet-hours request is deferred to 07:00 unless urgent', () => {
  assert.deepEqual(decide({minute: 23 * 60, urgent: false}, 0), {deliver: true, atMinute: 420, deferred: true})
  assert.deepEqual(decide({minute: 23 * 60, urgent: true}, 0), {deliver: true, atMinute: 1380, deferred: false})
})

test('the daily limit drops the fourth non-urgent notification only', () => {
  assert.deepEqual(decide({minute: 600, urgent: false}, 3), {deliver: false, reason: 'daily-limit'})
  assert.equal(decide({minute: 600, urgent: true}, 3).deliver, true)
})
