import {commands, Range, Selection, Uri, window, workspace} from 'vscode'
import type {ExtensionContext} from 'vscode'
import {LanguageClient} from 'vscode-languageclient/node.js'
import type {ExecuteCommandSignature, LanguageClientOptions, ServerOptions} from 'vscode-languageclient/node.js'

let client: LanguageClient | undefined

const APPROVE_COMMAND = 'napl.approve'
const PROPOSAL_SCHEME = 'napl-proposal'
const MODAL_LINES = 20
const MODAL_CHARS = 1500

const longProposals = new Map<string, string>()

interface LspRange {
  start: {line: number; character: number}
  end: {line: number; character: number}
}

interface Change {
  readonly from: string
  readonly to: string
}

interface Approval {
  readonly proposal: string
  readonly shown: string
  readonly module: string
  readonly rationale: string
  readonly note: string | null
  readonly added: readonly string[]
  readonly changed: readonly Change[]
  readonly removed: readonly string[]
}

async function revealLocation(uriString: string, range: LspRange): Promise<void> {
  const document = await workspace.openTextDocument(Uri.parse(uriString))
  const editor = await window.showTextDocument(document)
  const target = new Range(range.start.line, range.start.character, range.end.line, range.end.character)
  editor.selection = new Selection(target.start, target.end)
  editor.revealRange(target)
}

function resolveCliPath(): string {
  const configured = workspace.getConfiguration('napl').get<string>('cliPath', 'napl')
  return configured.length > 0 ? configured : 'napl'
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null
}

function isText(value: unknown): value is string {
  return typeof value === 'string'
}

function isNote(value: unknown): boolean {
  return value === null || isText(value)
}

function isTexts(value: unknown): boolean {
  return Array.isArray(value) && value.every(isText)
}

function isChange(value: unknown): boolean {
  return isRecord(value) && isText(value.from) && isText(value.to)
}

function isChanges(value: unknown): boolean {
  return Array.isArray(value) && value.every(isChange)
}

const APPROVAL_SHAPE: Record<keyof Approval, (value: unknown) => boolean> = {
  proposal: isText,
  shown: isText,
  module: isText,
  rationale: isText,
  note: isNote,
  added: isTexts,
  changed: isChanges,
  removed: isTexts,
}

function isApproval(value: unknown): value is Approval {
  return isRecord(value) && Object.entries(APPROVAL_SHAPE).every(([member, holds]) => holds(value[member]))
}

function block(title: string, lines: readonly string[]): readonly string[] {
  return lines.length > 0 ? ['', `${title}:`, ...lines] : []
}

function describe(approval: Approval): string {
  return [
    `Module: ${approval.module}`,
    `Why: ${approval.rationale}`,
    ...(approval.note === null ? [] : [`Note: ${approval.note}; this is what would land now`]),
    ...block(
      'Added',
      approval.added.map((sentence) => `+ ${sentence}`),
    ),
    ...block(
      'Changed',
      approval.changed.flatMap((change) => [`- ${change.from}`, `+ ${change.to}`]),
    ),
    ...block(
      'Removed',
      approval.removed.map((sentence) => `- ${sentence}`),
    ),
  ].join('\n')
}

async function openProposal(approval: Approval, text: string): Promise<void> {
  const uri = Uri.from({scheme: PROPOSAL_SCHEME, path: `/${approval.proposal}.diff`, query: approval.shown})
  longProposals.set(uri.toString(), text)
  const document = await workspace.openTextDocument(uri)
  await window.showTextDocument(document, {preview: false})
}

async function confirmed(approval: Approval): Promise<boolean> {
  const text = describe(approval)
  const question = `Approve proposal ${approval.proposal} of module ${approval.module}?`
  const later = {title: 'Not now'}
  const approve = {title: 'Approve'}
  if (text.length <= MODAL_CHARS && text.split('\n').length <= MODAL_LINES) {
    return (await window.showWarningMessage(question, {modal: true, detail: text}, later, approve)) === approve
  }
  await openProposal(approval, text)
  return (await window.showWarningMessage(question, later, approve)) === approve
}

function announce(proposal: string, result: unknown): void {
  if (!isRecord(result)) return
  void window.showInformationMessage(
    result.satisfied === true
      ? `Approved proposal ${proposal}`
      : `Recorded your approval of proposal ${proposal}; it still waits`,
  )
}

async function reportApproval(approval: Approval, run: () => Promise<unknown>): Promise<unknown> {
  try {
    const result = await run()
    announce(approval.proposal, result)
    return result
  } catch (error) {
    void window.showErrorMessage(error instanceof Error ? error.message : String(error))
    return undefined
  }
}

async function confirmApproval(command: string, args: unknown[], next: ExecuteCommandSignature): Promise<unknown> {
  if (command !== APPROVE_COMMAND) return next(command, args)
  const [approval] = args
  if (!isApproval(approval)) {
    void window.showErrorMessage('Approve from the lens above the prompt, so the change can be shown first')
    return undefined
  }
  return (await confirmed(approval)) ? reportApproval(approval, async () => next(command, args)) : undefined
}

export function activate(context: ExtensionContext): void {
  context.subscriptions.push(
    commands.registerCommand('napl.revealLocation', (uriString: string, range: LspRange) =>
      revealLocation(uriString, range),
    ),
    workspace.registerTextDocumentContentProvider(PROPOSAL_SCHEME, {
      provideTextDocumentContent: (uri) => longProposals.get(uri.toString()),
    }),
  )

  const command = resolveCliPath()
  const serverOptions: ServerOptions = {
    run: {command, args: ['lsp']},
    debug: {command, args: ['lsp']},
  }
  const clientOptions: LanguageClientOptions = {
    documentSelector: [{scheme: 'file'}],
    middleware: {executeCommand: confirmApproval},
  }
  client = new LanguageClient('napl', 'NAPL', serverOptions, clientOptions)
  void client.start()
}

export function deactivate(): Thenable<void> | undefined {
  return client?.stop()
}
