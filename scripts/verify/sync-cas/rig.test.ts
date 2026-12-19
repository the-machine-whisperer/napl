import assert from 'node:assert/strict'
import {spawnSync} from 'node:child_process'
import {chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync} from 'node:fs'
import {createServer} from 'node:http'
import {tmpdir} from 'node:os'
import {join} from 'node:path'
import process from 'node:process'
import {fileURLToPath} from 'node:url'
import {test} from 'node:test'
import {crashSchedule, makePlan} from './campaign.ts'
import {CRASH_KINDS, type CrashKind} from './kinds.ts'
import {checkerCases, startFake} from './self-test.ts'
import {makeRng, needObject, needStringArray, parseJson, percentile, readJsonl, sha256} from './util.ts'
import {
  bridgeAvailable,
  bridgeBin,
  casRef,
  decisionDefect,
  fixtures,
  makeEnvelope,
  missingObjects,
  parseEnvelope,
  putObject,
  readEvents,
  seqAfter,
  strictBody,
  strictEnvelope,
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

test('a plan never repeats a proposals item at adjacent positions and keeps its length and items', () => {
  const known = new Set(['branches/main', 'branches/dev', 'proposals/pr-1'])
  let seeds = 0
  let proposalItems = 0
  let adjacentBranches = 0
  let plans = 0
  const lengths = new Set<number>()
  for (let seed = 1; seed <= 2000; seed += 1) {
    const rng = makeRng(seed)
    const replay = makeRng(seed)
    const counter = makeRng(seed)
    for (let client = 0; client < 4; client += 1) {
      const plan = makePlan(rng)
      assert.deepEqual(plan, makePlan(replay))
      plans += 1
      lengths.add(plan.length)
      for (let draw = 0; draw < 1 + plan.length; draw += 1) counter.next()
      assert.ok(plan.length >= 1 && plan.length <= 5, `seed ${seed}: length ${plan.length}`)
      for (const [index, item] of plan.entries()) {
        assert.ok(known.has(item), `seed ${seed}: unknown item ${item}`)
        if (item.startsWith('proposals/')) proposalItems += 1
        if (index > 0 && item === plan[index - 1]) {
          assert.ok(!item.startsWith('proposals/'), `seed ${seed}: ${item} twice in a row in ${plan.join(',')}`)
          adjacentBranches += 1
        }
      }
    }
    assert.equal(rng.next(), counter.next(), `seed ${seed}: rng draws per plan changed`)
    seeds += 1
  }
  assert.equal(seeds, 2000)
  assert.equal(plans, 8000)
  assert.deepEqual([...lengths].toSorted(), [1, 2, 3, 4, 5])
  const meanProposals = proposalItems / plans
  assert.ok(meanProposals > 0.75 && meanProposals < 0.9, `mean proposals items per plan ${meanProposals}`)
  assert.ok(proposalItems > 0)
  assert.ok(adjacentBranches > 0)
})

test('twenty cycles cover every crash kind and the quiet slot', () => {
  const schedule = crashSchedule([...CRASH_KINDS], 20, makeRng(1))
  const expected: CrashKind[] = [...CRASH_KINDS, 'none']
  for (const kind of expected) {
    assert.ok(schedule.includes(kind), `${kind} is scheduled`)
  }
  assert.equal(schedule.length, 20)
})

test('an object envelope round-trips through the napl-store bridge and a flipped byte fails verification', () => {
  const made = makeEnvelope('snapshot', {tx: 'c0.1.2', tag: 'transition:branches/main', parents: [], seq: 1})
  assert.deepEqual(parseEnvelope(made.text)?.body.parents, [])
  assert.equal(parseEnvelope(made.text)?.body.tx, 'c0.1.2')
  assert.notEqual(verifiedBody(made.name, made.text), null)
  assert.equal(strictEnvelope(made.name, made.text)?.kind, 'snapshot')
  assert.equal(verifiedBody(made.name, made.text.replace('c0.1.2', 'c0.1.3')), null)
  assert.equal(strictBody(made.name, made.text.replace('c0.1.2', 'c0.1.3')), null)
  assert.equal(parseEnvelope('not an envelope'), null)
})

test('every rig object has the napl-store header with the payload byte length and hashes to its name', () => {
  const proposal = makeEnvelope('proposal', {tx: 't', tag: 'p', parents: []})
  const decision = decisionFor(proposal.name)
  const snapshot = makeEnvelope('snapshot', {tx: 't', tag: 's', parents: [], seq: 1})
  const expected: [string, string][] = [
    ['proposal', proposal.text],
    ['decision', decision.text],
    ['snapshot', snapshot.text],
  ]
  for (const [kind, text] of expected) {
    const split = text.indexOf('\n')
    assert.equal(text.slice(0, split), `napl-store ${kind} v1 ${Buffer.byteLength(text.slice(split + 1))}`)
    assert.equal(strictEnvelope(sha256(text), text)?.kind, kind)
  }
})

test('the bridge refuses an object whose declared length or payload bytes are wrong', () => {
  const made = makeEnvelope('decision', {
    tx: null,
    tag: 'x',
    parents: [],
    subject: {kind: 'proposal', id: 'f'.repeat(64)},
    outcome: 'approved',
  })
  const split = made.text.indexOf('\n')
  const longer = `${made.text.slice(0, split)}0${made.text.slice(split)}`
  const loose = made.text.replace('"outcome"', '"outcome" ')
  assert.equal(strictEnvelope(sha256(longer), longer), null)
  assert.equal(strictEnvelope(sha256(loose), loose), null)
  assert.equal(strictEnvelope('0'.repeat(64), made.text), null)
})

test('the fixtures are napl-store objects and a snapshot names the module state and event among them', () => {
  const rig = fixtures()
  assert.equal(rig.objects.length, 5)
  for (const entry of rig.objects) assert.notEqual(strictEnvelope(entry.name, entry.text), null)
  const made = makeEnvelope('snapshot', {tx: 't', tag: 's', parents: [rig.genesis], seq: 2})
  assert.ok(made.text.includes(rig.moduleState) && made.text.includes(rig.eventHead))
  assert.equal(seqAfter([parseEnvelope(made.text)?.body ?? null, null]), 3)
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
  return makeEnvelope('decision', {tx: 't', tag: 'c0', parents: [], subject, outcome: 'approved'})
}

test('the decision rule needs an approving decision on proposals only', () => {
  const proposal = makeEnvelope('proposal', {tx: 't', tag: 'p', parents: []})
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
    const proposal = makeEnvelope('proposal', {tx: 't', tag: 'p', parents: []})
    const decision = decisionFor(proposal.name)
    const snapshot = makeEnvelope('snapshot', {tx: 't', tag: 's', parents: [], seq: 1})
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

const RUN_FILE = fileURLToPath(new URL('./run.ts', import.meta.url))

const RIG_TIMEOUT_MS = 90000

function runRig(args: string[], bridge: string): {status: number | null; last: Record<string, unknown>} {
  const env = {...process.env, NAPL_BENCH: bridge}
  const command = ['--experimental-strip-types', RUN_FILE, ...args]
  const run = spawnSync(process.execPath, command, {env, encoding: 'utf8', timeout: RIG_TIMEOUT_MS})
  const lines = run.stdout.trim().split('\n')
  return {status: run.status, last: needObject(parseJson(lines[lines.length - 1] ?? ''), 'summary')}
}

test('a missing bridge is cannot-decide with exit 3 in the self-test and before a measuring run', () => {
  const dir = mkdtempSync(join(tmpdir(), 'sync-cas-nobridge-'))
  const missing = join(dir, 'no-such-bench')
  try {
    const previous = process.env['NAPL_BENCH']
    process.env['NAPL_BENCH'] = missing
    try {
      assert.equal(bridgeAvailable(), false)
    } finally {
      if (previous === undefined) delete process.env['NAPL_BENCH']
      else process.env['NAPL_BENCH'] = previous
    }
    const selfTest = runRig(['--self-test', '--work', join(dir, 'w')], missing)
    assert.equal(selfTest.status, 3)
    assert.equal(selfTest.last['status'], 'cannot-decide')
    assert.equal(selfTest.last['reason'], 'tool-absent:napl-bench')
    const measuring = runRig(['--api', 'http://127.0.0.1:9', '--work', join(dir, 'm')], missing)
    assert.equal(measuring.status, 3)
    assert.equal(measuring.last['status'], 'cannot-decide')
    assert.equal(measuring.last['reason'], 'tool-absent:napl-bench')
  } finally {
    rmSync(dir, {recursive: true, force: true})
  }
})

function withBridge<T>(bridge: string, run: () => T): T {
  const previous = process.env['NAPL_BENCH']
  process.env['NAPL_BENCH'] = bridge
  try {
    return run()
  } finally {
    if (previous === undefined) delete process.env['NAPL_BENCH']
    else process.env['NAPL_BENCH'] = previous
  }
}

function writeExecutable(file: string, text: string): string {
  writeFileSync(file, text)
  chmodSync(file, 0o755)
  return file
}

function writeBridge(dir: string, name: string, script: string): string {
  return writeExecutable(join(dir, name), `#!/bin/sh\n${script}\n`)
}

const SLOW_MS = 30000

function slowBridge(dir: string): string {
  const source = [
    `#!${process.execPath}`,
    `import {spawnSync} from 'node:child_process'`,
    `Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ${SLOW_MS})`,
    `const run = spawnSync(${JSON.stringify(bridgeBin())}, process.argv.slice(2), {stdio: 'inherit'})`,
    `process.exit(run.status ?? 1)`,
    ``,
  ].join('\n')
  return writeExecutable(join(dir, 'slow.mjs'), source)
}

function passThrough(): string {
  return `exec ${JSON.stringify(bridgeBin())} "$@"`
}

function bridgeAnswering(verb: string, answer: string): string {
  return `case "$2" in\n  ${verb}) ${answer} ;;\n  *) ${passThrough()} ;;\nesac`
}

test('a bridge that answers fewer than four fixtures is unavailable', () => {
  const dir = mkdtempSync(join(tmpdir(), 'sync-cas-fixtures-'))
  try {
    assert.equal(bridgeAvailable(), true)
    const short = writeBridge(dir, 'short', bridgeAnswering('fixtures', `echo '["a","b","c"]'`))
    assert.equal(
      withBridge(short, () => bridgeAvailable()),
      false,
    )
    const enough = writeBridge(dir, 'enough', bridgeAnswering('fixtures', `echo '["a","b","c","d"]'`))
    assert.equal(
      withBridge(enough, () => bridgeAvailable()),
      true,
    )
  } finally {
    rmSync(dir, {recursive: true, force: true})
  }
})

test('a bridge that answers fixtures but fails frame or verify is cannot-decide with exit 3', () => {
  const dir = mkdtempSync(join(tmpdir(), 'sync-cas-roundtrip-'))
  try {
    for (const verb of ['frame', 'verify']) {
      const broken = writeBridge(dir, `no-${verb}`, bridgeAnswering(verb, 'exit 1'))
      assert.equal(
        withBridge(broken, () => bridgeAvailable()),
        false,
        `${verb} fails`,
      )
      const selfTest = runRig(['--self-test', '--work', join(dir, `w-${verb}`)], broken)
      assert.equal(selfTest.status, 3, `${verb} self-test exit`)
      assert.equal(selfTest.last['status'], 'cannot-decide')
      assert.equal(selfTest.last['reason'], 'tool-absent:napl-bench')
    }
  } finally {
    rmSync(dir, {recursive: true, force: true})
  }
})

test('a hung bridge times out into cannot-decide with exit 3 and never hangs or passes', () => {
  const dir = mkdtempSync(join(tmpdir(), 'sync-cas-hang-'))
  try {
    const hung = slowBridge(dir)
    assert.equal(
      withBridge(hung, () => bridgeAvailable()),
      false,
    )
    const selfTest = runRig(['--self-test', '--work', join(dir, 'w')], hung)
    assert.equal(selfTest.status, 3)
    assert.equal(selfTest.last['status'], 'cannot-decide')
    assert.equal(selfTest.last['reason'], 'tool-absent:napl-bench')
    const measuring = runRig(['--api', 'http://127.0.0.1:9', '--work', join(dir, 'm')], hung)
    assert.equal(measuring.status, 3)
    assert.equal(measuring.last['reason'], 'tool-absent:napl-bench')
  } finally {
    rmSync(dir, {recursive: true, force: true})
  }
})

test('a bridge call that times out after the preflight throws instead of reading as an invalid object', () => {
  const dir = mkdtempSync(join(tmpdir(), 'sync-cas-late-hang-'))
  try {
    const made = makeEnvelope('snapshot', {tx: 't', tag: 'late', parents: [], seq: 1})
    const unseen = makeEnvelope('snapshot', {tx: 't', tag: 'late-unseen', parents: [], seq: 1})
    const hung = slowBridge(dir)
    withBridge(hung, () => {
      assert.throws(() => makeEnvelope('snapshot', {tx: 't', tag: 'late-new', parents: [], seq: 1}), /bridge-absent/)
      assert.throws(() => strictEnvelope(unseen.name, unseen.text), /bridge-absent/)
    })
    assert.notEqual(strictEnvelope(made.name, made.text), null)
  } finally {
    rmSync(dir, {recursive: true, force: true})
  }
})

const PREFLIGHT_CALLS = 3
const IGNORED_SIGTERM_SLEEP_S = 45
const HUNG_CALL_BUDGET_MS = 25000

function failsAfterPreflight(dir: string): {bridge: string; calls: string} {
  const calls = join(dir, 'calls')
  const script = [
    `COUNT=${JSON.stringify(calls)}`,
    `n=$(cat "$COUNT" 2>/dev/null || echo 0)`,
    `n=$((n+1))`,
    `echo "$n" > "$COUNT"`,
    `if [ "$n" -gt ${PREFLIGHT_CALLS} ]; then exit 1; fi`,
    passThrough(),
  ].join('\n')
  return {bridge: writeBridge(dir, 'late-fail', script), calls}
}

test('a bridge that passes the preflight and then fails turns a finished self-test into cannot-decide with exit 3', () => {
  const dir = mkdtempSync(join(tmpdir(), 'sync-cas-lost-'))
  try {
    const {bridge, calls} = failsAfterPreflight(dir)
    const selfTest = runRig(['--self-test', '--work', join(dir, 'w')], bridge)
    assert.ok(Number(readFileSync(calls, 'utf8')) > PREFLIGHT_CALLS, 'the bridge was called after the preflight')
    assert.equal(selfTest.status, 3)
    assert.equal(selfTest.last['status'], 'cannot-decide')
    assert.equal(selfTest.last['reason'], 'tool-absent:napl-bench')
  } finally {
    rmSync(dir, {recursive: true, force: true})
  }
})

test('a bridge that ignores SIGTERM is killed at the timeout and reads as unavailable', () => {
  const dir = mkdtempSync(join(tmpdir(), 'sync-cas-sigterm-'))
  try {
    const stubborn = writeBridge(dir, 'stubborn', `trap '' TERM\nexec sleep ${IGNORED_SIGTERM_SLEEP_S}`)
    const started = Date.now()
    const available = withBridge(stubborn, () => bridgeAvailable())
    const elapsed = Date.now() - started
    assert.equal(available, false)
    assert.ok(elapsed < HUNG_CALL_BUDGET_MS, `the hung call took ${elapsed} ms`)
  } finally {
    rmSync(dir, {recursive: true, force: true})
  }
})
