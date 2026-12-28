# NAPL: Not a Programming Language

**What if the prompt _was_ source code?**

You write what you mean, in English, in a `.napl` file. The code that honors it sits beside it, written by you or by
your coding agent. The `napl` toolchain verifies the connection between the two, records every change in a
content-addressed store, and answers for every line: which sentence it implements and which transition wrote it.

```markdown
---
module: greeting
deps: []
roots: [greeting]
targets: [rust]
---

Expose a public function greet that returns the string "Hello, <name>!" for a
borrowed name.
```

napl never writes your code and never calls a model. The default build contains no LLM invocation, no provider
identifier, no model selection and no process execution, and no clock or randomness reaches a semantic path: the same
prompts, dependencies and target always produce the same bytes. Generation happens outside, in whatever agent session you already use; napl is the compiler and the record
around it.

> **Status: an experiment.** NAPL is a bet on one question: can English be a real programming language if the
> toolchain enforces the discipline compilers used to? Expect sharp edges.

## What the toolchain does

- **Both sides are the truth.** The prompt and the code are two spellings of one module. Edit either side: drift is a
  legal, visible, recorded state that `napl status` reports and `napl diff` renders, never a build break.
- **One guarded door.** Code enters through `napl add` and `napl commit`, one transaction that installs the files,
  records a transition in the store, and refuses with a reason and the exact next step when something is wrong.
  Nothing lands half-way.
- **Every sentence maps to lines.** Attribution connects prompt lines to the code lines that implement them.
  `napl blame` answers the reverse direction: which transition wrote this line, and from which words.
- **Tests travel with the prompt.** Pinned cases are data in the prompt itself, in the frontmatter `tests:` list or in
  `::: test` blocks in the body.
- **Everything it knows, it answers.** The store is one canonical JSON document. `napl q` evaluates jq expressions over
  it, `napl prompt` turns selected sections into agent context, and `napl serve` exposes the same answers over local
  HTTP.
- **A CLI that answers in JSON.** Every command prints one JSON object and exits with a stable code. Exit 2 is the
  usage error for the whole binary, and an unknown flag is refused with the nearest declared flag suggested.

## Install

The toolchain is one native binary, `napl`. **Building from source is the only supported install today.** You need git
and a stable Rust toolchain.

```bash
git clone https://github.com/conciv-dev/napl
cd napl
cargo install --locked --path crates/napl
```

Or, without keeping a checkout:

```bash
cargo install --locked --git https://github.com/conciv-dev/napl napl
```

Linux and macOS run the whole loop. On macOS the approval tests have run on Intel only; on Apple silicon napl builds, but
approval has not been tried. Hosted sync is not available.

## Quickstart

With a coding agent, on code you already have:

```bash
napl init --agent claude-code   # or codex, cursor, copilot
napl doctor                     # check the hooks, the MCP server and the store
```

Describe the code in an anchored prompt, land it, and let your agent propose changes to it. Approve them yourself with
`napl review`, in your own terminal. The walkthrough with a real session is in
`apps/site/content/docs/first-session.mdx`.

Or start from a prompt and generate the code:

```bash
napl init                      # create the .napl/ records directory with an empty store
```

Save the prompt above as `greeting.napl` in the same directory, beside `.napl`, then:

```bash
napl check greeting.napl       # confirm the prompt parses under the reader add uses
napl status --module greeting  # read the module's plan: placement root, owned globs
```

Write the code the plan names (`src/greeting.rs`) yourself, or hand the prompt to your coding agent. Then land it and
read it back:

```bash
napl add --module greeting     # stage the working tree as the module's output
napl commit                    # install it through the one guarded transaction
napl blame src/greeting.rs     # per line, the transition that wrote it
napl q '.modules[].name' -r    # query everything the store knows
```

`napl init` answers with a complete minimal prompt and the exact command sequence from writing it through `commit`.
Inside a git repository it also writes the `.gitattributes` lines that keep store files quiet in diffs, and the agent
entry files (`napl-agents.md`, `CLAUDE.md`, `AGENTS.md`) where none exist.

A prompt is found by its `.napl` extension: discovery walks the workspace for `*.napl` files, and a prompt's location
is its placement, so the folder a prompt sits in is the crate or package that receives its code. The built-in targets
are `rust` and `typescript`.

## Commands

`napl help` lists every registered command and `napl help <command>` prints its usage line and flag table. The default
build registers exactly these:

| Command            | What it does                                                                                       |
| ------------------ | -------------------------------------------------------------------------------------------------- |
| `napl init`        | bootstrap a workspace here, or set up an agent harness and git hooks in it                         |
| `napl check`       | report what would stop a prompt file from being added                                              |
| `napl status`      | classify what needs doing, observationally and with zero mutation                                  |
| `napl doctor`      | check the install, pin, harness hooks, store and event log, naming each fix                        |
| `napl stats`       | count one week's napl activity for the project; nothing is sent anywhere                           |
| `napl add`         | stage working-tree files, a module's whole owned tree, or an explicit candidate directory          |
| `napl commit`      | install every staged record in wave order, or one named record, through the one guarded transaction |
| `napl precommit`   | refuse a commit with an undecided policy change, an unanswered prompt or unstaged store objects    |
| `napl postcommit`  | record a capture gap when a commit went past a gate napl precommit holds                           |
| `napl proposal`    | list, show, share or withdraw the amendments drafted for this workspace                            |
| `napl config`      | read or set who this machine's decisions are recorded as                                           |
| `napl merge`       | three-way merge two snapshots, or repair `.napl/store/HEAD` after git stops on it                  |
| `napl drift`       | report where the committed claims and the working tree came apart, as warnings                     |
| `napl export`      | write the project state block for AGENTS.md or Agent Trace records of landed transitions           |
| `napl import`      | read git-ai notes, Agent Trace records or an AGENTS.md as sources                                  |
| `napl reanchor`    | move claims to their new lines by line fingerprint, with no git process                            |
| `napl edit`        | replace exact text in a file and capture the change as a record                                    |
| `napl write`       | write a file's full content from stdin and capture it as a record                                  |
| `napl mv`          | relocate a module's installed files through the guarded commit path                                |
| `napl remove`      | end a module's tenancy: drop its state, delete its files, re-derive the projections                |
| `napl diff`        | render drift between committed outputs and the working tree                                        |
| `napl blame`       | trace a generated file's lines back through the transitions that wrote them                        |
| `napl log`         | read the store's history, per module or workspace wide                                             |
| `napl show`        | inspect one stored object as canonical JSON                                                        |
| `napl cat-file`    | print one stored object's raw bytes                                                                |
| `napl notes`       | attach a note to a recorded transition                                                             |
| `napl surface`     | print a module's recorded public surface                                                           |
| `napl lint`        | diagnose the module graph and scan the target's source files for syntax the pinned grammar cannot parse |
| `napl q`           | evaluate a jq expression over the canonical document                                               |
| `napl prompt`      | materialize the specification prose and pinned cases a selection names                             |
| `napl p`           | the short spelling of `prompt`                                                                     |
| `napl cost`        | price an explicit receipt set under a pinned pricing table                                         |
| `napl hook`        | append one harness event to the local prompt event store and always allow                          |
| `napl mcp`         | serve the napl tools, resources and reconcile prompt over MCP on stdio                             |
| `napl review`      | decide open proposals and policy changes at a terminal a person is using                           |
| `napl adopt`       | accept the committed spec text no approval explains, at a terminal a person is using               |
| `napl spec-sync`   | check a branch against the policy of its base commit, never its own                                |
| `napl ci`          | report a pull request's spec changes, approval state and drift, for a CI job                       |
| `napl watch`       | re-derive the compile output whenever a prompt's content changes                                   |
| `napl serve`       | serve the workspace over local HTTP, with a spec generated from the server                         |
| `napl lsp`         | serve the language server over stdio for editor extensions                                         |
| `napl completions` | emit a shell completion script for bash, zsh or fish, generated from the command registry          |
| `napl fsck`        | verify envelope hashes, kind validity, and causal parent links                                     |
| `napl gc`          | report, or with `--apply` sweep, what no head reaches; `--drop-tips` sweeps unmerged branches too  |
| `napl restore`     | derive, or with `--apply` install, a repair plan from persisted evidence                           |
| `napl recover`     | replay the persisted markers a crash left, deterministically                                       |
| `napl migrate`     | move a branch's store to the contract this napl writes; `--plan` prints the team procedure         |

Usage capture is a separate build: compiled with the cargo feature `agent`, the binary gains one more verb that runs
any agent session in front of `napl-usage-proxy`, a local proxy that records each call's token usage in
`.napl/usage-proxy.jsonl` for `napl cost` to price. The default build spawns no process.

`napl stats --export <YYYY-Www>` writes one JSON file of project-wide counts, with no prompt text, code, names or
per-person figures. Nothing is sent anywhere. The consent text for sharing these files with the napl beta is not
written yet, and a person must approve it before any partner is asked to export.

