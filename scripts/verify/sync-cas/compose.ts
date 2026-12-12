import {spawn, spawnSync} from 'node:child_process'
import {fileURLToPath} from 'node:url'
import {
  errorText,
  needArray,
  needNullableString,
  needObject,
  needString,
  optionalString,
  parseJson,
  sleep,
} from './util.ts'
import type {AuditRow} from './wire.ts'

export const COMPOSE_FILE = fileURLToPath(new URL('./docker-compose.yml', import.meta.url))

export const PG_USER = 'napl'
export const PG_PASSWORD = 'napl-rig'
export const PG_DB = 'napl_sync'
export const S3_USER = 'napl'
export const S3_SECRET = 'napl-rig-secret'
export const S3_BUCKET = 'napl-objects'

export type Exec = {status: number; stdout: string; stderr: string}

const DEFAULT_AUDIT_SQL =
  "select coalesce(json_agg(json_build_object('action', action, 'target', target, 'before', \"before\", 'after', \"after\", 'requestId', request_id)), '[]'::json) from audit where project = '{project}' and action = 'ref.cas'"

export function dockerAvailable(): boolean {
  const result = spawnSync('docker', ['compose', 'version'], {encoding: 'utf8'})
  return result.status === 0
}

export function compose(args: string[], input?: string): Promise<Exec> {
  return new Promise((resolve) => {
    const child = spawn('docker', ['compose', '-f', COMPOSE_FILE, ...args], {stdio: ['pipe', 'pipe', 'pipe']})
    let stdout = ''
    let stderr = ''
    child.stdout.on('data', (chunk: Buffer) => (stdout += chunk.toString('utf8')))
    child.stderr.on('data', (chunk: Buffer) => (stderr += chunk.toString('utf8')))
    child.on('error', (error) => resolve({status: -1, stdout, stderr: errorText(error)}))
    child.on('close', (code) => resolve({status: code ?? -1, stdout, stderr}))
    child.stdin.end(input ?? '')
  })
}

export async function composePort(service: string, port: number): Promise<string | null> {
  const result = await compose(['port', service, String(port)])
  const line = result.stdout.trim()
  return result.status === 0 && line !== '' ? line : null
}

export async function psql(sql: string): Promise<{ok: true; stdout: string} | {ok: false; error: string}> {
  const result = await compose([
    'exec',
    '-T',
    'postgres',
    'psql',
    '-U',
    PG_USER,
    '-d',
    PG_DB,
    '-At',
    '-v',
    'ON_ERROR_STOP=1',
    '-c',
    sql,
  ])
  return result.status === 0
    ? {ok: true, stdout: result.stdout}
    : {ok: false, error: result.stderr.trim() || `exit ${result.status}`}
}

export async function minioReady(): Promise<boolean> {
  const result = await compose([
    'exec',
    '-T',
    '-e',
    `MC_HOST_local=http://${S3_USER}:${S3_SECRET}@localhost:9000`,
    'minio',
    'mc',
    'ready',
    'local',
  ])
  return result.status === 0
}

export async function postgresReady(): Promise<boolean> {
  const result = await compose(['exec', '-T', 'postgres', 'pg_isready', '-h', '127.0.0.1', '-U', PG_USER, '-d', PG_DB])
  return result.status === 0
}

export async function restartPostgres(): Promise<void> {
  const restarted = await compose(['restart', 'postgres'])
  if (restarted.status !== 0) throw new Error(`postgres restart failed: ${restarted.stderr.trim()}`)
  for (let attempt = 0; attempt < 60; attempt += 1) {
    if (await postgresReady()) return
    await sleep(500)
  }
  throw new Error('postgres did not become ready after the restart')
}

function toAuditRow(item: unknown): AuditRow {
  const record = needObject(item, 'audit row')
  return {
    action: needString(record, 'action'),
    target: needString(record, 'target'),
    before: needNullableString(record, 'before'),
    after: needNullableString(record, 'after'),
    requestId: optionalString(record, 'requestId'),
  }
}

export function auditRows(raw: string): AuditRow[] | null {
  try {
    return needArray(parseJson(raw.trim()), 'audit rows').map(toAuditRow)
  } catch {
    return null
  }
}

export async function readAuditFromPostgres(project: string, sqlTemplate: string | null): Promise<AuditRow[]> {
  const sql = (sqlTemplate ?? DEFAULT_AUDIT_SQL).replaceAll('{project}', project)
  const result = await psql(sql)
  if (!result.ok) throw new Error(`audit query failed: ${result.error}`)
  const rows = auditRows(result.stdout)
  if (rows === null) throw new Error('audit query did not return a JSON array of audit rows')
  return rows
}
