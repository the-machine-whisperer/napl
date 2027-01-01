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
| `sut` | object with `bin` and `rev` | The system under test. `bin` is a non-empty path string or `null`. `rev` is a lowercase hex git sha of 7 to 40 digits or `null`. Both keys are always present. |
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

The full list of eleven follows under "Reason vocabulary".

## Reason vocabulary (Z-2 v2)

`reason` stays an open string, and the validator accepts each of these eleven reasons on a line whose status needs one:

- `sut-absent`, `not-built`, `tool-absent:<name>`, `infra`: as above.
- `n-mismatch`: the corpus holds a different n from the one the plan pins.
- `corpus-undersized`: the corpus holds fewer items than the rig needs.
- `rules-protocol`: the rules command broke the redaction rig's command protocol.
- `host-not-quiet`: fewer than the required number of timing samples survived the quiet-host filter.
- `net-assert-control-unflagged`: the network assertion's control probe was not flagged, so a clean result proves nothing.
- `reference-absent`: the reference binary or fixture a comparison needs is missing.
- `vacuous-run`: the run executed no test or no case.

The validator rejects a key outside the eight above, a `sut` key outside `bin` and `rev`, and a non-null `sut.rev` that is not 7 to 40 lowercase hex digits.

## Gates of the toolchain

Every gate takes the binary under test from `NAPL_BIN` and, where it says so, `NAPL_SYNC_BIN` and `NAPL_SYNC_API_BIN` (the `napl-sync-api` server). Without one of them, or without a tool it names, it answers `cannot-decide`.

- `supply-chain.sh [--online]`: V-29, licences, bans, sources, the SBOM and the secrets inventory; `--online` adds the advisory checks. Needs cargo-deny, cargo-cyclonedx and node; online also cargo-audit and pnpm.
- `injection.sh`: V-35, needs `NAPL_BIN`, git and node. Hostile teammate text, and hostile anchors, module names and file names, are read back from the session-start digest, the prompt note, the AGENTS.md block, `napl_state`, `napl_context`, the MCP resources and the MCP prompts. A module name of plain words is counted as `bareName`, not as a failure.
- `blackhole.sh`: V-24, needs `NAPL_BIN`, `NAPL_SYNC_BIN`, git and an unprivileged `unshare --net`.
- `ci-action-e2e.sh`: V-26, needs `NAPL_BIN`, git, node, jq and the mikefarah yq.
- `docs-coverage.sh`: V-47, needs `NAPL_BIN`, git, python3, node and an installed workspace (`pnpm install`).
- `managed-install.sh`: V-42, needs `NAPL_BIN`, git, python3 3.11 or newer, and claude, prek, husky and lefthook, each on PATH or named by `CLAUDE_BIN`, `PREK_BIN`, `HUSKY_BIN` or `LEFTHOOK_BIN`.
- `canary.sh --local`: V-22, needs `NAPL_BIN`, `NAPL_SYNC_BIN`, git, cargo, gzip and python3. It runs a test of the crate with `--offline`.
- `proposal-class-l.sh`: V-48, needs what `canary.sh` needs, `NAPL_SYNC_API_BIN` and the PostgreSQL 17 tools.
- `retention-erasure.sh`: V-41, needs `NAPL_BIN`, node, `NAPL_SYNC_API_BIN` and PostgreSQL 17 (`initdb` on PATH, else docker with a local `postgres:17-alpine`).
- `version-skew.sh`: V-33, needs `NAPL_BIN`, `NAPL_OLD_BIN` (a contract-4 napl, which `ci-old-napl.sh` builds), `NAPL_SYNC_BIN`, `NAPL_SYNC_API_BIN`, the PostgreSQL 17 tools, jq, node and the full git history.
- V-28, `pnpm -s --filter web test:a11y`: needs `NAPL_SYNC_API_BIN`, the PostgreSQL 17 tools, cargo and Playwright Chromium.
- V-32, `cargo run -p napl-bench -- telemetry-schema`: needs `NAPL_BIN`.
- V-43, `cargo run --release -p napl-bench -- mcp --n 200`: needs `NAPL_BIN`. No workflow runs it at full size, because making its workspace takes hours.
- `approval-forgery.sh --napl <bin>`: V-34, needs `script` and, for channel 12, `napl-sync`.
- `git-merge.sh --napl <bin> --git <bin>`: V-14, needs node. A run below 100 cases or 50 runs, or without merge renames, is `cannot-decide`.
- `sas-landing.sh`: V-36, needs `NAPL_BIN` (or `--napl <bin>`), git and jq. Twenty spec-as-source landing cycles, with `napl status` and `napl fsck` read after every step.
- `release-dryrun.sh`: V-30. `--local` needs cargo, npm, node and git on Linux x86-64; `--dispatch` needs an authenticated gh.
- `release-version.sh [<tag>]`: needs node. The crates `napl` and `napl-sync`, the npm package `napl-lang`, its platform packages and its optional dependencies carry one version, which it prints; with a tag, the tag is `v` and that version. The `Release` workflow runs it before any build, and `release-dryrun.sh --self-test` and `--local` call it. A person raises the version by editing those files; nothing writes it.
- `check-summary.ts`: the validator described below, needs node.
- `forgery/` holds the channels of `approval-forgery.sh`, `sync-cas/` the compose file of the hosted tests and their rig, and `c15/` the paired-control sampler of the I/O-bound timings, with its own README; no workflow runs it, because a shared runner is not the quiet host it needs.

