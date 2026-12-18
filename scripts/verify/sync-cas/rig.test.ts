import assert from 'node:assert/strict'
import {mkdtempSync, rmSync, writeFileSync} from 'node:fs'
import {createServer} from 'node:http'
import {tmpdir} from 'node:os'
import {join} from 'node:path'
import {test} from 'node:test'
import {crashSchedule} from './campaign.ts'
import {CRASH_KINDS, type CrashKind} from './kinds.ts'
import {checkerCases, startFake} from './self-test.ts'
import {makeRng, needObject, needStringArray, parseJson, percentile, readJsonl} from './util.ts'
import {
  casRef,
  decisionDefect,
  makeEnvelope,
  missingObjects,
  parseEnvelope,
  putObject,
  readEvents,
  verifiedBody,
  type CasOutcome,
  type Endpoint,
} from './wire.ts'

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

type Seen = {method: string; url: string; body: string}

async function withServer(
  answer: (seen: Seen) => {status: number; body: unknown},
  run: (endpoint: Endpoint, seen: Seen[]) => Promise<void>,
): Promise<void> {
  const seen: Seen[] = []
  const server = createServer((request, response) => {
    const chunks: Buffer[] = []
    request.on('data', (chunk: Buffer) => chunks.push(chunk))
    request.on('end', () => {
      const entry = {method: request.method ?? '', url: request.url ?? '', body: Buffer.concat(chunks).toString('utf8')}
      seen.push(entry)
      const reply = answer(entry)
      response.writeHead(reply.status, {'content-type': 'application/json'})
      response.end(JSON.stringify(reply.body))
    })
  })
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
  const address = server.address()
  const port = typeof address === 'object' && address !== null ? address.port : 0
  try {
    await run({base: `http://127.0.0.1:${port}`, project: 'rig-p1', client: 'test', timeoutMs: 2000}, seen)
  } finally {
    await new Promise<void>((resolve) => server.close(() => resolve()))
  }
}

function eventAt(version: number): Record<string, unknown> {
  return {version, ref: 'branches/main', before: null, after: null, reset: false}
}

test('the events feed is read page by page with the I-09 query until more is false', async () => {
  const pages = new Map([
    ['0', {v: 1, events: [eventAt(1), eventAt(2)], last: 2, more: true}],
    ['2', {v: 1, events: [eventAt(3)], last: 3, more: false}],
  ])
  const answer = (seen: Seen): {status: number; body: unknown} => {
    const after = new URL(seen.url, 'http://x').searchParams.get('after') ?? ''
    return {status: 200, body: pages.get(after) ?? {error: 'unexpected'}}
  }
  await withServer(answer, async (endpoint, seen) => {
    const moves = await readEvents(endpoint)
    assert.deepEqual(moves.ok ? moves.value.map((move) => move.version) : null, [1, 2, 3])
    assert.deepEqual(
      seen.map((entry) => entry.url),
      ['/v1/p/rig-p1/events?after=0&wait=0&limit=1000', '/v1/p/rig-p1/events?after=2&wait=0&limit=1000'],
    )
  })
})

test('an events page without a boolean more is refused', async () => {
  await withServer(
    () => ({status: 200, body: {events: [], last: 0}}),
    async (endpoint) => {
      assert.equal((await readEvents(endpoint)).ok, false)
    },
  )
})

test('a cas names decisions only when it has some', async () => {
  await withServer(
    () => ({status: 200, body: {v: 1, ref: 'x', value: null, version: 1}}),
    async (endpoint, seen) => {
      const payload = {expected: null, next: 'a', closure: ['a']}
      await casRef(endpoint, 'branches/main', payload, 'r1')
      await casRef(endpoint, 'proposals/pr-1', {...payload, decisions: ['d']}, 'r2')
      const [branch, proposal] = seen.map((entry) => needObject(parseJson(entry.body), 'cas body'))
      assert.ok(branch !== undefined && proposal !== undefined)
      assert.equal(Object.hasOwn(branch, 'decisions'), false)
      assert.deepEqual(proposal['decisions'], ['d'])
      assert.equal(branch['v'], 1)
    },
  )
})

