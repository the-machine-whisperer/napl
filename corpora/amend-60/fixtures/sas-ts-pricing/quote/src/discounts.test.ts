import assert from 'node:assert/strict'
import {test} from 'node:test'
import {lineBasisPoints, lookupPromo, volumeBasisPoints} from './discounts.ts'

test('volume tiers', () => {
  assert.equal(volumeBasisPoints(9), 0)
  assert.equal(volumeBasisPoints(10), 500)
  assert.equal(volumeBasisPoints(50), 1000)
})

test('promo codes are case-insensitive and expire', () => {
  assert.deepEqual(lookupPromo(' spring10 ', '2026-05-31'), {ok: true, basisPoints: 1000})
  assert.deepEqual(lookupPromo('SPRING10', '2026-06-01'), {ok: false, error: 'expired-code'})
  assert.deepEqual(lookupPromo('FREE', '2026-01-01'), {ok: false, error: 'unknown-code'})
})

test('discounts never stack', () => {
  assert.equal(lineBasisPoints(60, 500), 1000)
  assert.equal(lineBasisPoints(5, 500), 500)
})
