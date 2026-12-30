import type {Browser, Page, Response} from 'playwright'

import type {Stack} from './stack.ts'

export const OWNER = 'alice@example.org'
const NOBODY = 'nobody@example.org'
const NOTHING = '0'.repeat(64)
const WRONG_CODE = 'AAAA-AAAA'

export type State = {
  name: string
  status: number
  says: string
  page: Page
  open: () => Promise<Response | null>
}

export type Visit = (state: State) => Promise<void>

const member = (body: unknown, key: string): unknown =>
  typeof body === 'object' && body !== null ? Object.entries(body).find(([name]) => name === key)?.[1] : undefined

const text = (body: unknown, key: string): string => {
  const value = member(body, key)
  if (typeof value !== 'string') throw new Error(`no ${key} in ${JSON.stringify(body)}`)
  return value
}

const post = async (url: string, body: unknown, token?: string): Promise<unknown> => {
  const response = await fetch(url, {
    method: 'POST',
    headers: {
      'content-type': 'application/json',
      ...(token === undefined ? {} : {authorization: `Bearer ${token}`}),
    },
    body: JSON.stringify(body),
  })
  const answer: unknown = await response.json()
  if (!response.ok) throw new Error(`${url} answered ${response.status} ${JSON.stringify(answer)}`)
  return answer
}

const deviceCode = async (stack: Stack): Promise<{device: string; user: string}> => {
  const body = await post(`${stack.base}/v1/auth/device`, {client: 'napl-sync'})
  return {device: text(body, 'deviceCode'), user: text(body, 'userCode')}
}

const tokenFor = async (stack: Stack, principal: string): Promise<string> => {
  const {device, user} = await deviceCode(stack)
  await stack.operator(['approve', user, '--principal', principal])
  return text(await post(`${stack.base}/v1/auth/token`, {deviceCode: device}), 'accessToken')
}

const webLink = async (stack: Stack, token: string, project?: string): Promise<string> =>
  text(await post(`${stack.base}/v1/auth/web-links`, project === undefined ? {} : {project}, token), 'url')

export const ownerLink = async (stack: Stack): Promise<string> => webLink(stack, await tokenFor(stack, OWNER), 'p-a')

export const provision = async (stack: Stack, project: string, owner: string): Promise<void> => {
  await stack.operator(['provision', '--org', `org-${project}`, '--project', project, '--owner', owner])
}

const invitation = async (stack: Stack, project: string, owner: string): Promise<string> => {
  const said = await stack.operator([
    'provision',
    '--org',
    `org-${project}`,
    '--project',
    project,
    '--owner',
    owner,
    '--public-url',
    stack.base,
  ])
  const url = said.split('\n').at(-1) ?? ''
  if (!url.startsWith(stack.base)) throw new Error(`no invitation link in ${said}`)
  return url
}

const conflictsPredicted = async (stack: Stack, token: string): Promise<void> => {
  const deadline = Date.now() + 30_000
  for (;;) {
    const response = await fetch(`${stack.base}/v1/p/p-a/refs`, {headers: {authorization: `Bearer ${token}`}})
    const body: unknown = await response.json()
    if (JSON.stringify(body).includes('"conflicts/')) return
    if (Date.now() > deadline) throw new Error('no conflict was predicted')
    await new Promise((resolve) => setTimeout(resolve, 100))
  }
}

