import type {Browser, BrowserContext, Page} from 'playwright'

import {audit, SCHEMES, WIDTHS} from './audit.ts'

type Fault = {name: string; rule: string; url: string; spoil: (body: string) => string}

const faults = (base: string): Fault[] => [
  {
    name: 'a missing label',
    rule: 'label',
    url: `${base}/app/approve`,
    spoil: (body) => body.replace(/<label for="code">[^<]*<\/label>/, ''),
  },
  {
    name: 'too little contrast',
    rule: 'color-contrast',
    url: `${base}/app/style.css`,
    spoil: (body) => `${body}\nbody { color: #777777; background: #888888; }\n`,
  },
]

const planted = async (page: Page, fault: Fault): Promise<void> => {
  await page.route(fault.url, async (route) => {
    const response = await route.fetch()
    await route.fulfill({response, body: fault.spoil(await response.text())})
  })
}

const reported = async (context: BrowserContext, base: string, fault: Fault): Promise<boolean> => {
  const page = await context.newPage()
  await planted(page, fault)
  await page.goto(`${base}/app/approve`)
  const found = await audit(page, fault.name)
  await page.close()
  const combinations = found.violations.filter((finding) => finding.gating && finding.rule === fault.rule)
  return combinations.length === WIDTHS.length * SCHEMES.length
}

export const control = async (browser: Browser, base: string, link: string): Promise<Record<string, boolean>> => {
  const context = await browser.newContext()
  const first = await context.newPage()
  await first.goto(link)
  await Promise.all([first.waitForNavigation(), first.click('main button')])
  await first.close()
  const seen: Record<string, boolean> = {}
  for (const fault of faults(base)) seen[fault.name] = await reported(context, base, fault)
  await context.close()
  return seen
}
