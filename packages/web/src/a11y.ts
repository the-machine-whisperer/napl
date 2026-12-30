import {mkdtempSync, readFileSync, rmSync} from 'node:fs'
import {tmpdir} from 'node:os'
import {join, resolve} from 'node:path'
import process from 'node:process'
import {fileURLToPath} from 'node:url'

import {chromium, type Browser, type Request, type Response} from 'playwright'

import {audit, SCHEMES, WIDTHS, type Audit, type Finding} from './audit.ts'
import {OWNER, ownerLink, provision, walk, type State} from './cases.ts'
import {control} from './control.ts'
import {served, template, unchecked} from './routes.ts'
import {executable, findTools, startStack, type Stack, type Tools} from './stack.ts'
import {cannotDecide, emit, type Verdict} from './summary.ts'

const REPO = fileURLToPath(new URL('../../../', import.meta.url))
const ROUTES = join(REPO, 'crates/napl-sync-api/src/web/mod.rs')
const PLANTED_ROUTE = 'GET /app/planted'
const NOT_COVERED = ['manual keyboard pass', 'manual screen-reader pass']

type Seen = {pages: Map<string, Audit>; covered: Set<string>}

const routesOf = (answer: Response): string[] => {
  const routes: string[] = []
  for (let request: Request | null = answer.request(); request !== null; request = request.redirectedFrom()) {
    routes.push(template(request.method(), request.url()))
  }
  return routes
}

const expected = (state: State, response: Response | null, body: string): response is Response =>
  response?.status() === state.status && body.includes(state.says)

const answeredAsSeeded = async (state: State): Promise<Response> => {
  const response = await state.open()
  const status = response?.status()
  const body = (await state.page.textContent('main')) ?? ''
  if (expected(state, response, body)) return response
  const got = `got ${String(status)}: ${body.slice(0, 300)}`
  throw new Error(`${state.name}: wanted ${state.status} saying "${state.says}", ${got}`)
}

const visitor =
  (seen: Seen) =>
  async (state: State): Promise<void> => {
    for (const route of routesOf(await answeredAsSeeded(state))) seen.covered.add(route)
    seen.pages.set(state.name, await audit(state.page, state.name))
  }

const lines = (title: string, findings: Finding[]): string[] => {
  const grouped = new Map<string, {finding: Finding; where: string[]}>()
  for (const finding of findings) {
    const key = `${finding.page}|${finding.rule}|${finding.targets.join(',')}`
    const group = grouped.get(key) ?? {finding, where: []}
    group.where.push(`${finding.width} ${finding.scheme}`)
    grouped.set(key, group)
  }
  return [...grouped.values()].map(
    ({finding, where}) =>
      `${title}: ${finding.page}: ${finding.rule} (${finding.impact}) at ${where.join(', ')}: ${finding.targets.join(' ; ')}: ${finding.said.replaceAll('\n', ' ')}`,
  )
}

const at = (findings: Finding[], width: number): Finding[] => findings.filter((finding) => finding.width === width)

const gatingOf = (findings: Finding[]): Finding[] => findings.filter((finding) => finding.gating)

const described = (found: Audit, width: number): string => {
  const violations = at(found.violations, width)
  return `${width}px ${gatingOf(violations).length} serious or critical, ${violations.length} violations, ${at(found.incomplete, width).length} incomplete`
}

const counted = (pages: Map<string, Audit>): Record<string, Record<string, number>> =>
  Object.fromEntries(
    [...pages].map(([name, found]) => [
      name,
      Object.fromEntries(WIDTHS.map((width) => [width, gatingOf(at(found.violations, width)).length])),
    ]),
  )

const report = (pages: Map<string, Audit>): void => {
  const audits = [...pages.values()]
  const findings = [
    ...lines(
      'violation',
      audits.flatMap((found) => found.violations),
    ),
    ...lines(
      'incomplete',
      audits.flatMap((found) => found.incomplete),
    ),
  ]
  const counts = [...pages].map(
    ([name, found]) => `page: ${name}: ${WIDTHS.map((width) => described(found, width)).join('; ')}`,
  )
  for (const line of [...findings, ...counts]) process.stdout.write(`${line}\n`)
}

