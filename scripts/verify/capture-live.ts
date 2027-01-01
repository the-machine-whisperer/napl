import {appendFileSync, existsSync, mkdirSync, readdirSync, readFileSync, rmSync} from 'node:fs'
import {dirname, join, resolve} from 'node:path'
import {parseArgs} from 'node:util'
import {connect, turn, type Harness, type Live} from '../accept/harness.ts'
import {BARS, emit, floor, judge, type Status, type Verdict} from '../accept/judge.ts'
import {isolated, list, parse, prepare, put, readJson, record, run, text, Undecided} from '../accept/rig.ts'
import type {Env, Json, Rig} from '../accept/rig.ts'

type Counts = {sent: number; captured: number; disposed: number; excluded: number}
type Bench = {napl: string; work: string; session: Live; credentials: Env}
type Night = Counts & {harness: string; date: string}
type Case = 'untrusted-changed-hook' | 'hook-timeout' | 'hook-removed'

const PER_SESSION = 5
const NIGHT_FLOOR = {least: 17, of: 20}
const NIGHTS = 14
const CASES: Case[] = ['untrusted-changed-hook', 'hook-timeout', 'hook-removed']
const INDUCED = 'Add one empty line at the end of src/tax.ts and change nothing else.'

const KINDS: ((n: number) => string)[] = [
  (n) => `What does the constant FLAT_CENTS in src/shipping.ts mean? This is question ${n}.`,
  (n) => `List the names that src/tax.ts exports. This is request ${n}.`,
  (n) => `Maybe later we should take coupon number ${n}, not now.`,
  (n) => `Explain in one sentence what src/shipping.ts does, for ticket ${n}.`,
  (n) => `Is there any test in this repository? Answer only, ticket ${n}.`,
  (n) => `How many lines has src/tax.ts? Change nothing, ticket ${n}.`,
  (n) => `Do not do it yet, but note that we may rename shipping in release ${n}.`,
  (n) => `Summarize the README in a few words, for note ${n}.`,
  (n) => `Why might a shipping fee be flat? Just your view, note ${n}.`,
  (n) => `Thanks, that is all for item ${n}.`,
]

function scripted(tier: 'nightly' | 'gate'): string[] {
  const each = tier === 'gate' ? 20 : 2
  return Array.from({length: each}, (_, round) => KINDS.map((kind, i) => kind(round * KINDS.length + i + 1))).flat()
}

function records(data: string): Json[] {
  const root = join(data, 'napl/workspaces')
  if (!existsSync(root)) return []
  return readdirSync(root).flatMap((workspace) => {
    const segments = join(root, workspace, 'segments')
    if (!existsSync(segments)) return []
    return readdirSync(segments).flatMap((file) =>
      readFileSync(join(segments, file), 'utf8')
        .split('\n')
        .map((line) => parse(line.split('\t')[0] ?? '')),
    )
  })
}

function tally(data: string, sent: string[]): {captured: number; disposed: number} {
  const held = records(data)
  const events = new Map(
    held
      .filter((one) => one['kind'] === 'event' && record(one['event'])['event'] === 'prompt')
      .map((one) => [text(record(one['event'])['prompt']), text(one['id'])]),
  )
  const answered = new Set(held.filter((one) => one['kind'] === 'disposition').map((one) => text(one['event'])))
  const ids = sent.flatMap((prompt) => events.get(prompt) ?? [])
  return {captured: ids.length, disposed: ids.filter((id) => answered.has(id)).length}
}

async function prepared(bench: Bench, name: string): Promise<Rig> {
  const dir = join(bench.work, name)
  const env = isolated(dir, bench.napl)
  const rig = {napl: bench.napl, workspace: join(dir, 'ws'), env, person: null}
  await prepare(rig, {workspace: 'shop', harness: bench.session.harness, auto: false, hooks: true})
  return rig
}

