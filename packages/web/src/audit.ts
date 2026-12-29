import axe from 'axe-core'
import type {Page} from 'playwright'

declare global {
  interface Window {
    axe: typeof axe
  }
}

export const WIDTHS = [1280, 360]
export const SCHEMES: ('light' | 'dark')[] = ['light', 'dark']

const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22a', 'wcag22aa']
const GATING = new Set(['serious', 'critical'])

export type Finding = {
  page: string
  width: number
  scheme: string
  rule: string
  impact: string
  gating: boolean
  targets: string[]
  said: string
}

export type Audit = {violations: Finding[]; incomplete: Finding[]; rules: Set<string>; schemesDiffer: boolean}

const evaluate = (page: Page) =>
  page.evaluate(async (tags) => {
    for (const details of document.querySelectorAll('details')) details.open = true
    const results = await window.axe.run(document, {runOnly: {type: 'tag', values: tags}})
    const brief = (list: typeof results.violations) =>
      list.map((result) => ({
        rule: result.id,
        impact: result.impact ?? 'unknown',
        targets: result.nodes.map((node) => node.target.join(' ')),
        said: result.nodes[0]?.failureSummary ?? result.help,
      }))
    return {
      violations: brief(results.violations),
      incomplete: brief(results.incomplete),
      rules: [...results.passes, ...results.violations, ...results.incomplete, ...results.inapplicable].map(
        (result) => result.id,
      ),
      ground: getComputedStyle(document.body).backgroundColor,
      styled: getComputedStyle(document.body).marginTop === '0px',
    }
  }, TAGS)

type Look = {width: number; scheme: 'light' | 'dark'}

const LOOKS: Look[] = WIDTHS.flatMap((width) => SCHEMES.map((scheme) => ({width, scheme})))

const looked = async (page: Page, name: string, look: Look) => {
  await page.setViewportSize({width: look.width, height: 800})
  await page.emulateMedia({colorScheme: look.scheme})
  const results = await evaluate(page)
  if (!results.styled) throw new Error(`${name}: the stylesheet was not applied`)
  const place = (list: typeof results.violations): Finding[] =>
    list.map((entry) => ({...entry, ...look, page: name, gating: GATING.has(entry.impact)}))
  return {
    violations: place(results.violations),
    incomplete: place(results.incomplete),
    rules: results.rules,
    ground: results.ground,
  }
}

export const audit = async (page: Page, name: string): Promise<Audit> => {
  await page.evaluate(axe.source)
  const seen: Awaited<ReturnType<typeof looked>>[] = []
  for (const look of LOOKS) seen.push(await looked(page, name, look))
  return {
    violations: seen.flatMap((entry) => entry.violations),
    incomplete: seen.flatMap((entry) => entry.incomplete),
    rules: new Set(seen.flatMap((entry) => entry.rules)),
    schemesDiffer: new Set(seen.map((entry) => entry.ground)).size === SCHEMES.length,
  }
}
