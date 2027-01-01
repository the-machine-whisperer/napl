import {mkdirSync} from 'node:fs'
import {join} from 'node:path'
import {pathToFileURL} from 'node:url'
import {list, put, run, text, Undecided, type Env, type Ran} from './rig.ts'

export type Call = {name: string; arg: string | number; is: string | number | null; has: string | null}

const SOURCES: Record<string, string> = {
  shipping: 'src/shipping.ts',
  vat: 'src/tax.ts',
  greet: 'crates/greeting/src/api.rs',
  farewell: 'crates/farewell/src/api.rs',
  shout: 'crates/shout/src/api.rs',
}

const CRATES = [
  {name: 'greeting', needs: []},
  {name: 'farewell', needs: []},
  {name: 'shout', needs: ['greeting']},
]

const LOADER = `
const [calls] = process.argv.slice(1).map((given) => JSON.parse(given))
const answers = []
for (const {file, name, arg} of calls) answers.push(String((await import(file))[name](arg)))
process.stdout.write('\\0' + answers.join('\\0'))
`

export function compiler(env: Env): Env {
  const held = process.env['RUSTUP_HOME'] ?? join(process.env['HOME'] ?? '', '.rustup')
  const toolchain = process.env['RUSTUP_TOOLCHAIN']
  return {...env, RUSTUP_HOME: held, ...(toolchain ? {RUSTUP_TOOLCHAIN: toolchain} : {})}
}

function failed(ran: Ran): string {
  return `exit ${ran.code} ${ran.signal ?? ''} ${ran.err.trim().slice(0, 600)}`
}

async function typescript(workspace: string, env: Env, calls: Call[]): Promise<string[] | string> {
  const asked = calls.map(({name, arg}) => ({
    file: pathToFileURL(join(workspace, SOURCES[name] ?? '')).href,
    name,
    arg,
  }))
  const flags = ['--experimental-strip-types', '--no-warnings', '--input-type=module', '-e', LOADER]
  const ran = await run(process.execPath, [...flags, JSON.stringify(asked)], {cwd: workspace, env})
  return ran.code === 0 ? ran.out.split('\0').slice(1) : failed(ran)
}

async function rust(workspace: string, env: Env, calls: Call[], scratch: string): Promise<string[] | string> {
  mkdirSync(scratch, {recursive: true})
  const library = (name: string) => join(scratch, `lib${name}.rlib`)
  const linked = (names: string[]) => names.flatMap((name) => ['--extern', `${name}=${library(name)}`])
  const built = (args: string[]) =>
    run('rustc', ['--edition', '2021', '-C', 'debuginfo=0', ...args], {cwd: scratch, env: compiler(env)})
  for (const {name, needs} of CRATES) {
    const source = join(scratch, `${name}.rs`)
    const api = JSON.stringify(join(workspace, 'crates', name, 'src/api.rs'))
    put(source, `#[path = ${api}]\npub mod api;\n`)
    const ran = await built([
      '--crate-type',
      'rlib',
      '--crate-name',
      name,
      '-o',
      library(name),
      ...linked(needs),
      source,
    ])
    if (ran.code !== 0) return failed(ran)
  }
  const crate = (name: string) => SOURCES[name]?.split('/')[1] ?? ''
  const lines = calls.map(({name, arg}) => `    print!("\\0{}", ${crate(name)}::api::${name}(${JSON.stringify(arg)}));`)
  put(join(scratch, 'check.rs'), `fn main() {\n${lines.join('\n')}\n}\n`)
  const program = join(scratch, 'check')
  const names = CRATES.map(({name}) => name)
  const ran = await built(['-o', program, '-L', scratch, ...linked(names), join(scratch, 'check.rs')])
  if (ran.code !== 0) return failed(ran)
  const answered = await run(program, [], {cwd: scratch, env})
  return answered.code === 0 ? answered.out.split('\0').slice(1) : failed(answered)
}

export function codeChecks(value: unknown, task: string): Call[] {
  return list(value).map((entry) => {
    const [name, arg, wanted] = list(entry)
    const known = typeof name === 'string' && name in SOURCES
    if (!known || (typeof arg !== 'string' && typeof arg !== 'number')) {
      throw new Undecided('reference-absent', `task ${task} names no usable code check: ${JSON.stringify(entry)}`)
    }
    const exact = typeof wanted === 'string' || typeof wanted === 'number' ? wanted : null
    const has = typeof wanted === 'object' && wanted !== null && 'has' in wanted ? text(wanted.has) : null
    return {name, arg, is: exact, has}
  })
}

export async function checkCode(workspace: string, env: Env, asked: Call[], scratch: string): Promise<string[]> {
  const compiled = asked.some((call) => SOURCES[call.name]?.endsWith('.rs'))
  const answers = compiled ? await rust(workspace, env, asked, scratch) : await typescript(workspace, env, asked)
  if (typeof answers === 'string') return [`the code does not run: ${answers}`]
  return asked.flatMap((call, i) => {
    const got = answers[i] ?? ''
    const holds = call.has === null ? got === String(call.is) : got.toLowerCase().includes(call.has)
    const wanted = call.has === null ? JSON.stringify(call.is) : `something with ${call.has}`
    return holds ? [] : [`${call.name}(${JSON.stringify(call.arg)}) answers ${JSON.stringify(got)}, not ${wanted}`]
  })
}