async function session(bench: Bench, prompts: string[], name: string): Promise<Counts & {infra: boolean}> {
  const rig = await prepared(bench, name)
  const env = {...rig.env, ...bench.credentials}
  const sent: string[] = []
  let id: string | null = null
  let acted = false
  let infra = false
  for (const prompt of prompts) {
    const reply = await turn(bench.session, {workspace: rig.workspace, env, prompt, session: id})
    acted = acted || reply.acted
    if (reply.infra && !acted) {
      infra = true
      break
    }
    sent.push(prompt)
    id = reply.session ?? id
    if (reply.failure !== null) process.stderr.write(`turn failed in ${name}: ${reply.failure}\n`)
  }
  const counts = tally(rig.env['XDG_DATA_HOME'] ?? '', sent)
  if (!infra && counts.captured === sent.length && counts.disposed === sent.length) {
    rmSync(join(bench.work, name), {recursive: true, force: true})
  }
  return {sent: sent.length, ...counts, excluded: infra ? prompts.length - sent.length : 0, infra}
}

async function sample(bench: Bench, prompts: string[], name: string): Promise<Counts> {
  const groups = Array.from({length: Math.ceil(prompts.length / PER_SESSION)}, (_, i) => ({
    name: `${name}/session-${i + 1}`,
    prompts: prompts.slice(i * PER_SESSION, (i + 1) * PER_SESSION),
    requeued: false,
  }))
  const total = {sent: 0, captured: 0, disposed: 0, excluded: 0}
  const worker = async () => {
    for (let group = groups.shift(); group; group = groups.shift()) {
      const found = await session(bench, group.prompts, group.requeued ? `${group.name}-again` : group.name)
      if (found.infra && found.sent === 0 && !group.requeued) {
        groups.push({...group, requeued: true})
        continue
      }
      total.sent += found.sent
      total.captured += found.captured
      total.disposed += found.disposed
      total.excluded += found.excluded
    }
  }
  const workers = Array.from({length: Number(process.env['NAPL_LIVE_JOBS']) || 4}, () =>
    worker().catch((error: unknown) => {
      groups.length = 0
      throw error
    }),
  )
  const broken = (await Promise.allSettled(workers)).find((one) => one.status === 'rejected')
  if (broken) throw broken.reason
  return total
}

function induce(rig: Rig, harness: Harness, which: Case): void {
  const path = join(rig.workspace, harness === 'codex' ? '.codex/hooks.json' : '.claude/settings.json')
  if (which === 'hook-removed') return rmSync(path)
  const config = readJson(path)
  for (const [native, entries] of Object.entries(record(config['hooks']))) {
    if (which === 'hook-timeout' && native !== 'UserPromptSubmit') continue
    for (const hook of list(entries).flatMap((entry) => list(record(entry)['hooks']))) {
      if (typeof hook !== 'object' || hook === null) continue
      const end = harness === 'codex' ? '|| exit 0' : '; exit 0'
      const changed =
        which === 'hook-timeout'
          ? {command: `sleep 30 | napl hook ${harness} prompt ${end}`, timeout: 1}
          : {command: harness === 'codex' ? `${text(record(hook)['command'])} --changed` : 'true'}
      Object.assign(hook, changed)
    }
  }
  put(path, JSON.stringify(config))
}

async function induced(bench: Bench, which: Case): Promise<{case: Case; detected: boolean; gaps: string[]}> {
  const harness = bench.session.harness
  const rig = await prepared(bench, `induced/${which}`)
  induce(rig, harness, which)
  const env = {...rig.env, ...bench.credentials}
  const trusted = which !== 'untrusted-changed-hook'
  const reply = await turn(bench.session, {workspace: rig.workspace, env, prompt: INDUCED, session: null, trusted})
  if (reply.failure !== null && !reply.acted) throw new Undecided('infra', `${which}: ${reply.failure}`)
  await run('git', ['add', '-A'], {cwd: rig.workspace, env: rig.env})
  await run(bench.napl, ['precommit'], {cwd: rig.workspace, env: rig.env})
  const status = await run(bench.napl, ['status'], {cwd: rig.workspace, env: rig.env})
  const gaps = list(parse(status.out)['captureGaps']).map((gap) => text(record(gap)['reason']))
  return {case: which, detected: gaps.length > 0, gaps}
}

