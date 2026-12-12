import assert from 'node:assert/strict'
import {mkdtempSync, rmSync, writeFileSync} from 'node:fs'
import {tmpdir} from 'node:os'
import {join} from 'node:path'
import {test} from 'node:test'
import {crashSchedule} from './campaign.ts'
import {CRASH_KINDS, type CrashKind} from './kinds.ts'
import {checkerCases} from './self-test.ts'
import {makeRng, percentile, readJsonl} from './util.ts'
import {makeEnvelope, parseEnvelope, verifiedBody} from './wire.ts'

for (const item of checkerCases()) {
  test(`checker: ${item.name}`, () => {
    const found = item.run()
    assert.equal(found === null ? null : found.invariant, item.expect)
  })
}

test('the generator is deterministic for a seed and differs across seeds', () => {
  const first = makeRng(7)
  const second = makeRng(7)
  const other = makeRng(8)
  const draw = (rng: ReturnType<typeof makeRng>): number[] => [rng.int(0, 1000), rng.int(0, 1000), rng.int(0, 1000)]
  assert.deepEqual(draw(first), draw(second))
  assert.notDeepEqual(draw(makeRng(7)), draw(other))
})

test('twenty cycles cover every crash kind and the quiet slot', () => {
  const schedule = crashSchedule([...CRASH_KINDS], 20, makeRng(1))
  const expected: CrashKind[] = [...CRASH_KINDS, 'none']
  for (const kind of expected) {
    assert.ok(schedule.includes(kind), `${kind} is scheduled`)
  }
  assert.equal(schedule.length, 20)
})

test('an object envelope round-trips and a flipped byte fails verification', () => {
  const made = makeEnvelope('snapshot', {tx: 'c0.1.2', ref: 'branches/main', parents: [], author: 'c0', note: 'x'})
  assert.deepEqual(parseEnvelope(made.text)?.body.parents, [])
  assert.notEqual(verifiedBody(made.name, made.text), null)
  assert.equal(verifiedBody(made.name, made.text.replace('c0.1.2', 'c0.1.3')), null)
  assert.equal(parseEnvelope('not an envelope'), null)
})

test('a torn last line of a log is left for the next read', () => {
  const dir = mkdtempSync(join(tmpdir(), 'sync-cas-'))
  try {
    const file = join(dir, 'log.jsonl')
    writeFileSync(file, '{"a":1}\n{"b":2}\n{"c":')
    const first = readJsonl(file)
    assert.equal(first.rows.length, 2)
    writeFileSync(file, '{"a":1}\n{"b":2}\n{"c":3}\n')
    const second = readJsonl(file, first.nextByte)
    assert.deepEqual(second.rows, [{c: 3}])
  } finally {
    rmSync(dir, {recursive: true, force: true})
  }
})

test('percentile picks the nearest rank and is empty-safe', () => {
  assert.equal(percentile([], 95), null)
  assert.equal(percentile([5, 1, 3, 2, 4], 50), 3)
  assert.equal(percentile([1, 2, 3, 4, 5, 6, 7, 8, 9, 10], 95), 10)
})
