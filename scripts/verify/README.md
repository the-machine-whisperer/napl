# Rig summary line, version 1

Every rig, generator and verification script in this repository reports through one JSON line, so that a reader (a person, a CI step, an orchestrating agent) can judge the run mechanically. The producer of the line is the rig. The judge of the line is `check-summary.ts`. This file is the contract in prose.

## The line

A rig prints exactly one line of JSON as the last line of its standard output. Anything else it prints (progress, tables, logs) comes before it, or goes to standard error.

```json
{"v":1,"rig":"V-12","status":"cannot-decide","reason":"not-built","metrics":{},"thresholds":{},"sut":{"bin":null,"rev":null},"seed":null}
```

| key | type | meaning |
|---|---|---|
| `v` | the integer `1` | The contract version. A change to this table is a new version, never a silent edit. |
| `rig` | non-empty string | The verification id (`V-12`) or the slice id of the rig. |
| `status` | `"pass"`, `"fail"` or `"cannot-decide"` | The verdict. |
| `reason` | non-empty string or `null` | Required unless `status` is `"pass"`. Optional when it is. |
| `metrics` | object | What the rig measured. Free-form values. |
| `thresholds` | object | The bars the metrics were judged against. Free-form values. |
| `sut` | object with `bin` and `rev` | The system under test. `bin` is a non-empty path string or `null`. `rev` is a lowercase hex git sha of 7 to 64 digits or `null`. Both keys are always present. |
| `seed` | integer or `null` | The seed of a randomised run, `null` when nothing was randomised. |

All eight keys are required and no other key is allowed. The validator rejects a missing key and an unknown key alike, so a typo cannot pass as a valid line.

## Status and exit code

The process exit code is a function of `status` and of nothing else.

| status | exit code | meaning |
|---|---|---|
| `pass` | 0 | Every threshold holds. |
| `fail` | 1 | The run completed and at least one threshold was missed. A baseline miss is reported, never tuned away. |
| `cannot-decide` | 3 | The run could not reach a verdict. This is never a pass. |

Exit code 2 is a usage error (an unknown subcommand or a bad flag). A usage error prints its message on standard error and prints no summary line.

## Reasons

`reason` is an open vocabulary, and these values are reserved:

- `sut-absent`: the system under test does not exist yet, or the binary the rig was given is missing.
- `not-built`: the rig itself is a stub that has not been implemented.
- `tool-absent:<name>`: a tool the run needs (`clippy`, `pnpm`, `strace`) is not installed.
- `infra`: the host failed in a way unrelated to the system under test.

## The validator

```sh
<rig> | tail -1 | node --experimental-strip-types scripts/verify/check-summary.ts
```

The validator reads standard input, which must hold exactly one line (a trailing newline is allowed), and checks it against the table above. It exits 0 and prints `ok rig=<rig> status=<status> exit=<code>` when the line is valid. It exits 1 and prints one message per defect on standard error when it is not. It exits 2 on a usage error.

A pipe loses the rig's own exit code. To check that the rig's exit code equals the code its status requires, capture the code and pass it in:

```sh
out=$(<rig>); code=$?
printf '%s\n' "$out" | tail -1 | node --experimental-strip-types scripts/verify/check-summary.ts --expect-exit "$code"
```

`--self-test` runs the validator against its own built-in lines and exits 0 when it accepts the 3 valid lines (one per status, with the exit code each derives) and rejects the 5 invalid ones (a missing `v`, a bad status, a null `reason` with `fail`, two lines, text that is not JSON), each for the reason it was written to test.

## Emitting the line from Rust

`crates/napl-bench/src/summary.rs` implements the contract. A subcommand builds a `Summary`, and `Summary::emit` prints the line and returns the exit code for its status. `usage_error` prints a usage message on standard error and returns exit code 2. The subcommands `store`, `history`, `hook`, `redaction` and `drift` of `napl-bench` each live in their own module under `crates/napl-bench/src`. Until a module is implemented it prints a `cannot-decide` line with the reason `not-built` and exits 3.