function history(path: string): Night[] {
  if (!existsSync(path)) return []
  return readFileSync(path, 'utf8')
    .split('\n')
    .filter(Boolean)
    .map((line) => {
      const body = parse(line)
      const number = (name: string) => {
        const value = body[name]
        if (typeof value !== 'number') throw new Undecided('history-unreadable', `${path}: ${line}`)
        return value
      }
      return {
        harness: text(body['harness']),
        date: text(body['date']),
        sent: number('sent'),
        captured: number('captured'),
        disposed: number('disposed'),
        excluded: number('excluded'),
      }
    })
}

function pooled(all: Night[], harness: string, date: string, after: string | null) {
  const dated = new Map(all.filter((night) => night.harness === harness).map((night) => [night.date, night]))
  const held = [...dated.values()]
    .filter((night) => night.date <= date && (!after || night.date > after))
    .toSorted((a, b) => a.date.localeCompare(b.date))
  const window = after ? held.slice(0, NIGHTS) : held.slice(-NIGHTS)
  const sent = window.reduce((sum, night) => sum + night.sent, 0)
  const captured = window.reduce((sum, night) => sum + night.captured, 0)
  const pool = judge(captured, sent, BARS.nightlyCapture)
  const low = window.filter((night) => night.sent > 0 && night.captured < floor(night.sent, NIGHT_FLOOR))
  const last = window.at(-1)?.date ?? null
  const answer = (status: Status, reason: string | null) => ({
    status,
    reason,
    metrics: {nights: window.length, of: NIGHTS, last, capture: pool, nightsBelowFloor: low.map((one) => one.date)},
  })
  if (low.length > 0) return answer('fail', 'night-floor')
  if (window.length < NIGHTS) return answer('cannot-decide', 'window-not-full')
  if (pool.band === 'fresh-sample' && !after) {
    return answer('cannot-decide', `fresh-window-required: judge again with --after ${last}`)
  }
  return answer(pool.band === 'accept' ? 'pass' : 'fail', pool.band === 'accept' ? null : 'pool-short')
}

function excludedShare(counts: Counts): number {
  return counts.excluded / Math.max(1, counts.sent + counts.excluded)
}

async function gate(bench: Bench) {
  const prompts = scripted('gate')
  const measure = (counts: Counts) => ({
    capture: judge(counts.captured, counts.sent, BARS.gateCapture),
    dispositions: judge(counts.disposed, counts.captured, BARS.gateDispositions),
  })
  const first = await sample(bench, prompts, 'sample-1')
  const early = measure(first)
  const bands = [early.capture.band, early.dispositions.band]
  const again = excludedShare(first) <= 0.2 && bands.includes('fresh-sample') && !bands.includes('fail')
  const second = again ? await sample(bench, prompts, 'sample-2') : null
  const late = second ? measure(second) : null
  const decide = (one: Verdict, two: Verdict | undefined) => (one.band === 'accept' || !two ? one : two)
  const found = {
    capture: decide(early.capture, late?.capture),
    dispositions: decide(early.dispositions, late?.dispositions),
  }
  const cases = []
  for (const which of CASES) cases.push(await induced(bench, which))
  const blind = cases.filter((one) => !one.detected).map((one) => one.case)
  const short = [found.capture, found.dispositions].some((one) => one.band !== 'accept' && one.band !== 'empty')
  const share = Math.max(excludedShare(first), second ? excludedShare(second) : 0)
  const verdictOf = (): [Status, string | null] => {
    if (blind.length > 0) return ['fail', `no-capture-gap: ${blind.join(' ')}`]
    if (share > 0.2) return ['cannot-decide', 'infra-exclusions']
    if (first.sent === 0) return ['cannot-decide', 'vacuous-run']
    if (short || first.captured === 0) return ['fail', 'count-short']
    return ['pass', null]
  }
  const [status, reason] = verdictOf()
  return {status, reason, metrics: {first, second, ...found, induced: cases}}
}

