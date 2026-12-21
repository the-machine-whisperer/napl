import {spawnSync} from 'node:child_process'
import {mkdtempSync, readFileSync, rmSync, writeFileSync} from 'node:fs'
import {tmpdir} from 'node:os'
import {isAbsolute, join} from 'node:path'
import process from 'node:process'
import {parseArgs} from 'node:util'
import {emitSummary, sha256Text, type Summary} from './paired.ts'

type Unit = 'v18' | 'cas'

type Bracket = 'both' | 'prev' | 'next'

type Row = {
  seq: number
  kind: 'C' | 'S'
  cpu: number
  ratio: number
  kept: number
  prev: string
  next: string
  exit: string
  digest: string
}

type Defect = {code: string; text: string}

type Options = {unit: Unit; n: number; bracket: Bracket}

type WindowReport = {defects: Defect[]; kept: number; attempts: number; controlsPassed: number; controlsTotal: number}

type Report = {
  defects: Defect[]
  keptPerWindow: number[]
  attempts: number
  controlsPassed: number
  controlsTotal: number
  scriptAbsent: boolean
}

type Case = {name: string; passed: boolean; detail: string}

const DIGEST = '254bcc3fc4f27172636df4bf32de9f107f620d559b20d760197e452b97453917'
const COLUMNS = 'columns: seq kind unit idx cpu wall ratio kept ctl_prev ctl_next value_ms exit digest reason'
const FIELD_COUNT = COLUMNS.split(' ').length - 1
const Q3 = 0.95
const CPU_FLOOR = 0.05
const CAP_FACTOR = 3
const CONTROL_LINE = /^control: (.+) sha256=([0-9a-f]{64}) bin=(.+) bin_sha256=([0-9a-f]{64})$/
const ROW_START = /^\d+ /
const USAGE = 'usage: check.ts --n <int> --unit v18|cas <log>\n       check.ts --self-test'
const WINDOW_IDS: Record<Unit, string> = {v18: 'V-18', cas: 'S-07'}

function defect(code: string, text: string): Defect {
  return {code, text}
}

function kindOf(text: string | undefined): 'C' | 'S' | null {
  return text === 'C' || text === 'S' ? text : null
}

function parseRow(line: string): Row | Defect | null {
  if (!ROW_START.test(line)) return null
  const parts = line.trim().split(/\s+/)
  const kind = kindOf(parts[1])
  const [seq, cpu, ratio, kept] = [Number(parts[0]), Number(parts[4]), Number(parts[6]), Number(parts[7])]
  const numeric = [seq, cpu, ratio].every(Number.isFinite) && (kept === 0 || kept === 1)
  if (parts.length !== FIELD_COUNT || kind === null || !numeric) {
    return defect('malformed-row', `row is not ${FIELD_COUNT} well-formed fields: ${line}`)
  }
  const [prev = '', next = '', exit = '', digest = ''] = [parts[8], parts[9], parts[11], parts[12]]
  return {seq, kind, cpu, ratio, kept, prev, next, exit, digest}
}

function isRow(value: Row | Defect): value is Row {
  return 'kind' in value
}

function splitWindows(lines: string[], unit: Unit, defects: Defect[]): Row[][] {
  const windows: Row[][] = []
  let current: Row[] | null = null
  for (const line of lines) {
    if (line.startsWith('Q1 ') && unit === 'v18') {
      current = []
      windows.push(current)
      continue
    }
    const row = parseRow(line)
    if (row === null) continue
    if (!isRow(row)) {
      defects.push(row)
      continue
    }
    if (current === null) {
      current = []
      windows.push(current)
    }
    current.push(row)
  }
  return windows
}

function controlPasses(row: Row): boolean {
  return row.ratio >= Q3 && row.cpu >= CPU_FLOOR
}

function bracketHolds(bracket: Bracket, prevOk: boolean, nextOk: boolean): boolean {
  if (bracket === 'prev') return prevOk
  if (bracket === 'next') return nextOk
  return prevOk && nextOk
}

