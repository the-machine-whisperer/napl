import process from 'node:process'

export type Status = 'pass' | 'fail' | 'cannot-decide'

export type Verdict = {
  status: Status
  reason: string | null
  metrics: Record<string, unknown>
}

const EXIT: Record<Status, number> = {pass: 0, fail: 1, 'cannot-decide': 3}

export const cannotDecide = (reason: string, metrics: Record<string, unknown> = {}): Verdict => ({
  status: 'cannot-decide',
  reason,
  metrics,
})

export const emit = (verdict: Verdict, bin: string | null): void => {
  const rev = process.env.NAPL_REV
  const line = {
    v: 1,
    rig: 'V-28',
    status: verdict.status,
    reason: verdict.reason,
    metrics: verdict.metrics,
    thresholds: {seriousOrCriticalViolations: 0},
    sut: {bin, rev: rev !== undefined && /^[0-9a-f]{7,40}$/.test(rev) ? rev : null},
    seed: null,
  }
  process.stdout.write(`${JSON.stringify(line)}\n`)
  process.exitCode = EXIT[verdict.status]
}
