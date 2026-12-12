export type Status = 'pass' | 'fail' | 'cannot-decide'

export type Summary = {
  v: 1
  rig: string
  status: Status
  reason: string | null
  metrics: Record<string, unknown>
  thresholds: Record<string, unknown>
  sut: {bin: string | null; rev: string | null}
  seed: number | null
}

export function exitCodeOf(status: Status): number {
  if (status === 'pass') return 0
  return status === 'fail' ? 1 : 3
}

export function emit(summary: Summary): number {
  process.stdout.write(`${JSON.stringify(summary)}\n`)
  return exitCodeOf(summary.status)
}
