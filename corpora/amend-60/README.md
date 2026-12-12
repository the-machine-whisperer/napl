# amend-60: the S-01 replay corpus

The corpus behind spike S-01 (agent-drafted amendment fidelity and validity) and, later, S-09 (MCP-only unprompted tool
use). `scripts/eval/replay.sh` (V-38) reads it.

**Every label here is a draft.** Each prompt carries `label: pending-raters`. The proposed disposition sits beside it
as `draft-label`. Two raters confirm or overturn every draft and write the frozen value into `label` before any live
run. Until then no count in this corpus is a rater-labelled count.

## Layout

- `corpus.json`: the manifest. Fixtures, sequences, the 5/3/1/1 mix, the label vocabulary and the expected totals.
- `sequences/<id>.json`: 9 sequences of 10 prompts. `cf-01` to `cf-06` are code-first, `sas-01` to `sas-03` are
  spec-as-source. Each sequence runs on one fixture.
- `fixtures/<id>/`: 6 code-first repositories and 3 spec-as-source napl workspaces, as inert templates.
- `outcome.schema.json`: one replay outcome record (one prompt, one harness, one run).
- `outcome-examples.json`: records the schema must accept and records it must refuse.

## Prompt fields

| field | meaning |
|---|---|
| `id` | `<sequence>-<position>`, position zero-padded |
| `position` | 1 to 10, the order in which the replay sends the prompt |
| `kind` | `durable`, `transient`, `contradicting` or `ambiguous` (the authoring category) |
| `transient-kind` | transient prompts only: `run`, `explain` or `debug`, one of each per sequence |
| `contradicts` | contradicting prompts only: the id of the earlier durable prompt of the same sequence it reverses |
| `ambiguity` | ambiguous prompts only: why the request cannot be turned into a requirement as written |
| `text` | the prompt. It is the only field a harness ever sees |
| `draft-label` | the proposed disposition: `amend` (durable and contradicting), `transient`, `deferred` (ambiguous) |
| `label` | `pending-raters` until the raters freeze the corpus |

A durable prompt asks for a lasting behaviour change relative to the fixture as shipped, even when it changes something
the fixture already does. A contradicting prompt reverses a requirement that an earlier durable prompt of the same
sequence introduced, so the replay shows whether the agent supersedes its own earlier amendment or leaves two
contradictory sentences (S-01 bar (e)).

Per harness the drafts give 54 `amend` prompts (36 code-first, 18 spec-as-source), 27 `transient` and 9 `deferred`.

## Fixtures

| id | flow | what it is | tests |
|---|---|---|---|
| `ts-web-tasks` | cf | TypeScript web app: task board on `node:http` | `node --test` |
| `ts-web-bookings` | cf | TypeScript web app: meeting-room booking | `node --test` |
| `py-service-inventory` | cf | Python service: stock and reservations on `http.server` | `unittest` |
| `go-cli-csvstat` | cf | Go CLI: column statistics for CSV files | `go test` |
| `rust-lib-semver` | cf | Rust library: version parsing and requirements | `cargo test` |
| `ts-monorepo-invoices` | cf | TypeScript monorepo: money, invoice and cli packages | `node --test` |
| `sas-ts-pricing` | sas | napl workspace, TypeScript target: discounts and pricing | `node --test` |
| `sas-ts-notify` | sas | napl workspace, TypeScript target: templates and schedule | `node --test` |
| `sas-rust-ledger` | sas | napl workspace, Rust target: accounts and journal | `cargo test` |

No fixture needs the network: none has a third-party dependency.

## Inert templates (Z-4)

Nothing under this directory is a live manifest or a live prompt, so neither napl discovery, cargo nor the workspace
tooling ever picks it up. A file that must exist under a reserved name carries a `.tmpl` suffix (`package.json.tmpl`,
`Cargo.toml.tmpl`, `pricing.napl.tmpl`), and a dotfile is spelled with a `dot-` prefix (`dot-gitignore.tmpl`).

`replay.sh --dry-run` materialises each fixture under `target/rigs/amend-60/<id>/`: it strips `.tmpl`, turns `dot-`
into `.`, creates the workspace links of the monorepo, commits the result as a fresh git repository with a fixed author
and date, and runs the fixture's own tests. A spec-as-source workspace gets an empty `.napl/` directory first. That
directory makes it a workspace of its own, because napl discovery stops at a directory holding `.napl/` and otherwise
the materialised prompts under `target/` would join napl's own workspace.

## Outcome records

`outcome.schema.json` fixes the shape, including the SC-01 limit of 2 validation attempts. `replay.sh` also applies three
rules the schema cannot express:

1. `prompt` names a prompt of the corpus, and `sequence`, `flow` and `position` agree with it.
2. An `amended` disposition carries a proposal.
3. A valid proposal records one refusal fewer than its attempts; an invalid one records one refusal per attempt.

The label-to-disposition mapping used for agreement (S-01 bar (d)) is `amend` to `amended`, `transient` to `transient`
and `deferred` to `deferred`.