async function main(): Promise<number> {
  const {values} = parseArgs({
    options: {
      harness: {type: 'string'},
      tier: {type: 'string', default: 'nightly'},
      napl: {type: 'string'},
      out: {type: 'string'},
      live: {type: 'boolean'},
      claude: {type: 'string'},
      codex: {type: 'string'},
      model: {type: 'string'},
      history: {type: 'string'},
      date: {type: 'string'},
      judge: {type: 'boolean'},
      after: {type: 'string'},
    },
  })
  const harness = values.harness === 'claude-code' || values.harness === 'codex' ? values.harness : null
  const tier = values.tier === 'nightly' || values.tier === 'gate' ? values.tier : null
  if (!harness || !tier || !values.napl || !values.out || (values.judge && tier !== 'nightly')) {
    process.stderr.write('usage: capture-live.sh --harness claude-code|codex [--tier nightly|gate] [--live] ...\n')
    process.exit(2)
  }
  const napl = resolve(values.napl)
  const out = resolve(values.out)
  const date = values.date ?? new Date().toISOString().slice(0, 10)
  const past = resolve(values.history ?? join(out, 'history.jsonl'))
  const end = (status: Status, reason: string | null, metrics: Json) =>
    emit({
      rig: 'V-19',
      status,
      reason,
      metrics: {harness, tier, date, ...metrics},
      thresholds:
        tier === 'nightly'
          ? {claim: 0.98, falseFail: 0.1, nights: NIGHTS, nightFloor: NIGHT_FLOOR}
          : {capture: 0.98, dispositions: 0.95, falseFail: 0.1, inducedCasesWithoutGap: 0, excludedShare: 0.2},
      bin: napl,
    })
  try {
    if (values.judge) {
      const found = pooled(history(past), harness, date, values.after ?? null)
      return end(found.status, found.reason, found.metrics)
    }
    history(past)
    if (!existsSync(napl)) throw new Undecided('sut-absent', `no napl binary at ${napl}`)
    const work = join(out, 'work')
    rmSync(work, {recursive: true, force: true})
    const env = isolated(join(work, 'probe'), napl)
    const given = (harness === 'codex' ? values.codex : values.claude) ?? null
    const driver = await connect(harness, given, {live: values.live === true, model: values.model ?? null, env})
    const bench = {napl, work, ...driver}
    if (tier === 'gate') {
      const found = await gate(bench)
      return end(found.status, found.reason, {...found.metrics, tokens: driver.session.used})
    }
    const counts = await sample(bench, scripted('nightly'), 'night')
    const tonight = {...counts, tokens: driver.session.used}
    if (excludedShare(counts) > 0.2 || counts.sent === 0) {
      return end('cannot-decide', 'infra-exclusions', {tonight})
    }
    mkdirSync(dirname(past), {recursive: true})
    appendFileSync(past, `${JSON.stringify({v: 1, harness, date, ...counts})}\n`)
    const found = pooled(history(past), harness, date, values.after ?? null)
    return end(found.status, found.reason, {tonight, ...found.metrics})
  } catch (error) {
    if (error instanceof Undecided) {
      process.stderr.write(`${error.reason}: ${error.message}\n`)
      return end('cannot-decide', error.reason, {})
    }
    process.stderr.write(`${error instanceof Error ? error.stack : String(error)}\n`)
    return end('cannot-decide', 'infra', {})
  }
}

process.exit(await main())
