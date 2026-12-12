import assert from 'node:assert/strict'
import {test} from 'node:test'
import {add, format, money, multiply, parseAmount, sum} from '../src/index.ts'

test('parseAmount reads whole and fractional amounts', () => {
  assert.deepEqual(parseAmount('12.3', 'EUR'), {cents: 1230, currency: 'EUR'})
  assert.deepEqual(parseAmount('-0.05', 'EUR'), {cents: -5, currency: 'EUR'})
  assert.throws(() => parseAmount('1.234', 'EUR'))
})

test('add refuses mixed currencies', () => {
  assert.throws(() => add(money(1, 'EUR'), money(1, 'USD')), /currency mismatch/)
})

test('multiply rounds half away from zero on positives', () => {
  assert.equal(multiply(money(1005, 'EUR'), 0.1).cents, 101)
})

test('sum and format', () => {
  assert.equal(format(sum([money(150, 'EUR'), money(275, 'EUR')], 'EUR')), '4.25 EUR')
  assert.equal(format(money(-7, 'EUR')), '-0.07 EUR')
})
