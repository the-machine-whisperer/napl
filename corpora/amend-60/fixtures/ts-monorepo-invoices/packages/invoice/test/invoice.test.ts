import assert from 'node:assert/strict'
import {test} from 'node:test'
import {money} from '@invoices/money'
import {totals, validate, type Invoice} from '../src/index.ts'

const invoice: Invoice = {
  number: 'INV-0042',
  customer: 'Northwind',
  currency: 'EUR',
  lines: [
    {description: 'Design', quantity: 3, unitPrice: money(12000, 'EUR'), taxRate: 0.2},
    {description: 'Hosting', quantity: 1, unitPrice: money(999, 'EUR'), taxRate: 0},
  ],
}

test('totals add net and per-line tax', () => {
  const result = totals(invoice)
  assert.equal(result.subtotal.cents, 36999)
  assert.equal(result.tax.cents, 7200)
  assert.equal(result.total.cents, 44199)
})

test('validate reports each problem', () => {
  const broken: Invoice = {
    ...invoice,
    number: '42',
    lines: [{description: 'x', quantity: 0, unitPrice: money(1, 'USD'), taxRate: 2}],
  }
  assert.deepEqual(validate(broken), [
    'number must look like INV-0001',
    'line 1: quantity must be a positive integer',
    'line 1: tax rate must be between 0 and 1',
    'line 1: currency must be EUR',
  ])
  assert.deepEqual(validate(invoice), [])
})
