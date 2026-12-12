import assert from 'node:assert/strict'
import {test} from 'node:test'
import {readInvoice, renderInvoice} from '../src/index.ts'

const json = JSON.stringify({
  number: 'INV-0007',
  customer: 'Contoso',
  currency: 'EUR',
  lines: [{description: 'Support', quantity: 2, unitPrice: '50.00', taxRate: 0.1}],
})

test('renderInvoice prints lines and totals', () => {
  const text = renderInvoice(readInvoice(json))
  assert.match(text, /^Invoice INV-0007/)
  assert.match(text, /Subtotal: 100.00 EUR/)
  assert.match(text, /Tax: 10.00 EUR/)
  assert.match(text, /Total: 110.00 EUR/)
})

test('renderInvoice refuses an invalid invoice', () => {
  const bad = readInvoice(JSON.stringify({number: 'X', customer: 'c', currency: 'EUR', lines: []}))
  assert.throws(() => renderInvoice(bad), /INV-0001/)
})