Helpers of the `Gates` workflow:

- `ci-judge.sh <rig command>`: runs a rig, shows its output and exits 0 only when its last line is a valid summary with `pass`.
- `ci-tools.sh <dir> <tool>...`: downloads pinned tools and checks each against the hash it holds.
- `ci-old-napl.sh <dir>`: builds the contract-4 napl from this repository's history.
- `canary-lib.sh`: sourced by `canary.sh` and `proposal-class-l.sh`, never run by itself.

## Not run by a workflow

- `approval-forgery.sh`: channel 12 has no push contract to try, so the script answers `cannot-decide` on every host.
- `git-merge.sh`: its staging layer needs `napl precommit --store-index`, which napl does not have, so it cannot pass.
- `canary-lib.sh`: a library, run through the two scripts that source it.

## Command protocols of the rigs

Two rigs run the system under test as an external command. Both pass a command line, never a path, so a shell-quoted argument list works.

### `napl-bench drift --reanchor <oracle|null|command>`

The re-anchorer under test for V-27 and S-05. `oracle` answers from `truth.jsonl` and `null` answers nothing. Any other value is a command the rig starts once per case. The rig writes one JSON line to the command's standard input and reads the last line of its standard output:

```text
request  {"v":1,"op":"reanchor","case":<id>,"kind":"commit"|"chain","repo":<id>,"base":<rev>,"head":<rev>,"via":[<sha>...],"before":<dir>,"after":<dir>,"claims":[{"id","file","start","end"}...]}
reply    {"claims":[{"id","file","start","end"} or {"id","deleted":true}...],"uncovered":[{"file","start","end"}...]}
```

`before` and `after` hold the files the diff touches as of `base` and `head`, at their paths. Claim lines are 1-based and inclusive at `base`. A claim missing from the reply counts as lost. `uncovered` lists the changed lines at `head` that no claim covers (commit cases only) and may be left out. Exit 126 or 127 is `cannot-decide` with reason `sut-absent`, and any other failure is `cannot-decide` with reason `sut-error`. Without `--reanchor` the S-05 run is `cannot-decide: sut-absent`. `napl-bench drift --help` is the full text.

### `napl-bench hook --hook-cmd <command>` and the hook-stub

The hook rig runs `<command> <harness> <event>` once per replayed event, with the event payload on standard input, and judges the exit code and the latency. `--hook-cmd` and `--reference-stub` are exclusive, and one of them is required.

`--reference-stub` swaps the command for the in-rig stub, `napl-bench hook stub <harness> <event>`. The stub reads standard input to its end, appends `{"harness","event","bytes"}` to the file named by `NAPL_BENCH_HOOK_LOG` (or to `stub.log` under `NAPL_BENCH_DATA_DIR`), and exits 0. A run against the stub measures the rig and a trivial fail-open hook, not napl's hook, so a `pass` carries `metrics.sut_kind` equal to `reference-stub` and a `reason` that begins `reference-stub:`. Only a run with `--hook-cmd` decides a hook budget.

The rig's scratch is `napl-bench-hook` under the system temporary directory unless `--scratch` names another one. A scratch inside a napl workspace is `cannot-decide` with an `infra` reason, because the hook under test would read that workspace.

### `napl-bench telemetry-schema` (V-32) and `napl-bench mcp --n <calls>` (V-43)

Both take the binary under test from `--napl-bin` or `NAPL_BIN`, work under the system temporary directory and run their control first or with the result: `cannot-decide` with an `infra: control-unflagged` reason when a planted fault is not reported.

- `telemetry-schema` seeds 1,000 sessions (`--sessions`, `--seed`, default 1) with canaries, then judges the binary's `napl stats --export` file against the golden field set of the crate, for one developer and for two. It reads no export of another machine and judges no consent text.
- `mcp` measures `napl_state` (digest), `napl_propose` and `napl_check` over MCP stdio on a workspace of 200 modules, 50,000 covered lines and 10,000 transitions that it makes with the binary under test. Making it takes hours: `--workspace <dir>` keeps it for the next run. A workspace or call count below that of the row is never a pass. A missed bar on a host whose CPU controls did not keep their CPU is `cannot-decide: host-not-quiet`. `--stand-in-delay-ms <ms>` measures a late stand-in server instead of napl.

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

`--self-test` runs the validator against its own built-in lines and exits 0 when it accepts every valid line (one per status, one per reason in the vocabulary, and `--expect-exit` matching the derived code) and rejects every invalid one (a missing `v`, a bad status, a null `reason` with `fail`, two lines, text that is not JSON, an extra top-level key, an extra `sut` key, a bad `sut.rev`, and `--expect-exit` differing from the derived code), each for the reason it was written to test.

## Emitting the line from Rust

`crates/napl-bench/src/summary.rs` implements the contract. A subcommand builds a `Summary`, and `Summary::emit` prints the line and returns the exit code for its status. `usage_error` prints a usage message on standard error and returns exit code 2. The subcommands `store`, `history`, `hook`, `redaction`, `drift`, `mcp` and `telemetry-schema` of `napl-bench` each live in their own module under `crates/napl-bench/src`. Until a module is implemented it prints a `cannot-decide` line with the reason `not-built` and exits 3.
