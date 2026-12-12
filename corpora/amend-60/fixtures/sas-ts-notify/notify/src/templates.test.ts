import assert from 'node:assert/strict'
import {test} from 'node:test'
import {render} from './templates.ts'

test('email escapes values but not the template', () => {
  assert.deepEqual(render('<p>Hi {{name}}</p>', {name: 'A&B'}, 'email'), {ok: true, text: '<p>Hi A&amp;B</p>'})
})

test('sms inserts plain values and enforces the limit', () => {
  assert.deepEqual(render('Code {{code}}', {code: '<1>'}, 'sms'), {ok: true, text: 'Code <1>'})
  const long = render('{{body}}', {body: 'x'.repeat(161)}, 'sms')
  assert.deepEqual(long, {ok: false, error: 'too-long', detail: '161'})
})

test('a missing variable refuses the render', () => {
  assert.deepEqual(render('{{a}} {{b}}', {a: '1'}, 'sms'), {ok: false, error: 'missing-variable', detail: 'b'})
})