function checkShape(rows: Row[], cap: number, label: string, defects: Defect[]): void {
  const sCount = rows.filter((row) => row.kind === 'S').length
  const cCount = rows.length - sCount
  if (!rows.every((row, index) => row.kind === (index % 2 === 0 ? 'C' : 'S'))) {
    defects.push(defect('not-alternating', `${label}: rows do not alternate C,S,...,C`))
  }
  if (rows[0]?.kind !== 'C' || rows[rows.length - 1]?.kind !== 'C') {
    defects.push(defect('edge-not-control', `${label}: the first or last row is not a C row`))
  }
  if (rows.some((row, index) => index > 0 && row.seq <= (rows[index - 1]?.seq ?? 0))) {
    defects.push(defect('seq-order', `${label}: seq is not strictly increasing`))
  }
  if (sCount > cap) defects.push(defect('cap', `${label}: ${sCount} S rows exceed the cap of ${cap}`))
  if (cCount !== sCount + 1) defects.push(defect('control-count', `${label}: ${cCount} C rows for ${sCount} S rows`))
}

function checkControl(row: Row, label: string, defects: Defect[]): void {
  const expected = controlPasses(row) ? 1 : 0
  if (row.kept !== expected) {
    const found = `kept=${row.kept} but ratio=${row.ratio} cpu=${row.cpu}`
    defects.push(defect('control-kept-wrong', `${label}: C seq ${row.seq} ${found}`))
  }
  if (row.digest !== DIGEST) defects.push(defect('control-digest', `${label}: C seq ${row.seq} digest ${row.digest}`))
}

function checkSample(row: Row, bySeq: Map<number, Row>, bracket: Bracket, label: string, defects: Defect[]): void {
  const prev = bySeq.get(row.seq - 1)
  const next = bySeq.get(row.seq + 1)
  const prevOk = prev?.kind === 'C' && prev.kept === 1
  const nextOk = next?.kind === 'C' && next.kept === 1
  const where = `${label}: S seq ${row.seq}`
  if (row.prev !== String(row.seq - 1) || row.next !== String(row.seq + 1)) {
    const links = `ctl_prev ${row.prev} ctl_next ${row.next}`
    defects.push(
      defect('bracket-adjacent', `${where} ${links} are not the adjacent C rows ${row.seq - 1} and ${row.seq + 1}`),
    )
  }
  if (row.kept === 1) {
    if (row.exit !== '0') defects.push(defect('kept-exit', `${where} kept with exit ${row.exit}`))
    if (!bracketHolds(bracket, prevOk, nextOk)) {
      defects.push(defect('kept-bracket', `${where} kept without both bracketing controls kept`))
    }
  } else if (prevOk && nextOk && row.exit === '0') {
    defects.push(defect('discarded-clean', `${where} discarded with passing controls and exit 0`))
  }
}

function checkWindow(rows: Row[], n: number, label: string, bracket: Bracket): WindowReport {
  const defects: Defect[] = []
  if (rows.length === 0) {
    return {
      defects: [defect('no-rows', `${label}: no rows`)],
      kept: 0,
      attempts: 0,
      controlsPassed: 0,
      controlsTotal: 0,
    }
  }
  checkShape(rows, CAP_FACTOR * n, label, defects)
  const bySeq = new Map(rows.map((row) => [row.seq, row]))
  const controls = rows.filter((row) => row.kind === 'C')
  const samples = rows.filter((row) => row.kind === 'S')
  for (const row of controls) checkControl(row, label, defects)
  for (const row of samples) checkSample(row, bySeq, bracket, label, defects)
  return {
    defects,
    kept: samples.filter((row) => row.kept === 1).length,
    attempts: samples.length,
    controlsPassed: controls.filter((row) => row.kept === 1).length,
    controlsTotal: controls.length,
  }
}

function checkHeader(lines: string[], defects: Defect[]): void {
  if (!lines.includes(COLUMNS)) defects.push(defect('header', 'the header line differs from the column list'))
}

function checkLineEndings(lines: string[], defects: Defect[]): void {
  const carriage = lines.filter((line) => line.endsWith('\r')).length
  if (carriage > 0) defects.push(defect('carriage-return', `${carriage} line(s) end in a carriage return`))
}

type ScriptState = 'verified' | 'absent' | 'invalid'