test('an events page whose v is not 1 is refused', async () => {
  await withServer(
    () => ({status: 200, body: {v: 2, events: [], last: 0, more: false}}),
    async (endpoint) => {
      assert.equal((await readEvents(endpoint)).ok, false)
    },
  )
})

test('objects:missing is asked in chunks of at most 10,000 names', async () => {
  const names = Array.from({length: 20001}, (_, index) => index.toString(16).padStart(64, '0'))
  const answer = (seen: Seen): {status: number; body: unknown} => {
    const asked = needObject(parseJson(seen.body), 'missing body')['names']
    return {status: 200, body: {v: 1, missing: Array.isArray(asked) ? asked.slice(0, 1) : []}}
  }
  await withServer(answer, async (endpoint, seen) => {
    const reply = await missingObjects(endpoint, names)
    assert.deepEqual(
      seen.map((entry) => needStringArray(needObject(parseJson(entry.body), 'missing body'), 'names').length),
      [10000, 10000, 1],
    )
    assert.equal(reply.ok ? reply.value.length : -1, 3)
  })
})

function decisionFor(proposal: string): {name: string; text: string} {
  const subject = {kind: 'proposal', id: proposal}
  return makeEnvelope('decision', {
    tx: 't',
    ref: 'proposals/pr-1',
    parents: [],
    author: 'c0',
    note: 'a',
    subject,
    outcome: 'approved',
  })
}

test('the decision rule needs an approving decision on proposals only', () => {
  const proposal = makeEnvelope('proposal', {tx: 't', ref: 'proposals/pr-1', parents: [], author: 'c0', note: 'p'})
  const decision = decisionFor(proposal.name)
  const other = decisionFor('f'.repeat(64))
  const stored = new Map([
    [decision.name, decision.text],
    [other.name, other.text],
  ])
  const check = (ref: string, names: string[]): string | null =>
    decisionDefect(ref, proposal.name, names, (name) => stored.get(name))
  assert.equal(check('proposals/pr-1', [decision.name]), null)
  assert.notEqual(check('proposals/pr-1', []), null)
  assert.notEqual(check('proposals/pr-1', [other.name]), null)
  assert.notEqual(check('proposals/pr-1', ['0'.repeat(64)]), null)
  assert.equal(check('branches/main', []), null)
})

test('the fake refuses a proposal cas that omits or empties decisions and an explicit empty list', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'sync-cas-fake-'))
  const fake = await startFake(dir, null)
  const endpoint: Endpoint = {base: fake.api, project: 'rig-p1', client: 'test', timeoutMs: 5000}
  try {
    const proposal = makeEnvelope('proposal', {tx: 't', ref: 'proposals/pr-1', parents: [], author: 'c0', note: 'p'})
    const decision = decisionFor(proposal.name)
    const snapshot = makeEnvelope('snapshot', {tx: 't', ref: 'branches/main', parents: [], author: 'c0', note: 's'})
    for (const item of [decision, proposal, snapshot]) {
      assert.equal((await putObject(endpoint, item.name, item.text, `r-${item.name.slice(0, 6)}`)).ok, true)
    }
    const move = (ref: string, next: string, decisions?: string[]): Promise<CasOutcome> => {
      const payload = {expected: null, next, closure: [next]}
      return casRef(endpoint, ref, decisions === undefined ? payload : {...payload, decisions}, `c-${ref}`)
    }
    assert.deepEqual(await move('proposals/pr-1', proposal.name), {kind: 'rejected', status: 422})
    assert.deepEqual(await move('proposals/pr-1', proposal.name, []), {kind: 'rejected', status: 400})
    assert.deepEqual(await move('branches/main', snapshot.name, []), {kind: 'rejected', status: 400})
    assert.equal((await move('branches/main', snapshot.name)).kind, 'ok')
    assert.equal((await move('proposals/pr-1', proposal.name, [decision.name])).kind, 'ok')
  } finally {
    await fake.control.stop()
    rmSync(dir, {recursive: true, force: true})
  }
})
