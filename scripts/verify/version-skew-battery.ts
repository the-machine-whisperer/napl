import {join} from 'node:path'
import {readFileSync} from 'node:fs'
import {copy, headOf, list, mcp, PIN, pin, put, record, storeBytes, text, type Run} from './version-skew-lib.ts'

export type Skew = 'contract-4' | 'pinless' | 'range' | 'unknown-v'
export type Miss = {kind: 'bytes' | 'exit' | 'hook' | 'gap' | 'message' | 'restale' | 'mcp'; say: string}

const BUILD = 'cargo install --locked --force --git https://github.com/conciv-dev/napl napl'

function writers(module: string): string[][] {
  return [
    ['commit'],
    ['add', '--module', module, '--no-verify'],
    ['remove', module],
    ['mv', module, `${module}-moved`],
    ['recover'],
    ['gc', '--apply'],
    ['lint', '--fix'],
    ['merge', '--repair-head'],
    ['notes', module],
    ['review'],
    ['proposal', 'share', 'p-0000000000000000'],
    ['proposal', 'withdraw', 'p-0000000000000000'],
  ]
}

function pinFor(skew: Skew): string | undefined {
  if (skew === 'contract-4') return pin('^0.1.0', 4)
  if (skew === 'range') return pin('>=9.0.0', 5)
  if (skew === 'unknown-v') return pin('^0.1.0', 5, 2)
  return undefined
}

function named(skew: Skew): string[] {
  if (skew === 'range') return ['>=9.0.0', BUILD]
  if (skew === 'unknown-v') return [PIN, 'is 2, and this napl reads only 1', BUILD]
  return ['napl migrate']
}

export async function battery(
  run: Run,
  bin: string,
  source: string,
  target: string,
  skew: Skew,
  module: string,
  only?: string[],
): Promise<Miss[]> {
  const workspace = copy(source, target)
  const content = pinFor(skew)
  if (content !== undefined) put(workspace, PIN, content)
  const written = content === undefined ? '' : `printf '%s' '${content.trim()}' > ${PIN}; `
  const misses: Miss[] = []
  const miss = (kind: Miss['kind'], say: string) => misses.push({kind, say: `[${skew}] ${written}${say}`})
  const before = storeBytes(workspace)
  const head = headOf(workspace)
  const wanted = (args: string[]) => only === undefined || only.includes(args[0] ?? '')
  const gates = skew === 'range' || skew === 'unknown-v'
  const ci = ['ci', 'spec-sync', '--base', head, '--base-policy-absent']
  const readers = skew === 'unknown-v' ? [['status'], ['log'], ['fsck'], ['show', head]] : []
  const refused = [...writers(module), ...(gates ? [['precommit'], ci] : []), ...readers].filter(wanted)
  for (const args of refused) {
    const result = await run(bin, args, workspace)
    const shown = `napl ${args.join(' ').replace(head, '<head>')}`
    if (result.code !== 24 || result.body['outcome'] !== 'unsupported-version') {
      miss('exit', `${shown} answered exit ${result.code} ${text(result.body['outcome'])}, not unsupported-version 24`)
    } else if (!named(skew).every((part) => text(result.body['detail']).includes(part))) {
      miss('message', `${shown} does not name ${named(skew).join(' and ')}`)
    }
  }
  if (only === undefined) await reads(run, bin, workspace, skew, miss)
  if (wanted(['hook'])) {
    const event = JSON.stringify({session_id: 's1', prompt_id: 't1', cwd: workspace, prompt: 'be kinder'})
    const hook = await run(bin, ['hook', 'claude-code', 'prompt'], workspace, event)
    const said = `echo '{"session_id":"s1","prompt":"x"}' | napl hook claude-code prompt`
    if (
      hook.code !== 0 ||
      /"decision"\s*:\s*"block"|"continue"\s*:\s*false|"permissionDecision"\s*:\s*"deny"/.test(hook.stdout)
    ) {
      miss('hook', `${said} did not fail open (exit ${hook.code})`)
    }
  }
  if (storeBytes(workspace) !== before) miss('bytes', 'a byte of .napl/store or the pin changed')
  if (only === undefined) await gap(run, bin, workspace, skew, miss)
  return misses
}