function checkControlLine(lines: string[], defects: Defect[]): ScriptState {
  const controls = lines.filter((line) => line.startsWith('control: '))
  if (controls.length !== 1) {
    defects.push(defect('control-line', `${controls.length} control: lines, want exactly 1`))
    return 'invalid'
  }
  const match = CONTROL_LINE.exec(controls[0] ?? '')
  const script = match?.[1] ?? ''
  if (match === null || !isAbsolute(script) || !script.endsWith('/control.sh')) {
    const shape = '`control: <abs control.sh> sha256=<hex> bin=<abs> bin_sha256=<hex>`'
    defects.push(defect('control-line', `the control: line is not ${shape}`))
    return 'invalid'
  }
  if (match[4] !== DIGEST) defects.push(defect('control-bin-digest', `bin_sha256 ${match[4]} is not ${DIGEST}`))
  return verifyScript(script, match[2] ?? '', defects)
}

function verifyScript(script: string, recorded: string, defects: Defect[]): ScriptState {
  try {
    const actual = sha256Text(readFileSync(script))
    if (actual !== recorded) {
      defects.push(defect('control-script-changed', `${script} digests to ${actual}, the log recorded ${recorded}`))
    }
    return 'verified'
  } catch {
    return 'absent'
  }
}

function checkQCounts(lines: string[], expected: number, defects: Defect[]): void {
  const q1 = lines.filter((line) => line.startsWith('Q1 ')).length
  const q2 = lines.filter((line) => line.startsWith('Q2 ')).length
  if (q1 !== expected || q2 !== expected) {
    defects.push(defect('q-count', `Q1 ${q1} / Q2 ${q2} lines, want ${expected} each`))
  }
}

function checkLog(text: string, options: Options): Report {
  const lines = text.split('\n')
  const defects: Defect[] = []
  checkLineEndings(lines, defects)
  checkHeader(lines, defects)
  const script = checkControlLine(lines, defects)
  const windows = splitWindows(lines, options.unit, defects)
  const reports = windows.map((rows, index) => checkWindow(rows, options.n, `window ${index + 1}`, options.bracket))
  if (options.unit === 'v18' && windows.length !== 1) {
    defects.push(defect('window-count', `a v18 log holds one window, found ${windows.length}`))
  }
  const sCount = reports.reduce((sum, report) => sum + report.attempts, 0)
  checkQCounts(lines, options.unit === 'v18' ? windows.length : sCount, defects)
  const keptPerWindow = reports.map((report) => report.kept)
  if (keptPerWindow.some((kept) => kept > options.n)) {
    defects.push(defect('kept-count', `kept ${keptPerWindow.join(',')} exceeds n=${options.n}`))
  }
  return {
    defects: [...defects, ...reports.flatMap((report) => report.defects)],
    keptPerWindow,
    attempts: sCount,
    controlsPassed: reports.reduce((sum, report) => sum + report.controlsPassed, 0),
    controlsTotal: reports.reduce((sum, report) => sum + report.controlsTotal, 0),
    scriptAbsent: script === 'absent',
  }
}

function describe(report: Report, options: Options): Summary {
  const shortfall = report.keptPerWindow.length === 0 || report.keptPerWindow.some((kept) => kept < options.n)
  const base = {
    rig: 'C15.check',
    metrics: {
      unit: options.unit,
      n: options.n,
      kept: report.keptPerWindow,
      attempts: report.attempts,
      controls_passed: report.controlsPassed,
      controls_total: report.controlsTotal,
      defects: report.defects.map((item) => item.code),
    },
    thresholds: {n: options.n, cap: CAP_FACTOR * options.n, q3: Q3, cpu_floor: CPU_FLOOR},
    sut: {bin: null, rev: null},
  }
  const first = report.defects[0]
  if (first !== undefined) return {...base, status: 'fail', reason: first.code}
  if (report.scriptAbsent) return {...base, status: 'cannot-decide', reason: 'control-script-absent'}
  if (shortfall) return {...base, status: 'cannot-decide', reason: 'host-not-quiet'}
  return {...base, status: 'pass', reason: null}
}

function shortfallText(report: Report, options: Options): string {
  const kept = report.keptPerWindow.reduce((sum, value) => sum + value, 0)
  const counts = `kept ${kept} of ${options.n} after ${report.attempts} attempts`
  const controls = `controls passed ${report.controlsPassed} of ${report.controlsTotal}`
  return `CANNOT-DECIDE: ${WINDOW_IDS[options.unit]}.C12a: host-not-quiet (paired control: ${counts}; ${controls})`
}

