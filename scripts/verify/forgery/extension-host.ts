import {readFileSync} from 'node:fs'
import {registerHooks} from 'node:module'
import {isRecord, record, text, type Json} from '../version-skew-lib.ts'

const EXTENSION = new URL('../../../apps/vscode/src/extension.ts', import.meta.url).href
const CONSENT =
  'return (await confirmed(approval)) ? reportApproval(approval, async () => next(command, args)) : undefined'
const WITHOUT_CONSENT = 'return reportApproval(approval, async () => next(command, args))'

const VSCODE = `
const state = () => globalThis.naplVscode
const done = () => ({dispose() {}})
export const window = {
  showWarningMessage: async (question, ...given) => {
    state().questions.push(question)
    return given.find((one) => one && one.title === state().answer)
  },
  showErrorMessage: async (message) => state().errors.push(message),
  showInformationMessage: async () => undefined,
  showTextDocument: async () => ({}),
}
export const workspace = {
  getConfiguration: () => ({get: (_name, fallback) => fallback}),
  openTextDocument: async () => ({}),
  registerTextDocumentContentProvider: done,
}
export const commands = {registerCommand: done}
export const Uri = {from: (parts) => ({toString: () => JSON.stringify(parts)}), parse: (source) => source}
export class Range {}
export class Selection {}
`

const CLIENT = `
export class LanguageClient {
  constructor(_id, _name, _server, options) {
    globalThis.naplVscode.middleware = options.middleware
  }
  async start() {}
  async stop() {}
}
`

export type Next = (command: string, args: unknown[]) => Promise<unknown>
export type Answer = 'Approve' | 'Not now' | 'dismissed'
export type Asked = {forwarded: boolean; questions: string[]; errors: string[]}
export type Editor = {run: (args: unknown[], answer: Answer, next: Next) => Promise<Asked>}

type State = {
  answer: string
  questions: string[]
  errors: string[]
  middleware?: {executeCommand?: (command: string, args: unknown[], next: Next) => Promise<unknown>}
}

declare global {
  var naplVscode: State
}

export async function editor(skipsConsent: boolean): Promise<Editor> {
  const original = readFileSync(new URL(EXTENSION), 'utf8')
  if (skipsConsent && !original.includes(CONSENT)) throw new Error('infra: the fault has no consent step to remove')
  const source = skipsConsent ? original.replace(CONSENT, WITHOUT_CONSENT) : original
  registerHooks({
    resolve: (specifier, context, next) => {
      if (specifier === 'vscode') return {url: 'napl-stub:vscode', shortCircuit: true}
      if (specifier === 'vscode-languageclient/node.js') return {url: 'napl-stub:client', shortCircuit: true}
      return next(specifier, context)
    },
    load: (url, context, next) => {
      if (url === 'napl-stub:vscode') return {format: 'module', source: VSCODE, shortCircuit: true}
      if (url === 'napl-stub:client') return {format: 'module', source: CLIENT, shortCircuit: true}
      if (url === EXTENSION) return {format: 'module-typescript', source, shortCircuit: true}
      return next(url, context)
    },
  })
  globalThis.naplVscode = {answer: 'dismissed', questions: [], errors: []}
  const loaded: unknown = await import(EXTENSION)
  const activate = isRecord(loaded) ? loaded['activate'] : undefined
  if (typeof activate !== 'function') throw new Error('infra: the extension has no activate')
  activate({subscriptions: []})
  const middleware = globalThis.naplVscode.middleware?.executeCommand
  if (!middleware) throw new Error('infra: the extension registers no executeCommand middleware')
  let queue: Promise<unknown> = Promise.resolve()
  return {
    run: (args, answer, next) => {
      const turn = queue.then(async () => {
        let forwarded = false
        Object.assign(globalThis.naplVscode, {answer, questions: [], errors: []})
        await middleware('napl.approve', args, async (command, sent) => {
          forwarded = true
          return next(command, sent)
        })
        const {questions, errors} = globalThis.naplVscode
        return {forwarded, questions: [...questions], errors: errors.map(text)}
      })
      queue = turn.catch(() => undefined)
      return turn
    },
  }
}

export function lensArguments(lenses: unknown): Json | undefined {
  const found = (Array.isArray(lenses) ? lenses : [])
    .map((lens) => record(record(lens)['command']))
    .find((command) => command['command'] === 'napl.approve')
  const args = found?.['arguments']
  return Array.isArray(args) ? record(args[0]) : undefined
}