export const walk = async (browser: Browser, stack: Stack, visit: Visit): Promise<void> => {
  const token = await tokenFor(stack, OWNER)
  await conflictsPredicted(stack, token)
  const signedIn = await browser.newContext()
  const anonymous = await browser.newContext()
  const mine = await signedIn.newPage()
  const out = await anonymous.newPage()

  const get = (page: Page, name: string, path: string, status: number, says: string): Promise<void> =>
    visit({name, status, says, page, open: () => page.goto(new URL(path, stack.base).href)})
  const press = (page: Page, name: string, selector: string, status: number, says: string): Promise<void> =>
    visit({
      name,
      status,
      says,
      page,
      open: async () => {
        const [response] = await Promise.all([page.waitForNavigation(), page.click(selector)])
        return response
      },
    })
  const fromElsewhere = async (name: string, target: string, says: string): Promise<void> => {
    await out.goto(`${stack.elsewhere}?to=${encodeURIComponent(`${stack.base}${target}`)}`)
    await press(out, name, 'button', 403, says)
  }

  await get(out, 'sign-in needed', '/app', 401, 'napl-sync web')
  await get(out, 'approval, signed out', '/app/approve', 200, 'open the invitation link')
  await get(out, 'no such page', '/app/nope', 404, 'There is no page here.')
  await get(out, 'sign-in link that does not work', `/app/sign-in?token=${NOTHING}`, 400, 'used already')
  await get(out, 'invitation that does not work', `/app/approve?invitation=${NOTHING}`, 400, 'withdrawn')
  await get(out, 'not allowed', '/app/join', 405, 'does not take that kind of request')
  await fromElsewhere('cross-site sign-in refused', '/app/sign-in', 'cannot sign you in or out')
  await fromElsewhere('cross-site approval refused', '/app/approve', 'cannot sign anyone in')

  const known = await invitation(stack, 'p-two', OWNER)
  await get(out, 'invitation, sign in first', known, 200, 'First sign this browser in as')

  const frozen = await invitation(stack, 'p-frozen', 'erin@example.org')
  await stack.operator(['freeze', '--project', 'p-frozen'])
  await get(out, 'invitation, frozen project', frozen, 200, 'takes no changes')

  const unknown = await invitation(stack, 'p-join', 'carol@example.org')
  await get(out, 'invitation', unknown, 200, 'Sign in and join')
  await out.fill('#code', WRONG_CODE)
  await press(out, 'invitation, wrong code', 'main button', 400, 'wrong or has expired')
  await out.fill('#code', (await deviceCode(stack)).user)
  await press(out, 'invitation accepted', 'main button', 200, 'now signed in')

  const link = await webLink(stack, token, 'p-a')
  await get(mine, 'sign-in', link, 200, 'It works once')
  await press(mine, 'overview', 'main button', 200, 'Waiting on people')
  await get(mine, 'sign-in link used already', link, 400, 'used already')
  await get(mine, 'projects', '/app', 200, 'Your projects')
  await get(mine, 'spec', '/app/p/p-a/spec', 200, 'Say howdy.')
  await get(mine, 'diff', '/app/p/p-a/diff?from=branches%2Fmain&to=branches%2Ffeature', 200, 'Changed sentences')
  await get(mine, 'diff, one branch', '/app/p/p-a/diff?from=branches%2Fmain&to=branches%2Fmain', 200, 'Pick two')
  await get(mine, 'drift', '/app/p/p-a/drift', 200, 'Verdicts waiting for a direction')
  await get(mine, 'decisions', '/app/p/p-a/decisions', 200, 'Decisions, newest first')
  await get(mine, 'proposals', '/app/p/p-a/proposals', 200, 'p-warm')
  await get(mine, 'conflicts', '/app/p/p-a/conflicts', 200, 'against main')
  await get(mine, 'overview, no branch', '/app/p/p-empty', 200, 'No branch has been pushed')
  await get(mine, 'spec, no branch', '/app/p/p-empty/spec', 200, 'No branch has been pushed')
  await get(mine, 'proposals, none', '/app/p/p-empty/proposals', 200, 'No approved proposal')
  await get(mine, 'conflicts, none', '/app/p/p-empty/conflicts', 200, 'No conflict is predicted')
  await get(mine, 'no such project', '/app/p/p-nope', 404, 'There is no such project')
  await get(mine, 'no such branch', '/app/p/p-a/spec?ref=branches%2Fnope', 404, 'no branch of that name')
  await provision(stack, 'p-halted', OWNER)
  await stack.operator(['suspend', '--project', 'p-halted'])
  await get(mine, 'project suspended', '/app/p/p-halted', 403, 'has suspended this project')

  await get(mine, 'approval', '/app/approve', 200, 'signs a terminal in')
  await visit({
    name: 'approval, no code',
    status: 400,
    says: 'Enter the code your terminal printed.',
    page: mine,
    open: async () => {
      const [response] = await Promise.all([
        mine.waitForNavigation(),
        mine.evaluate(() => document.querySelector<HTMLFormElement>('main form')?.submit()),
      ])
      return response
    },
  })
  await mine.fill('#code', WRONG_CODE)
  await press(mine, 'approval, wrong code', 'main button', 400, 'wrong or has expired')
  await mine.fill('#code', (await deviceCode(stack)).user)
  await press(mine, 'approval done', 'main button', 200, 'now signed in')
  await get(mine, 'invitation, signed in', known, 200, 'Leave the code empty')
  await press(mine, 'joined', 'main button', 200, 'You are now')
  await get(mine, 'projects again', '/app', 200, 'Your projects')
  await press(mine, 'signed out', 'header button', 200, 'The link works once')

  const stranger = await webLink(stack, await tokenFor(stack, NOBODY))
  await mine.goto(stranger)
  await press(mine, 'projects, none', 'main button', 200, 'not a member of any project')

  await signedIn.close()
  await anonymous.close()
}