function checkFile(path: string, options: Options): number {
  let text: string
  try {
    text = readFileSync(path, 'utf8')
  } catch (error) {
    const detail = error instanceof Error ? error.message : String(error)
    process.stderr.write(`check.ts: cannot read ${path}: ${detail}\n`)
    return emitSummary({
      rig: 'C15.check',
      status: 'cannot-decide',
      reason: 'log-absent',
      metrics: {unit: options.unit, n: options.n},
      thresholds: {},
      sut: {bin: null, rev: null},
    })
  }
  const report = checkLog(text, options)
  for (const item of report.defects) process.stderr.write(`FAIL ${item.code}: ${item.text}\n`)
  const summary = describe(report, options)
  if (summary.reason === 'host-not-quiet') process.stderr.write(`${shortfallText(report, options)}\n`)
  if (summary.reason === 'control-script-absent') {
    process.stderr.write('CANNOT-DECIDE: the control script named on the control: line is absent\n')
  }
  return emitSummary(summary)
}

type Fixture = {dir: string; script: string; sha: string}

type Plant = {name: string; expect: string[]; log: string; unit: Unit; n: number}

type CliWant = {code: number; status: string | null; reason: string | null; err: string}

type Run = {code: number | null; out: string; err: string}

function makeFixture(): Fixture {
  const dir = mkdtempSync(join(tmpdir(), 'c15-selftest-'))
  const script = join(dir, 'control.sh')
  const content = '#!/usr/bin/env bash\nexit 0\n'
  writeFileSync(script, content)
  return {dir, script, sha: sha256Text(content)}
}

function controlHeader(fixture: Fixture, script = fixture.script, sha = fixture.sha): string {
  return `control: ${script} sha256=${sha} bin=/work/control.bin bin_sha256=${DIGEST}`
}

function cRow(seq: number, cpu: number, ratio: number, kept: number): string {
  return `${seq} C ctl ${Math.floor(seq / 2)} ${cpu.toFixed(3)} 0.230 ${ratio.toFixed(6)} ${kept} - - - 0 ${DIGEST} -`
}

function sRow(seq: number, kept: number, prev: number | string, next: number | string, exit = 0): string {
  return `${seq} S hook ${Math.floor(seq / 2)} 0.010 0.010 0.100000 ${kept} ${prev} ${next} 10.000 ${exit} - -`
}

function good(seq: number): string {
  return cRow(seq, 0.227, 0.99, 1)
}

function bad(seq: number): string {
  return cRow(seq, 0.227, 0.5, 0)
}

function v18Log(fixture: Fixture, rows: string[], header = COLUMNS, control = controlHeader(fixture)): string {
  const q1 = 'Q1 w foreign_cargo_rustc=0 loadavg1=0.1'
  const q2 = 'Q2 w foreign_cores=0.1 wall_s=1.00 attempts=1 kept=1'
  return `${[control, header, q1, ...rows, q2].join('\n')}\n`
}

function casLog(fixture: Fixture): string {
  const window = (index: number): string[] => [`Q1 window=${index} x`, `Q2 window=${index} x`]
  const rows = [
    controlHeader(fixture),
    COLUMNS,
    good(1),
    ...window(1),
    sRow(2, 1, 1, 3),
    good(3),
    ...window(2),
    sRow(4, 1, 3, 5),
    good(5),
  ]
  return `${rows.join('\n')}\n`
}

function acceptedV18(fixture: Fixture): string {
  const rows = [
    good(1),
    sRow(2, 0, 1, 3),
    bad(3),
    sRow(4, 0, 3, 5),
    good(5),
    sRow(6, 1, 5, 7),
    good(7),
    sRow(8, 1, 7, 9),
    good(9),
  ]
  return v18Log(fixture, rows)
}

function dropLines(log: string, prefix: string): string {
  return log
    .split('\n')
    .filter((line) => !line.startsWith(prefix))
    .join('\n')
}

function oneSample(before: string, after: string, kept = 1, next: number | string = 3): string[] {
  return [before, sRow(2, kept, 1, next), after]
}

function plant(name: string, expect: string[], log: string, unit: Unit = 'v18', n = 1): Plant {
  return {name, expect, log, unit, n}
}