const undecided = (audits: Audit[], controls: Record<string, boolean>): string | null => {
  const unreported = Object.keys(controls).filter((name) => !controls[name])
  const reasons: [boolean, string][] = [
    [unreported.length > 0, `control not reported: ${unreported.join(', ')}`],
    [audits.some((found) => !found.schemesDiffer), 'the dark scheme was not applied'],
    [audits.some((found) => !found.rules.has('target-size')), 'the WCAG 2.2 rules did not run'],
  ]
  const reason = reasons.find(([holds]) => holds)
  return reason === undefined ? null : `infra: ${reason[1]}`
}

const faulted = (gating: number, missing: string[]): string =>
  [
    ...(gating > 0 ? [`${gating} serious or critical violations`] : []),
    ...(missing.length > 0 ? [`pages without a check: ${missing.join(', ')}`] : []),
  ].join('; ')

const judge = (seen: Seen, routes: string[], controls: Record<string, boolean>): Verdict => {
  report(seen.pages)
  const audits = [...seen.pages.values()]
  const violations = audits.flatMap((found) => found.violations)
  const incomplete = audits.flatMap((found) => found.incomplete)
  const gating = gatingOf(violations).length
  const missing = unchecked(routes, seen.covered)
  const metrics = {
    pages: counted(seen.pages),
    schemes: SCHEMES,
    seriousOrCritical: gating,
    otherViolations: violations.length - gating,
    incomplete: [...new Set(incomplete.map((finding) => `${finding.page}: ${finding.rule}`))],
    routesUnchecked: missing,
    control: controls,
    notCovered: NOT_COVERED,
  }
  const reason = undecided(audits, controls)
  if (reason !== null) return cannotDecide(reason, metrics)
  const fault = faulted(gating, missing)
  return fault === '' ? {status: 'pass', reason: null, metrics} : {status: 'fail', reason: fault, metrics}
}

const checked = async (browser: Browser, server: string, tools: Tools, routes: string[]): Promise<Verdict> => {
  const scratch = mkdtempSync(join(tmpdir(), 'napl-a11y-'))
  let stack: Stack | null = null
  const stop = async (): Promise<void> => {
    await stack?.stop()
    rmSync(scratch, {recursive: true, force: true})
  }
  const interrupted = (): void => {
    void stop().finally(() => process.exit(3))
  }
  process.once('SIGINT', interrupted)
  process.once('SIGTERM', interrupted)
  try {
    const began = Date.now()
    stack = await startStack(server, tools, scratch)
    await provision(stack, 'p-a', OWNER)
    await provision(stack, 'p-empty', OWNER)
    const started = Date.now()
    await stack.seed(REPO)
    const seeded = Date.now()
    const link = await ownerLink(stack)
    const controls = await control(browser, stack.base, link)
    controls['a page without a check'] = unchecked([...routes, PLANTED_ROUTE], new Set(routes)).includes(PLANTED_ROUTE)
    const seen: Seen = {pages: new Map(), covered: new Set()}
    await walk(browser, stack, visitor(seen))
    process.stdout.write(
      `seconds: server ${(started - began) / 1000}, seeding ${(seeded - started) / 1000}, pages ${(Date.now() - seeded) / 1000}\n`,
    )
    return judge(seen, routes, controls)
  } catch (error) {
    return cannotDecide(`infra: ${error instanceof Error ? error.message.slice(0, 900) : String(error)}`)
  } finally {
    await stop()
    process.removeListener('SIGINT', interrupted)
    process.removeListener('SIGTERM', interrupted)
  }
}

const named = (): string | null => {
  const given = process.env.NAPL_SYNC_API_BIN ?? ''
  return given === '' ? null : resolve(process.env.INIT_CWD ?? process.cwd(), given)
}

const launched = async (): Promise<Browser | null> => {
  try {
    return await chromium.launch()
  } catch (error) {
    process.stderr.write(`${String(error)}\n`)
    return null
  }
}

const withTools = async (server: string, tools: Tools): Promise<Verdict> => {
  const routes = served(readFileSync(ROUTES, 'utf8'))
  if (routes === null) return cannotDecide('infra: the list of routes does not read')
  const browser = await launched()
  if (browser === null) return cannotDecide('tool-absent:chromium')
  try {
    return await checked(browser, server, tools, routes)
  } finally {
    await browser.close()
  }
}

const decide = async (server: string | null): Promise<Verdict> => {
  if (server === null || !executable(server)) return cannotDecide('sut-absent')
  const tools = await findTools()
  return 'missing' in tools ? cannotDecide(`tool-absent:${tools.missing}`) : withTools(server, tools)
}

const server = named()
emit(await decide(server), server)
