# Contract fixtures

One folder per interface of the architecture (I-01 to I-18, without I-15, whose golden files are in `fixtures/interop`). `valid-*` is accepted or produced by the producing code, `invalid-*` is refused or never produced. Each folder holds at least five of each.

| folder | checked by | a fixture holds |
| --- | --- | --- |
| I-01, I-02, I-03, I-05, I-06, I-07, I-08, I-10, I-12, I-13, I-17, I-18 | `crates/napl/tests/contracts.rs` | a tool call, an MCP request, a payload, a prompt event, ops, a decision, a record, a policy, a git integration case, a report, an export, a version pin |
| I-04 | the tests of `crates/napl/src/hook.rs` | a reply and what the harness is sent |
| I-09 | the tests of `crates/napl-sync-api/src/server.rs` | a request body, query or ref name |
| I-11 | `crates/napl-store/tests/contracts.rs` | a record kind and its payload |
| I-14 | the tests of `crates/napl-sync-api/src/query.rs` | the query parameters of `q` |
| I-16 | `crates/napl-sync-api/tests/contracts.rs` | an audit record, checked against the migration's `audit` table |

In I-12, `$OURS` and `$THEIRS` stand for the two snapshot hashes of the case's diverged store. In I-17 the open last bucket of the duration histogram has `"leMs": null`. I-17's export is checked against `napl stats --export` once a build has that command.