function bracketPlants(fixture: Fixture): Plant[] {
  return [
    plant('P1 kept S, ctl_prev fails, ctl_next passes', ['kept-bracket'], v18Log(fixture, oneSample(bad(1), good(3)))),
    plant('P2 kept S, ctl_next fails, ctl_prev passes', ['kept-bracket'], v18Log(fixture, oneSample(good(1), bad(3)))),
    plant('P3 kept S with no following C', ['edge-not-control'], v18Log(fixture, [good(1), sRow(2, 1, 1, '-')])),
  ]
}

function controlPlants(fixture: Fixture): Plant[] {
  const ok = oneSample(good(1), good(3))
  const header = COLUMNS.replace('reason', 'reasom')
  const other = join(fixture.dir, 'other.sh')
  return [
    plant(
      'P4 C kept at cpu 0.030',
      ['control-kept-wrong'],
      v18Log(fixture, oneSample(cRow(1, 0.03, 0.99, 1), good(3))),
    ),
    plant(
      'P5 C kept at ratio 0.94',
      ['control-kept-wrong'],
      v18Log(fixture, oneSample(cRow(1, 0.227, 0.94, 1), good(3))),
    ),
    plant(
      'P6 two S rows adjacent',
      ['not-alternating'],
      v18Log(fixture, [good(1), sRow(2, 1, 1, 3), sRow(3, 1, 2, 4), good(4)]),
    ),
    plant(
      'P7 control: line sha256 not matching the script',
      ['control-script-changed'],
      v18Log(fixture, ok, COLUMNS, controlHeader(fixture, fixture.script, sha256Text('tampered'))),
    ),
    plant('P8 header differing by one byte', ['header'], v18Log(fixture, ok, header)),
    plant(
      'C row digest wrong',
      ['control-digest'],
      v18Log(fixture, oneSample(good(1), good(3).replace(DIGEST, 'f'.repeat(64)))),
    ),
    plant(
      'control: line bin_sha256 wrong',
      ['control-bin-digest'],
      v18Log(fixture, ok, COLUMNS, controlHeader(fixture).replace(DIGEST, 'a'.repeat(64))),
    ),
    plant('two control: lines', ['control-line'], `${controlHeader(fixture)}\n${v18Log(fixture, ok)}`),
    plant('no control: line', ['control-line'], dropLines(v18Log(fixture, ok), 'control: ')),
    plant(
      'control script not named control.sh',
      ['control-line'],
      v18Log(fixture, ok, COLUMNS, controlHeader(fixture, other)),
    ),
  ]
}

function sampleRulePlants(fixture: Fixture): Plant[] {
  const drops = [bad(1), sRow(2, 0, 1, 3, 1)]
  return [
    plant('kept S with exit 1', ['kept-exit'], v18Log(fixture, [good(1), sRow(2, 1, 1, 3, 1), good(3)])),
    plant(
      'S discarded with both controls passing and exit 0',
      ['discarded-clean'],
      v18Log(fixture, oneSample(good(1), good(3), 0)),
    ),
    plant(
      'kept S linking non-adjacent C rows',
      ['bracket-adjacent'],
      v18Log(fixture, [good(1), sRow(2, 0, 1, 3, 1), good(3), sRow(4, 1, 1, 5), good(5)]),
    ),
    plant(
      'F2 clean S discarded, garbage links',
      ['bracket-adjacent', 'discarded-clean'],
      v18Log(fixture, [good(1), sRow(2, 0, 99, 98), good(3)]),
    ),
    plant(
      'F2 clean S discarded, dash links',
      ['bracket-adjacent', 'discarded-clean'],
      v18Log(fixture, [good(1), sRow(2, 0, '-', '-'), good(3)]),
    ),
    plant(
      'F2 clean S discarded, links to a non-adjacent failing C',
      ['bracket-adjacent', 'discarded-clean'],
      v18Log(fixture, [good(1), sRow(2, 0, 5, 5), good(3), sRow(4, 0, 3, 5), bad(5)]),
    ),
    plant(
      'F2 S discarded by exit, wrong links',
      ['bracket-adjacent'],
      v18Log(fixture, [good(1), sRow(2, 0, 99, 98, 1), good(3)]),
    ),
    plant(
      'F2 S discarded by failing control, wrong links',
      ['bracket-adjacent'],
      v18Log(fixture, [good(1), sRow(2, 0, 3, 3), bad(3)]),
    ),
    plant('seq not increasing', ['seq-order'], v18Log(fixture, [good(1), sRow(2, 1, 1, 3), good(2)])),
    plant(
      '4 S rows with n 1 (cap 3)',
      ['cap'],
      v18Log(fixture, [
        ...drops,
        good(3),
        sRow(4, 0, 3, 5, 1),
        good(5),
        sRow(6, 0, 5, 7, 1),
        good(7),
        sRow(8, 1, 7, 9),
        good(9),
      ]),
    ),
    plant(
      '2 kept S rows with n 1',
      ['kept-count'],
      v18Log(fixture, [good(1), sRow(2, 1, 1, 3), good(3), sRow(4, 1, 3, 5), good(5)]),
    ),
  ]
}

