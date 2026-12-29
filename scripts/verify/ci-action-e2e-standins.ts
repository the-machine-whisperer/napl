import {spawn} from 'node:child_process'
import {appendFileSync, linkSync, readFileSync, writeFileSync} from 'node:fs'
import {basename, join} from 'node:path'
import {createInterface} from 'node:readline'

import {fieldsOf, listOf, textOf, type Fields} from './ci-action-e2e-workflow.ts'

export const RELEASE_TAG = 'v1.2.3'
export const RELEASE_URL = `https://github.com/conciv-dev/napl/releases/download/${RELEASE_TAG}/`
export const PLATFORM = 'x86_64-unknown-linux-gnu'
export const BOT_MARK = 'Bot'

const [tool = '', ...args] = process.argv.slice(2)
const dir = process.env.STANDIN_DIR ?? ''

const after = (flag: string): string => args[args.indexOf(flag) + 1] ?? ''

const readState = (): Fields => fieldsOf(JSON.parse(readFileSync(join(dir, 'github.json'), 'utf8')))

const refuse = (message: string): never => {
  process.stderr.write(`${basename(dir)} stand-in ${tool}: ${message}\n`)
  process.exit(1)
}

const permissionOf = (token: string): string => {
  const line = readFileSync(join(dir, 'tokens'), 'utf8')
    .split('\n')
    .find((entry) => entry.startsWith(`${token} `))
  if (line === undefined) return refuse('HTTP 401 bad credentials')
  return textOf(fieldsOf(JSON.parse(line.slice(token.length + 1)))['pull-requests'])
}

const answer = (body: unknown): void => {
  process.stdout.write(`${JSON.stringify(body)}\n`)
}

const github = (): void => {
  appendFileSync(join(dir, 'gh-calls'), `${args.join(' ')}\n`)
  if (process.env.PUSH_TOKEN !== undefined) appendFileSync(join(dir, 'gh-leaks'), 'PUSH_TOKEN\n')
  if (args[0] !== 'api') refuse(`unknown command ${args.join(' ')}`)
  const method = args.includes('--method') ? after('--method') : 'GET'
  const path = args.find((arg) => arg.startsWith('repos/')) ?? ''
  const allowed = permissionOf(process.env.GH_TOKEN ?? '')
  if (method === 'GET' ? allowed !== 'read' && allowed !== 'write' : allowed !== 'write')
    refuse(`HTTP 403 ${method} ${path} with pull-requests: ${allowed || 'none'}`)
  const state = readState()
  const comments = listOf(state.comments).map(fieldsOf)
  const listed = /^repos\/o\/r\/pulls\?(.*)$/.exec(path)
  const issue = /^repos\/o\/r\/issues\/(\d+)\/comments$/.exec(path)
  const one = /^repos\/o\/r\/issues\/comments\/(\d+)$/.exec(path)
  if (method === 'GET' && listed !== null) {
    const query = new URLSearchParams(listed[1])
    return answer(listOf(state.pulls).filter((pull) => textOf(fieldsOf(fieldsOf(pull).base).ref) === query.get('base')))
  }
  if (method === 'GET' && issue !== null)
    return answer(comments.filter((comment) => comment.issue === Number(issue[1])))
  const file = after('-F').replace(/^body=@/, '')
  const body = readFileSync(file, 'utf8')
  if (method === 'POST' && issue !== null)
    comments.push({id: 100 + comments.length, issue: Number(issue[1]), user: {type: BOT_MARK}, body})
  else if (method === 'PATCH' && one !== null) {
    const found = comments.find((comment) => comment.id === Number(one[1]))
    if (found === undefined) refuse(`HTTP 404 ${path}`)
    else found.body = body
  } else refuse(`HTTP 404 ${method} ${path}`)
  writeFileSync(join(dir, 'github.json'), JSON.stringify({...state, comments}))
  answer({})
}

const download = (): void => {
  const url = args.at(-1) ?? ''
  if (!url.startsWith(RELEASE_URL)) refuse(`no such release asset ${url}`)
  linkSync(join(dir, 'release', url.slice(RELEASE_URL.length)), after('-o'))
}

const install = (): void => {
  appendFileSync(join(dir, 'npm-calls'), `${args.join(' ')}\n`)
}

const sync = (): void => {
  const seen = [args.join(' '), process.env.NAPL_SYNC_TOKEN ?? 'unset', process.env.NAPL_SYNC_SERVER ?? 'unset']
  appendFileSync(join(dir, 'sync-calls'), `${seen.join('|')}\n`)
}

const agent = async (): Promise<void> => {
  appendFileSync(join(dir, 'agent-calls'), `${args.join(' ')}\n`)
  if ((process.env.ANTHROPIC_API_KEY ?? '') === '') refuse('no model key')
  const allowed = after('--allowedTools').split(',')
  const server = fieldsOf(fieldsOf(JSON.parse(readFileSync(after('--mcp-config'), 'utf8')).mcpServers).napl)
  const prompt = readFileSync(0, 'utf8')
  const paths = prompt.slice(prompt.indexOf('Changed files:\n') + 'Changed files:\n'.length)
  const child = spawn(textOf(server.command), listOf(server.args).map(textOf), {stdio: ['pipe', 'pipe', 'inherit']})
  const replies = createInterface({input: child.stdout})[Symbol.asyncIterator]()
  const call = async (name: string, given: Fields): Promise<Fields> => {
    if (!allowed.includes(`mcp__napl__${name}`)) refuse(`the step does not allow ${name}`)
    const request = {jsonrpc: '2.0', id: 1, method: 'tools/call', params: {name, arguments: given}}
    child.stdin.write(`${JSON.stringify(request)}\n`)
    const reply = await replies.next()
    return fieldsOf(fieldsOf(fieldsOf(JSON.parse(String(reply.value))).result).structuredContent)
  }
  const bundle = await call('napl_drift_bundle', {scope: {paths: paths.split('\n').filter(Boolean)}})
  const items = listOf(bundle.items).map(fieldsOf)
  if (items.length === 0) refuse(`the bundle holds no sentence: ${JSON.stringify(bundle)}`)
  const verdicts = items.map((item, at) => ({
    sentenceRef: item.sentenceRef,
    verdict: at === 0 ? 'code-deviates' : 'consistent',
    evidence: 'read',
  }))
  const recorded = await call('napl_drift_verdict', {
    bundleId: bundle.bundleId,
    judge: {harness: 'stand-in'},
    verdicts,
  })
  appendFileSync(join(dir, 'verdicts'), `${textOf(recorded.recorded)}\n`)
  child.stdin.end()
}

const TOOLS: Record<string, () => void | Promise<void>> = {
  gh: github,
  curl: download,
  npm: install,
  claude: agent,
  'napl-sync': sync,
}

if (process.argv[1]?.endsWith('ci-action-e2e-standins.ts')) await (TOOLS[tool] ?? (() => refuse('unknown stand-in')))()
