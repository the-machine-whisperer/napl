# Interop fixtures

Golden inputs for `napl import`, checked against the public formats on 2026-12-26.

| Fixture | Source |
| --- | --- |
| `git-ai-sessions.note` | Git AI Standard v3.0.0, section 1.2.5, verbatim: https://github.com/git-ai-project/git-ai/blob/main/specs/git_ai_standard_v3.0.0.md |
| `git-ai-legacy.note` | the same document, section 1.2.6, verbatim |
| `agent-trace-example.json` | Agent Trace 0.1.0, section 6.2, re-indented: https://agent-trace.dev/ (schema: https://agent-trace.dev/schemas/v1/trace-record.json) |
| `agents.md` | a small hand-written AGENTS.md seed |
| `git-ai-unresolved.note` | hand-written after the same standard: a quoted path, a human key, two keys with no record, and members the import drops |
| `agent-trace-stream.jsonl` | hand-written after Agent Trace 0.1.0: two records as a stream, a contributor on one range, a conversation with no contributor, a file with none |

Each `*.expected.json` is what the import stores for its input, a list where the input holds several records, and
`agents.expected.napl` is the prompt it drafts. The hand-written inputs are not output of git-ai or of an Agent Trace
writer. `crates/napl/tests/interop.rs` imports every input here and fails on one without an expected file.
