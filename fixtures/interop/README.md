# Interop fixtures

Golden inputs for `napl import`, checked against the public formats on 2026-12-26.

| Fixture | Source |
| --- | --- |
| `git-ai-sessions.note` | Git AI Standard v3.0.0, section 1.2.5, verbatim: https://github.com/git-ai-project/git-ai/blob/main/specs/git_ai_standard_v3.0.0.md |
| `git-ai-legacy.note` | the same document, section 1.2.6, verbatim |
| `agent-trace-example.json` | Agent Trace 0.1.0, section 6.2, re-indented: https://agent-trace.dev/ (schema: https://agent-trace.dev/schemas/v1/trace-record.json) |
| `agents.md` | a small hand-written AGENTS.md seed |

Each `*.expected.json` is the record the import stores for its input.