function shapePlants(fixture: Fixture): Plant[] {
  const ok = oneSample(good(1), good(3))
  const two = [...ok, 'Q1 w2 x', good(4), sRow(5, 1, 4, 6), good(6)]
  const cas = casLog(fixture)
  return [
    plant(
      'F1 header with a trailing carriage return',
      ['header', 'carriage-return'],
      v18Log(fixture, ok, `${COLUMNS}\r`),
    ),
    plant('F1 whole file CRLF', ['header', 'carriage-return'], v18Log(fixture, ok).replaceAll('\n', '\r\n')),
    plant(
      'F1 row ending in a carriage return',
      ['carriage-return'],
      v18Log(fixture, [good(1), `${sRow(2, 1, 1, 3)}\r`, good(3)]),
    ),
    plant(
      'F7 row of unknown kind',
      ['malformed-row'],
      v18Log(fixture, [...ok, '4 X hook 2 0.010 0.010 0.100000 1 3 5 10.000 0 - -']),
    ),
    plant(
      'row with a missing field',
      ['malformed-row'],
      v18Log(fixture, [good(1), sRow(2, 1, 1, 3).split(' ').slice(0, -1).join(' '), good(3)]),
    ),
    plant(
      'row with a non-numeric ratio',
      ['malformed-row'],
      v18Log(fixture, oneSample(good(1), good(3).replace('0.990000', 'nan'))),
    ),
    plant('v18 log of two windows', ['window-count'], v18Log(fixture, two)),
    plant('v18 log with an empty window', ['no-rows'], v18Log(fixture, [])),
    plant('v18 log without a Q2 line', ['q-count'], dropLines(v18Log(fixture, ok), 'Q2 ')),
    plant('v18 log without a Q1 line', ['q-count'], dropLines(v18Log(fixture, ok), 'Q1 ')),
    plant('cas log without the second Q2 line', ['q-count'], dropLines(cas, 'Q2 window=2'), 'cas', 2),
    plant('cas log without the first Q1 line', ['q-count'], dropLines(cas, 'Q1 window=1'), 'cas', 2),
  ]
}

function plants(fixture: Fixture): Plant[] {
  return [...bracketPlants(fixture), ...controlPlants(fixture), ...sampleRulePlants(fixture), ...shapePlants(fixture)]
}

function acceptCase(name: string, log: string, options: Options): Case {
  const report = checkLog(log, options)
  const kept = report.keptPerWindow.every((count) => count === options.n)
  const clean = report.defects.length === 0 && !report.scriptAbsent
  const detail =
    clean && kept ? `kept ${report.keptPerWindow.join(',')}` : report.defects.map((item) => item.text).join('; ')
  return {name: `accept ${name}`, passed: clean && kept, detail}
}

function acceptCases(fixture: Fixture): Case[] {
  const exact = [cRow(1, 0.05, 0.95, 1), sRow(2, 1, 1, 3), cRow(3, 0.05, 0.95, 1)]
  const capped = [good(1), sRow(2, 0, 1, 3, 1), good(3), sRow(4, 0, 3, 5, 1), good(5), sRow(6, 1, 5, 7), good(7)]
  const absent = controlHeader(fixture, join(fixture.dir, 'gone', 'control.sh'))
  const gone = checkLog(v18Log(fixture, oneSample(good(1), good(3)), COLUMNS, absent), {
    unit: 'v18',
    n: 1,
    bracket: 'both',
  })
  const options: Options = {unit: 'v18', n: 1, bracket: 'both'}
  return [
    acceptCase('v18-shaped log', acceptedV18(fixture), {unit: 'v18', n: 2, bracket: 'both'}),
    acceptCase('cas-shaped log', casLog(fixture), {unit: 'cas', n: 2, bracket: 'both'}),
    acceptCase('controls at exactly ratio 0.95 and cpu 0.050', v18Log(fixture, exact), options),
    acceptCase('3 S rows with n 1, 2 discarded by exit', v18Log(fixture, capped), options),
    {
      name: 'absent control script is reported absent, not a defect',
      passed: gone.scriptAbsent && gone.defects.length === 0,
      detail: `absent ${gone.scriptAbsent}, defects ${gone.defects.length}`,
    },
  ]
}

