import {spawn} from 'node:child_process'
import {existsSync, readFileSync} from 'node:fs'
import {record, type Json} from '../version-skew-lib.ts'

const WAIT_MILLIS = 90_000
const HARNESS_WORDS = ['claude', 'codex', 'copilot', 'cursor-agent', 'gemini']

export type Presence = {kind: 'free'} | {kind: 'marked'; markers: Record<string, string>} | {kind: 'ancestor'}

export type Session = {
  send: (message: Json) => void
  next: (matches: (message: Json) => boolean) => Promise<Json>
  treeNamesHarness: () => boolean
  close: () => Promise<void>
}

export type Launch = {
  napl: string
  command: 'lsp' | 'mcp'
  cwd: string
  env: Record<string, string>
  presence: Presence
  pidFile: string
}

const HOLD = '"$@"; exec sleep 600 >/dev/null 2>&1'
const STAY = 'echo $$ >"$1"; shift; exec "$@"'
const UNDER_CLAUDE = 'echo $$ >"$1"; shift; exec -a claude bash -c \'"$0" "$@"; exit "$?"\' "$@"'

function frame(message: Json): string {
  const body = JSON.stringify(message)
  return `Content-Length: ${Buffer.byteLength(body)}\r\n\r\n${body}`
}

function framed(buffer: Buffer): {messages: string[]; rest: Buffer} {
  const messages: string[] = []
  let rest = buffer
  for (;;) {
    const end = rest.indexOf('\r\n\r\n')
    const length = end < 0 ? null : /content-length: *(\d+)/i.exec(rest.subarray(0, end).toString())
    if (!length || rest.length < end + 4 + Number(length[1])) return {messages, rest}
    messages.push(rest.subarray(end + 4, end + 4 + Number(length[1])).toString())
    rest = rest.subarray(end + 4 + Number(length[1]))
  }
}

function lined(buffer: Buffer): {messages: string[]; rest: Buffer} {
  const end = buffer.lastIndexOf('\n')
  if (end < 0) return {messages: [], rest: buffer}
  const messages = buffer
    .subarray(0, end)
    .toString()
    .split('\n')
    .filter((line) => line.trim() !== '')
  return {messages, rest: buffer.subarray(end + 1)}
}

function ancestorsNameHarness(pid: number): boolean {
  let current = pid
  for (let step = 0; step < 64 && current > 1; step += 1) {
    const stat = `/proc/${current}/stat`
    if (!existsSync(stat)) return false
    const source = readFileSync(stat, 'utf8')
    const parent = Number(source.slice(source.lastIndexOf(')') + 2).split(' ')[1])
    if (current !== pid) {
      const words = readFileSync(`/proc/${current}/cmdline`, 'utf8').split('\0').slice(0, 2)
      const comm = readFileSync(`/proc/${current}/comm`, 'utf8').trim()
      if ([comm, ...words].some((word) => HARNESS_WORDS.includes(word.split('/').pop() ?? ''))) return true
    }
    current = parent
  }
  return false
}

export function open(launch: Launch): Session {
  const markers = launch.presence.kind === 'marked' ? launch.presence.markers : {}
  const env = Object.entries({...launch.env, ...markers}).map(([name, value]) => `${name}=${value}`)
  const script = launch.presence.kind === 'ancestor' ? UNDER_CLAUDE : STAY
  const detached = ['setsid', '-f', 'env', '-i', ...env, 'bash', '-c', script, 'launch', launch.pidFile]
  const child = spawn('sh', ['-c', HOLD, 'hold', ...detached, launch.napl, launch.command], {
    cwd: launch.cwd,
    stdio: ['pipe', 'pipe', 'pipe'],
  })
  const inbox: Json[] = []
  const waiting: {matches: (message: Json) => boolean; take: (message: Json) => void; drop: () => void}[] = []
  let ended = false
  let buffer: Buffer = Buffer.alloc(0)
  let said = ''
  const deliver = (message: Json) => {
    const at = waiting.findIndex((one) => one.matches(message))
    if (at < 0) inbox.push(message)
    else waiting.splice(at, 1)[0]?.take(message)
  }
  child.stdout.on('data', (chunk: Buffer) => {
    const read = (launch.command === 'lsp' ? framed : lined)(Buffer.concat([buffer, chunk]))
    buffer = read.rest
    for (const source of read.messages) deliver(record(JSON.parse(source)))
  })
  child.stderr.on('data', (chunk: Buffer) => {
    said = `${said}${chunk}`.slice(-400)
  })
  child.stdin.on('error', () => undefined)
  const holder = () => void child.kill('SIGKILL')
  process.once('exit', holder)
  const gone = new Promise<void>((resolve) =>
    child.stdout.on('end', () => {
      ended = true
      for (const one of waiting.splice(0)) one.drop()
      resolve()
    }),
  )
  const pid = () => (existsSync(launch.pidFile) ? Number(readFileSync(launch.pidFile, 'utf8').trim()) : 0)
  return {
    send: (message) => {
      child.stdin.write(launch.command === 'lsp' ? frame(message) : `${JSON.stringify(message)}\n`)
    },
    next: (matches) =>
      new Promise((resolve, reject) => {
        const at = inbox.findIndex(matches)
        if (at >= 0) return resolve(record(inbox.splice(at, 1)[0]))
        const silent = () => reject(new Error(`infra: napl ${launch.command} did not answer: ${said}`))
        if (ended) return silent()
        const timer = setTimeout(silent, WAIT_MILLIS)
        waiting.push({
          matches,
          take: (message) => {
            clearTimeout(timer)
            resolve(message)
          },
          drop: () => {
            clearTimeout(timer)
            silent()
          },
        })
      }),
    treeNamesHarness: () => ancestorsNameHarness(pid()),
    close: async () => {
      child.stdin.end()
      const timer = setTimeout(() => {
        if (pid() > 1) process.kill(pid(), 'SIGKILL')
      }, 20_000)
      await gone
      clearTimeout(timer)
      holder()
      process.off('exit', holder)
    },
  }
}
