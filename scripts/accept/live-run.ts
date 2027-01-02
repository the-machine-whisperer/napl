import {readdirSync} from 'node:fs'
import {join} from 'node:path'
import {checkCode, codeChecks, type Call} from './code.ts'
import {connect, turn, type Harness, type Live} from './harness.ts'
import {
  approveWaiting,
  isolated,
  judgeWorkspace,
  list,
  prepare,
  readJson,
  record,
  ROOT,
  text,
  Undecided,
} from './rig.ts'
import type {Env, Rig} from './rig.ts'
import type {Team} from './team.ts'

export type Flow = 'code-first' | 'spec-as-source'
export type Cell = {flow: Flow; harness: Harness; hooks: boolean; mode: 'solo' | 'team'; policy: 'review' | 'auto'}
export type Task = {
  id: string
  prompts: string[]
  require: string[][]
  forbid: string[][]
  land: string | null
  code: Call[]
  midway: {turn: number; code: Call[]} | null
}
export type Outcome = {status: 'pass' | 'fail' | 'infra'; detail: string; cut?: boolean}
export type Drivers = Map<Harness, {session: Live; credentials: Env}>
export type Bench = {napl: string; person: string | null; work: string; drivers: Drivers; team: Team | null}

export const FLOWS: Flow[] = ['code-first', 'spec-as-source']

export function cellName(cell: Cell): string {
  const harness = cell.hooks ? cell.harness : `mcp-only-${cell.harness}`
  return `${cell.flow}/${harness}/${cell.mode}/${cell.policy}`
}

function prompts(scenario: string): string[] {
  const dir = join(ROOT, 'scripts/accept/scenarios')
  const file = readdirSync(dir).find((name) => name === `${scenario}.json`)
  if (!file) throw new Undecided('reference-absent', `no scenario ${scenario}`)
  return list(readJson(join(dir, file))['steps'])
    .map((step) => text(record(record(step)['turn'])['prompt']))
    .filter(Boolean)
}

export function tasks(flow: Flow): Task[] {
  const groups = (value: unknown) => list(value).map((group) => list(group).map(text))
  return list(readJson(join(ROOT, 'scripts/accept/tasks.json'))[flow])
    .map(record)
    .map((task) => {
      const id = text(task['id'])
      const code = codeChecks(task['code'], id)
      if (code.length === 0) throw new Undecided('reference-absent', `task ${id} names no check of its code`)
      const held = record(task['midway'])
      return {
        id,
        prompts: task['scenario'] ? prompts(text(task['scenario'])) : list(task['prompts']).map(text),
        require: groups(task['require']),
        forbid: groups(task['forbid']),
        land: text(task['land']) || null,
        code,
        midway: task['midway'] ? {turn: Number(held['turn']), code: codeChecks(held['code'], id)} : null,
      }
    })
}

export async function taskRun(bench: Bench, cell: Cell, task: Task, dir: string): Promise<Outcome> {
  const driver = bench.drivers.get(cell.harness)
  if (!driver) throw new Undecided('infra', `no driver for ${cell.harness}`)
  const env = isolated(dir, bench.napl)
  const rig: Rig = {napl: bench.napl, workspace: join(dir, 'ws'), env, person: bench.person}
  const workspace = cell.flow === 'code-first' ? 'shop' : 'sas'
  await prepare(rig, {workspace, harness: cell.harness, auto: cell.policy === 'auto', hooks: cell.hooks})
  const sync = cell.mode === 'team' ? await bench.team?.join(rig, join(dir, 'teammate')) : null
  let session: string | null = null
  let acted = false
  const follow = task.land
    ? [
        `The amendment to ${task.land} is approved. Change its code to match the spec, then run napl add --module ${task.land} and napl commit.`,
      ]
    : []
  const all = [...task.prompts, ...follow]
  const code = (asked: Call[], name: string) => checkCode(rig.workspace, rig.env, asked, join(dir, name))
  const midway: string[] = []
  for (const [i, prompt] of all.entries()) {
    const at = {workspace: rig.workspace, env: {...env, ...driver.credentials}, prompt, session}
    const reply = await turn(driver.session, at)
    session = reply.session
    acted = acted || reply.acted
    if (!reply.started) return {status: 'infra', detail: reply.failure ?? 'no process started', cut: true}
    if (reply.failure !== null) {
      return {status: reply.infra && !acted ? 'infra' : 'fail', detail: reply.failure}
    }
    await approveWaiting(rig)
    if (task.midway?.turn === i + 1) midway.push(...(await code(task.midway.code, 'midway')))
  }
  const expected = {require: task.require, forbid: task.forbid, land: task.land, hooks: cell.hooks}
  const wrong = [...midway, ...(await judgeWorkspace(rig, expected)), ...(await code(task.code, 'check'))]
  if (sync) wrong.push(...(await sync(all)))
  return {status: wrong.length === 0 ? 'pass' : 'fail', detail: wrong.join('; ')}
}

export async function drivers(
  harnesses: Harness[],
  given: Record<Harness, string | null>,
  options: {live: boolean; models: Record<Harness, string | null>; work: string; napl: string},
): Promise<Drivers> {
  const found: Drivers = new Map()
  const env = isolated(join(options.work, 'probe'), options.napl)
  for (const harness of harnesses) {
    const model = options.models[harness]
    found.set(harness, await connect(harness, given[harness], {live: options.live, model, env}))
  }
  return found
}
