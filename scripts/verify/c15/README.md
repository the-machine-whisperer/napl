# C15: the paired-control class-M sampler

An instrument for the two I/O-bound class-M timings (S-07 CAS p95 and V-18 hook latency). Each I/O sample is bracketed by two controls, and a sample is kept only when it succeeded and both controls passed. The contract is C15-v3 (clause ids `C15v2.k`, decisions-v12 N45 and C12a of the s41 contract). Every entry point prints exactly one rig summary line v1 (`scripts/verify/README.md`) as the last line of standard output, and exits with the code its status requires (0 pass, 1 fail, 3 cannot-decide). A usage error exits 2 and prints no summary line. All TypeScript runs with `node --experimental-strip-types`.

| file | role |
|---|---|
| `control.sh` | the one control: `sha256sum` of `control.bin` under bash's `time` |
| `paired.ts` | the one implementation of the C0,S1,C1,...,Sk,Ck sequencing, the log writer, the Q1/Q2 probes, the summary emitter |
| `check.ts` | decides a log (C12a.1 to C12a.4 and C12a.8) and carries the self-test |
| `calibrate.ts` | C12a.5 and C12a.6 |
| `v18.ts` | the V-18 hook sampler |
| `cas.ts` | the S-07 CAS window sampler |

`<work>` is a caller-supplied directory outside the repository. Each tool creates `<work>/control.bin` (134,217,728 zero bytes, `head -c 134217728 /dev/zero` semantics) when it is absent or the wrong size, reads it once to digest it, and emits `cannot-decide` reason `control-bin-digest` unless the digest is `254bcc3fc4f27172636df4bf32de9f107f620d559b20d760197e452b97453917`. The file is never committed.

## The control

```sh
bash scripts/verify/c15/control.sh <control.bin>
```

Prints `<cpu> <wall> <ratio> <digest>`: cpu is user plus sys of the reaped `sha256sum` as bash's `time` reports it (3 decimals), wall is bash's real time for the same command (3 decimals), ratio is cpu over wall (6 decimals, 0 when wall is 0). Exit 1 when `sha256sum` fails, exit 2 on a usage error. A control passes exactly when ratio is at least 0.95 and cpu is at least 0.050. Samplers obtain every control by spawning this script, never by computing one.

## Entry points

```sh
node --experimental-strip-types scripts/verify/c15/check.ts --n <int> --unit v18|cas <log>
node --experimental-strip-types scripts/verify/c15/check.ts --self-test
node --experimental-strip-types scripts/verify/c15/calibrate.ts --work <work> --log <calibration.log>
node --experimental-strip-types scripts/verify/c15/v18.ts --sut <bin> --fixtures <dir> --scratch <dir> --log <file> --harness <name> --run-index <int> [--n <int, default 1000>] [--work <dir, default the scratch dir>]
node --experimental-strip-types scripts/verify/c15/cas.ts --api <base-url> --work <dir> --log <file> [--n <int, default 3>]
```

### check.ts

`--n` and `--unit` are required and their absence is a usage error. Under `--unit v18` a log is one window (Q1, C0, S1..Sk, Ck, Q2) and holds exactly n kept S rows. Under `--unit cas` a log is one sequence with a Q1 line and a Q2 line per S window (Q1 count = Q2 count = S count) and holds exactly n kept S rows. It reports every defect on standard error as `FAIL <code>: <text>`.

| status | reason | when |
|---|---|---|
| `fail` | the first defect code | any defect: `carriage-return`, `header`, `control-line`, `control-script-changed`, `control-bin-digest`, `not-alternating`, `edge-not-control`, `seq-order`, `cap`, `control-count`, `control-kept-wrong`, `control-digest`, `kept-exit`, `kept-bracket`, `bracket-adjacent`, `discarded-clean`, `q-count`, `kept-count`, `window-count`, `malformed-row`, `no-rows` |
| `cannot-decide` | `control-script-absent` | no defect, but the path on the `control:` line does not exist |
| `cannot-decide` | `host-not-quiet` | no defect, but fewer than n kept samples |
| `cannot-decide` | `log-absent` | the log cannot be read |
| `pass` | none | no defect and n kept per window |

The checker splits the log on LF only: a line that ends in a carriage return is the defect `carriage-return`, and the header line must equal the column list byte for byte. For every S row the bracketing controls are the C rows at seq - 1 and seq + 1, its `ctl_prev` and `ctl_next` must equal those two seq numbers whether or not it is kept, and a row with `kept=0` is accepted only when its exit is non-zero or one of those two controls fails. A line that starts with a number and a space but is not a well-formed C or S row (including a kind other than `C` or `S`) is `malformed-row`.

`--self-test` prints one `PASS` or `FAIL` line per case: 5 accepted logs (v18-shaped, cas-shaped, controls exactly at the 0.95 and 0.050 bars, 3 S rows at the cap with discards by exit, an absent control script reported absent), 36 plants (P1 to P8, the digest, cap, kept-exit, adjacency, discard, Q1 and Q2 count, window, seq-order, malformed-row, carriage-return, wrong-link and unknown-kind classes, the last two reported as `bracket-adjacent` and `malformed-row`), a check that the full checker rejects P1 and P2, 2 mutant checkers (prev-only and next-only bracketing) each of which must miss exactly one of P1 and P2, and 8 cases that spawn `check.ts` itself on written logs and compare its exit code and summary line (accept, `kept-bracket` on P1 and on P2, `host-not-quiet`, `control-script-absent`, and the two usage errors). It synthesizes its own `control.sh` in a temporary directory (`TMPDIR`), so it does not depend on the script beside it; when no temporary directory can be made it emits `cannot-decide` reason `self-test-setup`. It exits 0 only when every case passes.