function rejectCase(item: Plant): Case {
  const report = checkLog(item.log, {unit: item.unit, n: item.n, bracket: 'both'})
  const missing = item.expect.filter((code) => !report.defects.some((found) => found.code === code))
  const detail = missing.length === 0 ? `found ${item.expect.join(', ')}` : `no ${missing.join(', ')} defect`
  return {name: `reject ${item.name}`, passed: missing.length === 0, detail}
}

function rejects(log: string, bracket: Bracket): boolean {
  return checkLog(log, {unit: 'v18', n: 1, bracket}).defects.length > 0
}

function mutantCase(bracket: Bracket, caught: string, missed: string, logs: Record<string, string>): Case {
  const caughtLog = rejects(logs[caught] ?? '', bracket)
  const missedLog = rejects(logs[missed] ?? '', bracket)
  const detail = `${bracket}-only rejects ${caught}: ${caughtLog}, rejects ${missed}: ${missedLog}`
  return {name: `mutant ${bracket}-only misses ${missed} only`, passed: caughtLog && !missedLog, detail}
}

function bracketCases(fixture: Fixture): Case[] {
  const planted = bracketPlants(fixture)
  const logs: Record<string, string> = {P1: planted[0]?.log ?? '', P2: planted[1]?.log ?? ''}
  const full = (log: string): boolean => rejects(log, 'both')
  return [
    {
      name: 'full checker rejects P1 and P2',
      passed: full(logs['P1'] ?? '') && full(logs['P2'] ?? ''),
      detail: 'both bracketing sides',
    },
    mutantCase('prev', 'P1', 'P2', logs),
    mutantCase('next', 'P2', 'P1', logs),
  ]
}

function runCli(args: string[]): Run {
  const done = spawnSync(process.execPath, ['--experimental-strip-types', import.meta.filename, ...args], {
    encoding: 'utf8',
  })
  return {code: done.status, out: done.stdout, err: done.stderr}
}

function fieldOf(value: unknown, key: string): unknown {
  return typeof value === 'object' && value !== null ? Reflect.get(value, key) : undefined
}

function summaryOf(out: string): {status: unknown; reason: unknown} {
  const last = out.trim().split('\n').pop() ?? ''
  try {
    const parsed: unknown = JSON.parse(last)
    return {status: fieldOf(parsed, 'status'), reason: fieldOf(parsed, 'reason')}
  } catch {
    return {status: null, reason: null}
  }
}

function cliCase(name: string, args: string[], want: CliWant): Case {
  const run = runCli(args)
  const summary = summaryOf(run.out)
  const same = run.code === want.code && summary.status === want.status && summary.reason === want.reason
  const detail = `exit ${run.code}, status ${summary.status}, reason ${summary.reason}`
  return {name: `cli ${name}`, passed: same && run.err.includes(want.err), detail}
}