async function gap(
  run: Run,
  bin: string,
  workspace: string,
  skew: Skew,
  miss: (kind: Miss['kind'], say: string) => void,
): Promise<void> {
  if (skew === 'unknown-v') put(workspace, PIN, pin('^0.1.0', 5))
  const status = await run(bin, ['status'], workspace)
  if (!list(status.body['captureGaps']).some((one) => record(one)['reason'] === 'version-skew')) {
    miss('gap', 'napl hook claude-code prompt wrote no version-skew gap (napl status captureGaps)')
  }
}

async function reads(
  run: Run,
  bin: string,
  workspace: string,
  skew: Skew,
  miss: (kind: Miss['kind'], say: string) => void,
): Promise<void> {
  const session = await mcp(run, bin, workspace, [
    ['napl_state', {}],
    ['napl_propose', {promptEventIds: [], disposition: 'transient'}],
  ])
  const reply = (id: number) => record(session.replies.find((one) => one['id'] === id)?.['result'])
  const state = reply(2)
  const proposed = reply(3)
  if (skew === 'range' || skew === 'unknown-v') {
    const said = JSON.stringify(proposed)
    if (session.code !== 24 || proposed['isError'] !== true || !named(skew).every((part) => said.includes(part))) {
      miss(
        'mcp',
        `napl mcp answered exit ${session.code}; tools/call napl_propose was not refused naming ${named(skew).join(' and ')}`,
      )
    }
    if (skew === 'unknown-v' && state['isError'] !== true)
      miss('mcp', 'napl mcp answered napl_state under an unreadable pin')
  } else {
    const writable = list(reply(1)['tools'])
      .map(record)
      .filter((tool) => record(tool['annotations'])['readOnlyHint'] === false)
      .map((tool) => text(tool['name']))
    if (state['isError'] === true) miss('mcp', 'napl mcp napl_state does not read the branch')
    const others = writable.filter((name) => name !== 'napl_propose')
    const calls = await mcp(
      run,
      bin,
      workspace,
      others.map((name) => [name, {}]),
    )
    const answers = [
      proposed,
      ...others.map((_, at) => record(calls.replies.find((one) => one['id'] === at + 2)?.['result'])),
    ]
    ;['napl_propose', ...others].forEach((name, at) => {
      const code = record(record(answers[at]?.['structuredContent'])['refusal'])['code']
      const said = JSON.stringify(answers[at] ?? {})
      if (code !== 'unsupported-version' && !said.includes('napl migrate')) {
        miss(
          'mcp',
          `napl mcp tools/call ${name} was not refused with unsupported-version and the migrate hint: ${said.slice(0, 160)}`,
        )
      }
    })
    if (JSON.stringify(state).includes('contract-version-changed'))
      miss('restale', 'napl mcp napl_state shows contract-version-changed')
  }
  if (skew === 'unknown-v') return
  const status = await run(bin, ['status'], workspace)
  if (status.code !== 0) miss('exit', `napl status answered ${status.code}; reading must stay open`)
  if (status.stdout.includes('contract-version-changed')) miss('restale', 'napl status shows contract-version-changed')
  const digest = await run(
    bin,
    ['hook', 'claude-code', 'session-start'],
    workspace,
    JSON.stringify({session_id: 's1', cwd: workspace, source: 'startup'}),
  )
  if (digest.code !== 0) miss('hook', `napl hook claude-code session-start answered ${digest.code}`)
  if (digest.stdout.includes('contract-version-changed'))
    miss('restale', 'the SessionStart digest shows contract-version-changed')
  if (skew === 'range' && !readFileSync(join(workspace, PIN), 'utf8').includes('9.0.0'))
    miss('bytes', 'the pin was rewritten')
}
