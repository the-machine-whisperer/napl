<!-- intent-skills:start -->
## Skill Loading

Before editing files for a substantial task:
- Run `pnpm dlx @tanstack/intent@latest list` from the workspace root to see available local skills.
- If a listed skill matches the task, run `pnpm dlx @tanstack/intent@latest load <package>#<skill>` before changing files.
- Use the loaded `SKILL.md` guidance while making the change.
- Monorepos: when working across packages, run the skill check from the workspace root and prefer the local skill for the package being changed.
- Multiple matches: prefer the most specific local skill for the package or concern you are changing; load additional skills only when the task spans multiple packages or concerns.
<!-- intent-skills:end -->

# AGENTS.md

Operational rules for agents and contributors in this repo. The product story lives in README.md; this file is the non-negotiables that keep work consistent. Every rule here exists because its violation was caught in review: treat them as failed tests, not suggestions.

## Source of truth

- The crate `.napl` prompts and the committed code are the spec of CLI behavior: `crates/napl/napl.napl`, `commands.napl`, `query.napl`, `serve.napl`, `agent.napl`, `hook.napl`, `mcp.napl`, `proposals.napl`, `interop.napl`, `review.napl`, `adopt.napl`, `merge.napl`, `migrate.napl`, `kinds.napl`, `drift.napl`, `reanchor.napl`, `stats.napl`, `crates/napl-store/napl-store.napl`, `store-kinds.napl`, `store-linemap.napl`, `store-merge.napl`, `store-pack.napl`, `crates/napl-usage-proxy/usage-proxy.napl`. Green `cargo test --workspace` is the gate for toolchain changes; its byte-pinned goldens (`crates/napl/tests/snapshots/`) must be edited only when explicitly sanctioned, never incidentally.
- Runner: `cargo test --workspace` at the repo root, the Cargo workspace of `crates/napl`, `crates/napl-store` and `crates/napl-usage-proxy`.
- The `.napl` prompts inside each crate directory are source (the folder is the crate); the root `.napl/` (store, attribution) is toolchain-owned state, never hand-edit it.

## Commands

The registry of the default `napl` build, as `napl --help` prints it (`scripts/check-content.ts` fails `pnpm lint` when this list and the registry differ):

- Landing code: `napl init`, `napl check`, `napl status`, `napl doctor`, `napl add`, `napl commit`, `napl edit`, `napl write`, `napl mv`, `napl remove`.
- Capture and review: `napl hook`, `napl mcp`, `napl proposal`, `napl review`, `napl adopt`, `napl config`, `napl spec-sync`, `napl precommit`, `napl postcommit`.
- Drift, merging and re-anchoring: `napl drift`, `napl merge`, `napl reanchor`.
- Pull request checks: `napl ci`.
- Interop: `napl export`, `napl import`.
- Reading the store: `napl diff`, `napl blame`, `napl log`, `napl show`, `napl cat-file`, `napl notes`, `napl surface`, `napl lint`, `napl q`, `napl prompt`, `napl p`, `napl cost`, `napl stats`.
- Serving and editors: `napl watch`, `napl serve`, `napl lsp`, `napl completions`.
- Store maintenance: `napl fsck`, `napl gc`, `napl restore`, `napl recover`, `napl migrate`.

## Code style (all languages)

- Zero code comments. Write self-explanatory code. (Rust keeps existing `///` doc-comment style where the crate already uses it.)
- Functions, not classes. No IIFEs.
- TypeScript only for JS surfaces: no authored `.js`/`.mjs` files. Node scripts are `.ts` (native type stripping). Exceptions: generated artifacts (wasm pkg) and the published npm shim (`npm/napl-lang/bin`, CommonJS by design).
- Filenames: kebab-case everywhere. Component names stay PascalCase; files do not.
- Formatting/linting: oxfmt + oxlint at the root. `pnpm lint` runs oxlint, the content checks, and `oxfmt --check`; auto-format with `pnpm exec oxfmt --write .`. No semicolons, single quotes, printWidth 120. Run lint before finishing.
- No em dashes anywhere, including inside string literals and test names. Use a comma, colon, or period.
- No emoji anywhere, with one exception: the two NAPL file-extension alias code points U+1F9D1 and U+1F916. The three `napl/*` oxlint rules (`napl/no-comments`, `napl/no-em-dash`, `napl/no-emoji`, custom rules in `tools/oxlint/napl-rules.js`) plus the content check folded into `pnpm lint` (`scripts/check-content.ts`, em dashes and emoji over `apps/site/content`) enforce comments, em dashes, and emoji mechanically, so a violation fails lint rather than review.
- Strict TS: no `any`, no `as` escapes, named exports.

## UI work (apps/site, packages/napl-editor)

