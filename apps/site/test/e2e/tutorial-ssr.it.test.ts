import {describe, inject, it} from 'vitest'
import {expect} from 'playwright/test'

const E2E_ORIGIN = inject('e2eOrigin')

const fetchRaw = async (path: string): Promise<{status: number; html: string}> => {
  const response = await fetch(`${E2E_ORIGIN}${path}`, {headers: {accept: 'text/html'}})
  return {status: response.status, html: await response.text()}
}

const extractSection = (html: string, pattern: RegExp, label: string): string => {
  const match = pattern.exec(html)
  if (match === null || match[1] === undefined) throw new Error(`could not locate the ${label} in the server response`)
  return match[1]
}

const articleMarkup = (html: string): string =>
  extractSection(html, /<article\b[^>]*>([\s\S]*?)<\/article>/, 'rendered article markup')

const hydrationPayload = (html: string): string =>
  extractSection(
    html,
    /<script\b[^>]*\bdata-tsr-stream-part\b[^>]*>([\s\S]*?)<\/script>/,
    'serialized hydration payload',
  )

describe('tutorial server-rendered direct load, without hydration', () => {
  it('renders the lesson heading and prose into the article, not only into the hydration payload', async () => {
    const {status, html} = await fetchRaw('/tutorial/frontmatter')
    expect(status).toBe(200)
    expect(html).toMatch(/<h1[^>]*>Make it parse<\/h1>/)

    const article = articleMarkup(html)
    const payload = hydrationPayload(html)

    expect(article).toContain('YAML has rules')
    expect(payload).not.toContain('YAML has rules')
  })

  it('answers an unknown lesson with a server-rendered 404', async () => {
    const {status, html} = await fetchRaw('/tutorial/does-not-exist')
    expect(status).toBe(404)
    expect(html).toContain('Page Not Found')
  })
})
