type Status = 'pass' | 'fail' | 'cannot-decide'

type Fields = Record<string, unknown>

type Verdict = {ok: true; rig: string; status: Status; exitCode: number} | {ok: false; errors: string[]}

type Parsed = {ok: true; fields: Fields} | {ok: false; errors: string[]}

type Rule = {message: string; accepts: (fields: Fields) => boolean}

type Options = {selfTest: boolean; expectExit: number | null}

type Case =
  | {name: string; text: string; expectExit: number | null; accept: true; exitCode: number}
  | {name: string; text: string; expectExit: number | null; accept: false; error: string}

const EXIT_CODES: Record<Status, number> = {pass: 0, fail: 1, 'cannot-decide': 3}

const TOP_KEYS = ['v', 'rig', 'status', 'reason', 'metrics', 'thresholds', 'sut', 'seed']

const SUT_KEYS = ['bin', 'rev']

const GIT_SHA = /^[0-9a-f]{7,40}$/

const REASONS = [
  'sut-absent',
  'not-built',
  'tool-absent:node',
  'infra',
  'n-mismatch',
  'corpus-undersized',
  'rules-protocol',
  'host-not-quiet',
  'net-assert-control-unflagged',
  'reference-absent',
  'vacuous-run',
]

const USAGE = 'usage: check-summary.ts [--self-test] [--expect-exit <code>]  (reads one summary line on stdin)'

const BASE_LINE: Fields = {
  v: 1,
  rig: 'V-12',
  status: 'cannot-decide',
  reason: 'not-built',
  metrics: {},
  thresholds: {},
  sut: {bin: null, rev: null},
  seed: null,
}

