export type LossyKind = 'lww' | 'phantom-409' | 'server-merge' | 'audit-skip' | 'ack-early'

export const LOSSY_KINDS: readonly LossyKind[] = ['lww', 'phantom-409', 'server-merge', 'audit-skip', 'ack-early']

export type CrashKind = 'none' | 'client' | 'api' | 'postgres' | 'blackhole'

export const CRASH_KINDS: readonly CrashKind[] = ['client', 'api', 'postgres', 'blackhole']

export type Invariant =
  | 'lost-transition'
  | 'losing-cas-not-409'
  | '409-changed-state'
  | 'head-not-in-git'
  | 'audit-ref-move-mismatch'
  | 'store-integrity'
  | 'q-mismatch'
  | 'non-fast-forward-move'
  | 'convergence-failure'
  | 'hosted-unreadable'
