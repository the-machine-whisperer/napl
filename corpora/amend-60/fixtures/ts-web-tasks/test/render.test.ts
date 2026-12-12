import assert from 'node:assert/strict'
import {test} from 'node:test'
import {escapeHtml, renderPage} from '../src/render.ts'

test('escapeHtml escapes markup characters', () => {
  assert.equal(escapeHtml('<b>"x" & \'y\'</b>'), '&lt;b&gt;&quot;x&quot; &amp; &#39;y&#39;&lt;/b&gt;')
})

test('renderPage shows the open count and escaped titles', () => {
  const html = renderPage([
    {id: 1, title: '<script>', done: false, createdAt: '2026-01-05T09:00:00.000Z'},
    {id: 2, title: 'done one', done: true, createdAt: '2026-01-05T09:00:00.000Z'},
  ])
  assert.match(html, /1 open/)
  assert.match(html, /&lt;script&gt;/)
  assert.doesNotMatch(html, /<script>/)
})

test('renderPage shows an empty state', () => {
  assert.match(renderPage([]), /No tasks yet/)
})