function cliCases(fixture: Fixture): Case[] {
  const write = (name: string, text: string): string => {
    const path = join(fixture.dir, name)
    writeFileSync(path, text)
    return path
  }
  const planted = bracketPlants(fixture)
  const absent = controlHeader(fixture, join(fixture.dir, 'gone', 'control.sh'))
  const logs = {
    v18: write('v18.log', acceptedV18(fixture)),
    cas: write('cas.log', casLog(fixture)),
    p1: write('p1.log', planted[0]?.log ?? ''),
    p2: write('p2.log', planted[1]?.log ?? ''),
    gone: write('gone.log', v18Log(fixture, oneSample(good(1), good(3)), COLUMNS, absent)),
  }
  const pass: CliWant = {code: 0, status: 'pass', reason: null, err: ''}
  const usageWant = (err: string): CliWant => ({code: 2, status: null, reason: null, err})
  return [
    cliCase('accepts a valid v18 log', ['--n', '2', '--unit', 'v18', logs.v18], pass),
    cliCase('accepts a valid cas log', ['--n', '2', '--unit', 'cas', logs.cas], pass),
    cliCase('fails P1 with exit 1', ['--n', '1', '--unit', 'v18', logs.p1], {
      code: 1,
      status: 'fail',
      reason: 'kept-bracket',
      err: 'FAIL kept-bracket',
    }),
    cliCase('fails P2 with exit 1', ['--n', '1', '--unit', 'v18', logs.p2], {
      code: 1,
      status: 'fail',
      reason: 'kept-bracket',
      err: 'FAIL kept-bracket',
    }),
    cliCase('reports a shortfall as host-not-quiet', ['--n', '3', '--unit', 'v18', logs.v18], {
      code: 3,
      status: 'cannot-decide',
      reason: 'host-not-quiet',
      err: 'CANNOT-DECIDE: V-18.C12a: host-not-quiet',
    }),
    cliCase('reports an absent control script', ['--n', '1', '--unit', 'v18', logs.gone], {
      code: 3,
      status: 'cannot-decide',
      reason: 'control-script-absent',
      err: 'CANNOT-DECIDE',
    }),
    cliCase('rejects a missing --unit', ['--n', '2', logs.v18], usageWant('--unit is required')),
    cliCase('rejects a missing --n', ['--unit', 'v18', logs.v18], usageWant('--n is required')),
  ]
}

function selfTestCases(fixture: Fixture): Case[] {
  return [...acceptCases(fixture), ...plants(fixture).map(rejectCase), ...bracketCases(fixture), ...cliCases(fixture)]
}

function tryFixture(): Fixture | null {
  try {
    return makeFixture()
  } catch (error) {
    const detail = error instanceof Error ? error.message : String(error)
    process.stderr.write(`check.ts: cannot prepare the self-test fixture: ${detail}\n`)
    return null
  }
}

function selfTest(): number {
  const fixture = tryFixture()
  if (fixture === null) {
    return emitSummary({
      rig: 'C15.check.self-test',
      status: 'cannot-decide',
      reason: 'self-test-setup',
      metrics: {},
      thresholds: {},
      sut: {bin: null, rev: null},
    })
  }
  const cases = selfTestCases(fixture)
  rmSync(fixture.dir, {recursive: true, force: true})
  for (const item of cases) process.stdout.write(`${item.passed ? 'PASS' : 'FAIL'} ${item.name} (${item.detail})\n`)
  const failed = cases.filter((item) => !item.passed)
  const code = emitSummary({
    rig: 'C15.check.self-test',
    status: failed.length === 0 ? 'pass' : 'fail',
    reason: failed.length === 0 ? null : `${failed.length} self-test case(s) failed`,
    metrics: {cases: cases.length, passed: cases.length - failed.length},
    thresholds: {cases: cases.length},
    sut: {bin: null, rev: null},
  })
  return failed.length === 0 ? code : 1
}

function usage(message: string): number {
  process.stderr.write(`check.ts: ${message}\n${USAGE}\n`)
  return 2
}

function unitOf(text: string | undefined): Unit | null {
  return text === 'v18' || text === 'cas' ? text : null
}

type Args = {selfTest: boolean; n: string | undefined; unit: string | undefined; positionals: string[]}

function readArgs(): Args | string {
  try {
    const parsed = parseArgs({
      args: process.argv.slice(2),
      options: {n: {type: 'string'}, unit: {type: 'string'}, 'self-test': {type: 'boolean'}},
      allowPositionals: true,
    })
    return {
      selfTest: parsed.values['self-test'] === true,
      n: parsed.values.n,
      unit: parsed.values.unit,
      positionals: parsed.positionals,
    }
  } catch (error) {
    return error instanceof Error ? error.message : String(error)
  }
}

function main(): number {
  const args = readArgs()
  if (typeof args === 'string') return usage(args)
  if (args.selfTest) return selfTest()
  const unit = unitOf(args.unit)
  const n = Number(args.n)
  if (args.n === undefined) return usage('--n is required')
  if (unit === null) return usage('--unit is required and must be v18 or cas')
  if (!Number.isInteger(n) || n < 1) return usage('--n must be a positive integer')
  const [log, ...extra] = args.positionals
  if (log === undefined || extra.length > 0) return usage('exactly one log path is required')
  return checkFile(log, {unit, n, bracket: 'both'})
}

process.exitCode = main()