- Assemble from packages: fumadocs-ui, radix-ui, react-resizable-panels, @uiw codemirror themes, lucide. Never hand-roll UI primitives. `~/Public/web/aidx/apps/site` is the design reference of record.
- No raw `<pre>`: every code surface goes through a highlighted component (CodeMirror or the shiki CodeBlock pipeline).
- Editors: dark theme (self-contained palette, never rely on bare `--fd-*` vars, they don't exist), Geist Mono via `--napl-mono`, bounded heights with internal `.cm-scroller` scroll. Editors never grow to content height; pages never scroll because of an editor.
- SSR fallbacks must be pixel-equivalent to the hydrated component and generated from the same fixture data: one source of truth, zero layout shift, identical text.
- User-facing copy: no "tab/pane/panel", no slop, destination-named actions ("Go to src/greeting.ts:1"), real-editor language. If a label wouldn't appear in VS Code or a well-edited book, rewrite it.
- Verification is visual: playwright e2e (aidx vitest.e2e pattern) plus screenshots at 1440×900 and 1280×720 in BOTH site themes, and you must actually look at every screenshot. curl/status-codes are banned as UI evidence. jsdom green means nothing.
- Never touch the dev server on :4600, run your own vite on a free port.
- New `useState`/`useEffect`/`useRef` usage requires maintainer or orchestrator approval, enforced by `napl/approved-react-hooks`; approval is recorded as an allowlist addition in `tools/oxlint`.
- Tailwind + tokens only for component styling: `className` may use only Tailwind utilities or `.cm-*` classes; custom-token classNames like `napl-playground__tab` are banned — use utilities or arbitrary values (`bg-[var(--napl-bg)]`), enforced by the `napl/tailwind-only-classnames` oxlint rule (`tools/oxlint`). Authored CSS may only target `.cm-*` class selectors (element/`:root`/attribute/at-rule base and token layers are allowed), asserted by `tools/oxlint/test-authored-css-selectors.ts`. The `--napl-*` surface palette lives in `packages/napl-editor/src/styles.css` on `[data-napl-surface]`, so `@napl-lang/editor` styles standalone; both gates run via `pnpm test` (the root oxlint gate suite), prek, and CI.

## Toolchain work

- napl has no generate command: the agent session writes the code, and `napl add` then `napl commit` land it. Land strictly foreground (Bash timeout 600000), one module at a time. Never background a land; never end a turn to "wait".
- Prompt edits: `deps:` frontmatter is the single dependency declaration (enforced by the compile derivation and `napl lint`). Where deps exist, the body keeps the imperative "use its public API, do not reimplement its types or logic". Dep-enumeration prose is redundant; behavioral imperatives are load-bearing spec: know the difference before trimming.
- Expected-no-op discipline: a regen after a prompt edit that keeps its meaning should produce 0 file patches (`napl diff <target-name>` empty). A regen that produces real patches means the prompt lost or gained meaning: stop and investigate, do not plow on.
- Escape-hatch discipline for modules that won't converge in 3 attempts: record the module and reason in its prompt prose. Never force convergence.
- Gate battery after toolchain changes: `cargo test --workspace` (snapshot goldens byte-identical), `cargo clippy --workspace --all-targets` clean, `napl status` fully clean.

## Codebase analysis (fallow)

- Before finishing a task, run `pnpm exec fallow audit --changed-since main --format json` and fix anything it flags as INTRODUCED: dead code, unused exports or dependencies, duplication, complexity, circular deps. Fallow builds the whole module graph, so it catches cross-file dead code and unused deps that are invisible from a single file.
- Before deleting a supposedly-unused export, verify with `pnpm exec fallow dead-code --trace 'file.ts:Symbol'`. A "USED but file unreachable" result means a missing entry point, not dead code, so do not delete it.
- Config is `.fallowrc.json`. It ignores the byte-sensitive and generated trees (every `.napl/`, `apps/site/src/fixtures/`, `apps/site/test/e2e/`, wasm `pkg`, `*.gen.ts`, `*.d.ts`) and lists the five published binary packages under `ignoreDependencies` so they never read as unused. CI runs the same audit (`.github/workflows/fallow.yml`).

## Commit hooks (prek)

- `prek` (devDep `@j178/prek`, config `.pre-commit-config.yaml`) runs oxfmt then oxlint on staged files. The `prepare` script auto-installs the hook on `pnpm install`; there is no per-clone step. The byte-sensitive and generated trees (any `.napl/`, `dist`, `build`, `.turbo`) are excluded from both hooks.
- The hook entries call the binaries directly from `node_modules/.bin` (resolved via `git rev-parse --show-toplevel`), never through `pnpm exec`. Going through `pnpm exec` inside a hook triggers pnpm's verify-deps-before-run install against the stashed (committed) manifest, which uninstalls the very devDeps the hook needs and then fails with `ERR_PNPM_RECURSIVE_EXEC_FIRST_FAIL: Command "oxfmt" not found`. Do not reintroduce `pnpm exec` there.
- If a hook run races the index and aborts (a `.lock.lock` file-lock error or a stash-restore conflict on a large working tree), recover with `pnpm exec oxfmt --write .` then `git commit --no-verify`. Whole-project gates (typecheck, tests) are not in the hooks; run them manually.

## Process

- Agents never commit or stage: the orchestrator verifies and commits with explicit-path staging. Broad `git add` with concurrent agents has burned us; don't.
- Keep a running handoff file in the session scratchpad updated after every completed item: assume you can be terminated at any moment and a successor continues from that file alone.
- pnpm repair when the workspace breaks mid-run: `corepack pnpm install --no-frozen-lockfile --config.confirmModulesPurge=false` at the root.
- If a decision isn't yours to make (scope change, golden edit, convention change), stop and report, don't decide by momentum.
