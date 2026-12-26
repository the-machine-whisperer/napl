import {commands, Range, Selection, Uri, window, workspace} from 'vscode'
import type {ExtensionContext} from 'vscode'
import {LanguageClient} from 'vscode-languageclient/node.js'
import type {ExecuteCommandSignature, LanguageClientOptions, ServerOptions} from 'vscode-languageclient/node.js'

let client: LanguageClient | undefined

const APPROVE_COMMAND = 'napl.approve'

interface LspRange {
  start: {line: number; character: number}
  end: {line: number; character: number}
}

interface Approval {
  readonly proposal: string
  readonly summary: string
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

function approvalOf(args: readonly unknown[]): Approval | undefined {
  const [first] = args
  if (!isRecord(first) || typeof first.proposal !== 'string') return undefined
  return {proposal: first.proposal, summary: String(first.summary ?? '')}
}

async function reportApproval(approval: Approval, run: () => Promise<unknown>): Promise<unknown> {
  try {
    const result = await run()
    void window.showInformationMessage(`Approved proposal ${approval.proposal}`)
    return result
  } catch (error) {
    void window.showErrorMessage(error instanceof Error ? error.message : String(error))
    return undefined
  }
}

async function confirmApproval(command: string, args: unknown[], next: ExecuteCommandSignature): Promise<unknown> {
  const approval = approvalOf(args)
  if (command !== APPROVE_COMMAND || approval === undefined) return next(command, args)
  const choice = await window.showWarningMessage(
    `Approve proposal ${approval.proposal}?`,
    {modal: true, detail: approval.summary},
    'Approve',
  )
  return choice === 'Approve' ? reportApproval(approval, async () => next(command, args)) : undefined
}

export function activate(context: ExtensionContext): void {
  context.subscriptions.push(
    commands.registerCommand('napl.revealLocation', (uriString: string, range: LspRange) =>
      revealLocation(uriString, range),
    ),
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