### calibrate.ts

Runs 20 quiet controls, then 20 controls under 2 x nproc `timeout 30 sh -c 'while :; do :; done'` loops, then terminates the loops, waits for each, and checks `kill -0` fails for every pid. It passes when at least 18 quiet controls pass and at least 18 contended controls fail. A missed attempt is repeated once, as a whole, at least 20 s later (2 attempts at most). Each attempt is written to `calibration.attemptN.log` beside `--log`, and the first line of each is `calibrate.ts sha256=<hex> attempt=<N>`. The first attempt that meets both bars is copied to `--log`; when none does, `--log` is not written. Every attempt is listed in the summary line's `metrics.attempts`. A loop pid still alive after reaping is `fail` reason `busy-loop-alive`.

### v18.ts

One run of one harness: `--n` kept hook invocations (1000 by default) out of at most 3n attempts. Each invocation runs `<sut> hook <harness> <event>` with a fixture on standard input, an empty environment but `PATH`, `HOME`, `XDG_DATA_HOME`, `NAPL_BENCH_HARNESS` and `NAPL_BENCH_EVENT`, and standard output and error discarded. Fixtures are walked in version, event and number order and cycled. The value of a sample is its wall time in ms. The summary metrics give p50, p95 and p99 (nearest rank) over the kept samples. The S-row cpu column is the delta of the driver's `cutime` plus `cstime` from `/proc/self/stat`, so it has 10 ms resolution and is recorded only. Reasons: `sut-absent`, `corpus-undersized`, `host-not-quiet`.

### cas.ts

One 15 s window is 20 CAS per second on each of 2 projects (600 CAS); the window figure is the p95 of its latencies and a sample is kept only if every CAS answered 200. Every window up to the cap (3n) is prepared before C0 (envelopes framed by the `napl-bench envelope` bridge named by `NAPL_BENCH`, objects PUT to `--api`), followed by a 5 s settle, and after C0 only controls and windows run. The summary figure `median_p95_ms` is the median of the kept window figures. Reasons: `tool-absent:napl-bench`, `host-not-quiet`.

## Log format

```text
control: <abs control.sh> sha256=<sha256 of control.sh> bin=<abs control.bin> bin_sha256=<digest>
columns: seq kind unit idx cpu wall ratio kept ctl_prev ctl_next value_ms exit digest reason
```

The checker recomputes the sha256 of the script named on the `control:` line: a mismatch is `control-script-changed`, a missing path is `control-script-absent`. The header line must match byte for byte. After them come one row per C or S, with 14 space-separated fields, and the `Q1 ` and `Q2 ` lines:

```text
<seq> C ctl <idx> <cpu> <wall> <ratio> <kept> - - - 0 <digest> <reason>
<seq> S <unit> <idx> <cpu> <wall> <ratio> <kept> <ctl_prev> <ctl_next> <value_ms> <exit> - <reason>
Q1 <label> foreign_cargo_rustc=<n> loadavg1=<x>
Q2 <label> foreign_cores=<x> wall_s=<x> attempts=<a> kept=<k>
```

In a cas log the `Q2` field is `kept_before=<k>`, the kept windows before the window it closes. S units are `hook` (v18) and `cas-window` (cas). Rows alternate C, S, ..., C and start and end with C. A C row is `kept=1` exactly when ratio is at least 0.95 and cpu is at least 0.050. An S row is `kept=1` exactly when its exit is 0 and both adjacent C rows (`ctl_prev` = seq - 1, `ctl_next` = seq + 1) are `kept=1`; its own ratio never gates. Reasons on an S row: `-`, `exit-nonzero`, `ctl-prev-failed`, `ctl-next-failed`; on a C row: `-`, `ratio`, `cpu-floor`. Other lines (`prep:`, `loadavg_before:`, `RESULT`, the final verdict line) are ignored by the checker. Q1 and Q2 record the host (foreign cargo or rustc processes, 1 minute load average, busy cores outside the sampler) and never gate.

## CANNOT-DECIDE texts

Printed on standard error just before the summary line, which carries the same reason.

```text
CANNOT-DECIDE: <id>.C12a: host-not-quiet (paired control: kept <k> of <n> after <a> attempts; controls passed <c> of <m>)
CANNOT-DECIDE: <id>.C12a: control-uncalibrated (quiet <q> of 20 passed; contended <f> of 20 failed)
```

`<id>` is `V-18` for `v18.ts` and `check.ts --unit v18`, `S-07` for `cas.ts` and `check.ts --unit cas`, and `C15` for `calibrate.ts`. The first text has exit 3 with reason `host-not-quiet`. The second has exit 3 with reason `control-uncalibrated` and no timed window is opened. `control-bin-digest`, `infra` and `control-script-absent` also exit 3.

## Limits

A control cannot detect contention that begins and ends inside one I/O sample (one hook event, or one 15 s CAS window). This is disclosed in the G-02 pack text of C12a.7.