function isRecord(value: unknown): value is Fields {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function isStatus(value: unknown): value is Status {
  return value === 'pass' || value === 'fail' || value === 'cannot-decide'
}

function isNonEmptyString(value: unknown): value is string {
  return typeof value === 'string' && value.length > 0
}

function isGitSha(value: unknown): boolean {
  return typeof value === 'string' && GIT_SHA.test(value)
}

const FIELD_RULES: Rule[] = [
  {message: 'v: must be the integer 1', accepts: (fields) => fields.v === 1},
  {message: 'rig: must be a non-empty string', accepts: (fields) => isNonEmptyString(fields.rig)},
  {message: 'status: must be "pass", "fail" or "cannot-decide"', accepts: (fields) => isStatus(fields.status)},
  {
    message: 'reason: must be a non-empty string or null',
    accepts: (fields) => fields.reason === null || isNonEmptyString(fields.reason),
  },
  {
    message: 'reason: required unless status is "pass"',
    accepts: (fields) => fields.reason !== null || fields.status === 'pass',
  },
  {message: 'metrics: must be an object', accepts: (fields) => isRecord(fields.metrics)},
  {message: 'thresholds: must be an object', accepts: (fields) => isRecord(fields.thresholds)},
  {
    message: 'seed: must be an integer or null',
    accepts: (fields) => fields.seed === null || Number.isInteger(fields.seed),
  },
]

const SUT_RULES: Rule[] = [
  {
    message: 'sut.bin: must be a non-empty path string or null',
    accepts: (fields) => fields.bin === null || isNonEmptyString(fields.bin),
  },
  {
    message: 'sut.rev: must be a lowercase hex git sha of 7 to 40 digits or null',
    accepts: (fields) => fields.rev === null || isGitSha(fields.rev),
  },
]

function applyRules(rules: Rule[], fields: Fields): string[] {
  return rules.filter((rule) => !rule.accepts(fields)).map((rule) => rule.message)
}

function checkKeys(fields: Fields, expected: string[], label: string): string[] {
  const missing = expected.filter((key) => !Object.hasOwn(fields, key)).map((key) => `${label}: missing key "${key}"`)
  const extra = Object.keys(fields)
    .filter((key) => !expected.includes(key))
    .map((key) => `${label}: unknown key "${key}"`)
  return [...missing, ...extra]
}

function checkSut(sut: unknown): string[] {
  if (!isRecord(sut)) {
    return ['sut: must be an object']
  }
  return [...checkKeys(sut, SUT_KEYS, 'sut'), ...applyRules(SUT_RULES, sut)]
}

function checkFields(fields: Fields): string[] {
  const keyErrors = checkKeys(fields, TOP_KEYS, 'summary')
  return keyErrors.length > 0 ? keyErrors : [...applyRules(FIELD_RULES, fields), ...checkSut(fields.sut)]
}

function singleLine(text: string): string | null {
  const body = text.endsWith('\n') ? text.slice(0, -1) : text
  return body.includes('\n') ? null : body
}

function parseJson(line: string): unknown {
  try {
    const value: unknown = JSON.parse(line)
    return value
  } catch {
    return undefined
  }
}

function parseFields(text: string): Parsed {
  const line = singleLine(text)
  if (line === null) {
    return {ok: false, errors: ['input: expected exactly one line of JSON, found more than one']}
  }
  const value = parseJson(line)
  if (!isRecord(value)) {
    return {ok: false, errors: ['input: the line is not a JSON object']}
  }
  return {ok: true, fields: value}
}

function verdictOf(fields: Fields): Verdict {
  const errors = checkFields(fields)
  const {rig, status} = fields
  if (errors.length === 0 && isStatus(status) && typeof rig === 'string') {
    return {ok: true, rig, status, exitCode: EXIT_CODES[status]}
  }
  return {ok: false, errors}
}

function validate(text: string, expectExit: number | null): Verdict {
  const parsed = parseFields(text)
  const verdict = parsed.ok ? verdictOf(parsed.fields) : parsed
  if (verdict.ok && expectExit !== null && expectExit !== verdict.exitCode) {
    return {
      ok: false,
      errors: [
        `exit code mismatch: the rig exited ${expectExit}, status "${verdict.status}" requires ${verdict.exitCode}`,
      ],
    }
  }
  return verdict
}

function encodeLine(overrides: Fields): string {
  return `${JSON.stringify({...BASE_LINE, ...overrides})}\n`
}

function accepted(name: string, text: string, exitCode: number, expectExit: number | null = null): Case {
  return {name, text, expectExit, accept: true, exitCode}
}

function rejected(name: string, text: string, error: string, expectExit: number | null = null): Case {
  return {name, text, expectExit, accept: false, error}
}

function reasonCases(): Case[] {
  return REASONS.map((reason) =>
    accepted(`reason ${reason}`, encodeLine({status: 'cannot-decide', reason}), EXIT_CODES['cannot-decide']),
  )
}

function selfTestCases(): Case[] {
  const passLine = encodeLine({
    status: 'pass',
    reason: null,
    metrics: {commit_p95_ms: 41.5},
    thresholds: {commit_p95_ms: 200},
    sut: {bin: '/work/napl', rev: '4cda05c'},
    seed: 7,
  })
  const failLine = encodeLine({status: 'fail', reason: 'commit_p95_ms 412 above 200', seed: 7})
  return [
    accepted('pass with metrics, sut and seed', passLine, 0),
    accepted('fail with a reason', failLine, 1),
    accepted('cannot-decide with nulls', encodeLine({}), 3),
    accepted('expect-exit 0 matches pass', passLine, 0, 0),
    accepted('expect-exit 1 matches fail', failLine, 1, 1),
    accepted('expect-exit 3 matches cannot-decide', encodeLine({}), 3, 3),
    accepted('sut.rev of 40 hex digits', encodeLine({sut: {bin: null, rev: 'a'.repeat(40)}}), 3),
    ...reasonCases(),
    rejected('missing v', encodeLine({v: undefined}), 'missing key "v"'),
    rejected('bad status', encodeLine({status: 'passed'}), 'status: must be'),
    rejected('reason null with fail', encodeLine({status: 'fail', reason: null}), 'reason: required'),
    rejected('two lines', `${passLine}${passLine}`, 'exactly one line'),
    rejected('non-JSON', 'cannot-decide: not-built\n', 'not a JSON object'),
    rejected('extra top-level key', encodeLine({extra: 1}), 'unknown key "extra"'),
    rejected('extra sut key', encodeLine({sut: {bin: null, rev: null, extra: 1}}), 'sut: unknown key "extra"'),
    rejected('sut.rev in upper case', encodeLine({sut: {bin: null, rev: 'ABCDEF1'}}), 'sut.rev: must be'),
    rejected('sut.rev of 41 hex digits', encodeLine({sut: {bin: null, rev: 'a'.repeat(41)}}), 'sut.rev: must be'),
    rejected('sut.rev of 6 hex digits', encodeLine({sut: {bin: null, rev: 'abcdef'}}), 'sut.rev: must be'),
    rejected('expect-exit 0 against fail', failLine, 'exit code mismatch', 0),
    rejected('expect-exit 3 against pass', passLine, 'exit code mismatch', 3),
  ]
}

function judgeAccepted(name: string, expected: number, verdict: Verdict): string | null {
  if (!verdict.ok) {
    return `${name}: rejected a valid line: ${verdict.errors.join('; ')}`
  }
  return verdict.exitCode === expected ? null : `${name}: derived exit ${verdict.exitCode}, expected ${expected}`
}

function judgeRejected(name: string, wanted: string, verdict: Verdict): string | null {
  if (verdict.ok) {
    return `${name}: accepted an invalid line`
  }
  const matched = verdict.errors.some((error) => error.includes(wanted))
  return matched ? null : `${name}: rejected for the wrong reason: ${verdict.errors.join('; ')}`
}

function judgeCase(testCase: Case): string | null {
  const verdict = validate(testCase.text, testCase.expectExit)
  return testCase.accept
    ? judgeAccepted(testCase.name, testCase.exitCode, verdict)
    : judgeRejected(testCase.name, testCase.error, verdict)
}

function selfTest(): number {
  const cases = selfTestCases()
  const failures = cases.map(judgeCase).filter((failure) => failure !== null)
  for (const failure of failures) {
    process.stderr.write(`self-test: ${failure}\n`)
  }
  const valid = cases.filter((testCase) => testCase.accept).length
  const passed = failures.length === 0
  const outcome = passed ? 'ok' : 'FAILED'
  process.stdout.write(
    `self-test: ${outcome}: ${valid} valid lines accepted (${REASONS.length} reasons), ${cases.length - valid} invalid lines rejected\n`,
  )
  return passed ? 0 : 1
}

function parseNone(text: string): Options | null {
  return text === '' ? {selfTest: false, expectExit: null} : null
}

function parseSelfTest(text: string): Options | null {
  return text === '--self-test' ? {selfTest: true, expectExit: null} : null
}

function parseExpectExit(text: string): Options | null {
  const match = /^--expect-exit (\d{1,3})$/.exec(text)
  return match === null ? null : {selfTest: false, expectExit: Number(match[1])}
}

function parseOptions(argv: string[]): Options | null {
  const text = argv.join(' ')
  const parsers = [parseNone, parseSelfTest, parseExpectExit]
  return parsers.map((parse) => parse(text)).find((options) => options !== null) ?? null
}

async function readStdin(): Promise<string> {
  process.stdin.setEncoding('utf8')
  let text = ''
  for await (const chunk of process.stdin) {
    text += chunk
  }
  return text
}

function reject(messages: string[]): number {
  for (const message of messages) {
    process.stderr.write(`${message}\n`)
  }
  return 1
}

function check(text: string, expectExit: number | null): number {
  const verdict = validate(text, expectExit)
  if (!verdict.ok) {
    return reject(verdict.errors.map((error) => `invalid summary line: ${error}`))
  }
  process.stdout.write(`ok rig=${verdict.rig} status=${verdict.status} exit=${verdict.exitCode}\n`)
  return 0
}

async function main(): Promise<number> {
  const options = parseOptions(process.argv.slice(2))
  if (options === null) {
    process.stderr.write(`${USAGE}\n`)
    return 2
  }
  return options.selfTest ? selfTest() : check(await readStdin(), options.expectExit)
}

process.exitCode = await main()
