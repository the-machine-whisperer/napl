import assert from 'node:assert/strict'
import {test} from 'node:test'
import {quote} from './pricing.ts'

test('small order pays shipping and VAT', () => {
  const result = quote({lines: [{sku: 'A', unitCents: 1250, quantity: 2}], promoCode: null, orderDate: '2026-04-01'})
  assert.deepEqual(result, {
    subtotalCents: 2500,
    discountCents: 0,
    shippingCents: 490,
    vatCents: 598,
    totalCents: 3588,
    promoError: null,
  })
})

test('volume discount and free shipping', () => {
  const result = quote({lines: [{sku: 'B', unitCents: 1000, quantity: 20}], promoCode: null, orderDate: '2026-04-01'})
  assert.equal(result.discountCents, 1000)
  assert.equal(result.shippingCents, 0)
  assert.equal(result.totalCents, 22800)
})

test('expired promo is reported but does not fail the quote', () => {
  const result = quote({
    lines: [{sku: 'C', unitCents: 500, quantity: 1}],
    promoCode: 'spring10',
    orderDate: '2026-07-01',
  })
  assert.equal(result.promoError, 'expired-code')
  assert.equal(result.discountCents, 0)
})

test('empty order is free', () => {
  assert.equal(quote({lines: [], promoCode: null, orderDate: '2026-04-01'}).totalCents, 0)
})