## The workspace on disk

`.napl/` at the workspace root holds the records, and it is committed with your code:

- `.napl/store/`: the content-addressed store. Every object is named by the SHA-256 of its typed envelope, history is
  append-only, and `HEAD` moves by compare-and-swap.
- `.napl/attribution/<module>.yaml`: the attribution view of each committed module, the prompt-line to code-line
  mapping the language server reads.
- `.napl/store/proposals/<id>`: the object names of a proposal a person approved or `napl proposal share` published,
  with its approving decisions.
- `.napl/store/provenance/<transition>`: who asked for each landed proposal, and who decided.
- `.napl/policy.json`: the optional review policy.

A draft, a rejection, the captured prompts and how each was disposed of stay on your machine, in the workspace's data
directory under `$XDG_DATA_HOME/napl/workspaces/`.

Manifests (`Cargo.toml`, `package.json`) are yours: the toolchain never owns, installs or rewrites one, and `napl status`
only diagnoses a crate directory missing its manifest or a module placed in a crate the workspace manifest does not
list. In a crate's `lib.rs` napl derives the `pub mod` lines and the `registry()` function, and every other line is yours;
no module owns the file.

## Editors and tools

- **VS Code** (`apps/vscode`): syntax highlighting plus the language server, run as `napl lsp`. Loaded from a checkout;
  it is not in any marketplace.
- **TextMate grammars** (`@napl-lang/grammar`): highlighting for `.napl` prompts and `.mapl` margin notes. The grammar
  and the VS Code extension also accept the single-code-point emoji aliases of the extension (`.🧑` for a prompt,
  `.🤖` for margin notes); `examples/greeting.🧑` is spelled that way. CLI discovery reads `.napl` files only.
- **SDK** (`@napl-lang/sdk`): spawns `napl serve` and reads the canonical document, the docs envelope and the change
  stream, with types generated from the server's own OpenAPI description.

## Development

A pnpm and [turborepo](https://turborepo.dev) monorepo around a three-crate Cargo workspace. Node >= 22, corepack and
stable Rust are required; the pnpm version is pinned by the root `packageManager` field.

```bash
corepack pnpm install
cargo build --release --locked -p napl     # the napl binary, at target/release/napl
cargo test --workspace
cargo clippy --workspace --all-targets
corepack pnpm lint                         # oxlint, scripts/check-content.ts, oxfmt --check
corepack pnpm test                         # the oxlint rule tests and the e2e-contract checks
corepack pnpm --filter site dev            # the documentation site on its own vite server
```

`pnpm lint` needs a napl binary: `scripts/check-content.ts` compares the command list above with the registry of
`$NAPL_BIN` (or `napl` on `PATH`) and fails when it cannot run one.

### Repo layout

```
crates/napl              the napl binary: CLI, language server, local server
crates/napl-store        the content-addressed store
crates/napl-usage-proxy  the usage-capture proxy behind the agent feature
packages/napl-sdk        @napl-lang/sdk: the client for napl serve
packages/napl-grammar    @napl-lang/grammar: TextMate grammars for .napl and .mapl
packages/napl-editor     @napl-lang/editor: the CodeMirror playground and replay UI
packages/napl-wasm       @napl-lang/wasm: the prebuilt wasm package the site playground loads
packages/bundle-size     @napl-lang/bundle-size: the CI bundle-size gate
apps/site                the documentation site
apps/vscode              the VS Code extension
npm/napl-lang            the published napl shim that resolves the platform binary
npm/binary-*             per-platform binary packages (@napl-lang/binary-<triple>)
tools, scripts           oxlint rules, e2e-contract checks, the content guard, git hooks
examples/greeting.🧑     a sample prompt spelled with the emoji alias
```

The toolchain describes itself in NAPL. Each crate's logic is specified by the `.napl` prompts inside its directory
(`crates/napl/napl.napl`, `commands.napl`, `query.napl`, `serve.napl`, `agent.napl`,
`crates/napl-store/napl-store.napl`, `crates/napl-usage-proxy/usage-proxy.napl`), and the root `.napl/` holds the
toolchain's own records. Those prompts and the code are the governing truth; where this file disagrees with them, they
win.

> History: before the three-crate workspace, the toolchain lived under `rust/` with its prompts in `src/*.napl`, a
> `napl gen` command ran the coding agent itself, and a golden corpus under `conformance/` was the acceptance gate. All
> three are gone; git history holds them.
