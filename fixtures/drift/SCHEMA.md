# Drift corpus v1 (`fixtures/drift`)

The corpus behind spike S-05 (re-anchoring accuracy) and the candidate pairs of spike S-06 (semantic drift judge). It is
data, not a package: nothing here is built, linted or discovered as a napl module. `scripts/corpus/build-drift.ts`
rebuilds every generated file and checks the whole corpus.

```sh
node --experimental-strip-types scripts/corpus/build-drift.ts --build
node --experimental-strip-types scripts/corpus/build-drift.ts --verify
```

Both modes clone each repository (bare, public https, no credentials) into `target/rigs/drift/<id>.git`, which is
gitignored. `--clones <dir>` points them at another directory. `--verify` prints one rig summary line (v1) as the last
line of stdout and exits 0 on pass, 1 on fail and 3 when a clone cannot be made.

## No third-party source text

The committed files hold repository ids, commit SHAs, paths, line numbers and sentences written for this corpus. They
never hold a line of the repositories' code. A consumer materialises the code from the clone at run time
(`git cat-file blob <sha>:<path>`). `--verify` rejects any unexpected key in a row and any pair sentence that contains a
code line of its region verbatim.

## Provenance note (N24)

Decision N24 approved the licence list below and recorded two facts about third-party material.

- The 4 claims that sit on vendored third-party files under mobx `website/static/` are kept: `s-mobx-4d22593dde33-1`
  (`react-with-addons.js`), `-3` (`JSXTransformer.js`), `-4` (`codemirror/javascript/javascript.js`) and `-5`
  (`codemirror/javascript/test.js`). The repository's MIT licence does not cover those vendored files, but the corpus
  holds only the repository id, the commit SHA, the path and the line numbers of a claim, never a line of the file, so
  no third-party text is committed.
- The S-07 rig pins MinIO to a `bitnamilegacy` image digest because the official images could not be pulled. That
  digest is for rig use only and is never hosted.

## Licences

Every repository is under one of these SPDX licences, which allow the code to be read and processed as data: MIT,
Apache-2.0, BSD-2-Clause, BSD-3-Clause, ISC, MPL-2.0 (MPL-2.0 for data use only). `--verify` checks that each `spdx`
value is in this list, that the licence file at the pinned SHA carries the licence's identifying text, and that the
same holds at the parent of every sampled commit and at the base of every chain.

## Files

All JSON Lines files hold one object per line, keys in the order given, and end with a newline. Lines are 1-based and
ranges are inclusive.

- `repos.json`: `[{id, url, sha, spdx, language}]`. 20 repositories: 8 `typescript`, 6 `python`, 3 `rust`, 3 `go`,
  each pinned by a full commit SHA. Every sampled commit is an ancestor of the pinned SHA.
- `commits.jsonl`: `{repo, parent, commit, categories}`. 500 non-merge commits with exactly one parent. `categories`
  is a non-empty subset of `rename`, `move`, `format`, `extract`, `unrelated`, in that order.
- `claims.jsonl`: `{id, repo, commit, file, start, end, chain}`. A claim is a line range in `file` at the parent of
  `commit`. Single-commit claims have `chain: null`: exactly 5 per sampled commit, 2,500 rows. Chain claims carry the
  chain id and `commit` is the chain's first commit, so the range is at the chain's base: 10 per chain, 500 rows.
- `truth.jsonl`: `{claim, file, start, end}` for a claim that survives, at the child (for a chain claim, at the chain's
  last commit), or `{claim, deleted: true}`. One row per claim, in the order of `claims.jsonl`.
- `chains.jsonl`: `{id, repo, commits, claims}`. 50 chains of 10 commits each, linear (each commit's only parent is the
  previous one), with the ids of their 10 claims.
- `pairs.jsonl`: `{id, repo, commit, file, start, end, sentence, label}`. 100 unlabeled candidate pairs for S-06. The
  range is at `commit` itself (the child). `sentence` is written for this corpus. `label` is `null` until two raters
  label the pair `consistent`, `code-deviates`, `spec-outdated` or `unclear`.
- `pair-targets.jsonl`: `{id, target}`. The label each sentence was written to aim at: 40 `consistent`, 30
  `code-deviates`, 20 `spec-outdated`, 10 `unclear`. It exists so the mix can be checked. It is withheld from raters:
  rater packets are built from `pairs.jsonl` only and never hold a `target` key or any `pair-targets.jsonl` content, so
  the raters' labels, not the targets, are the S-06 ground truth (RF-05, RF-32; consumed at S-06, G-05).

## Diffs

Every diff is `git diff -M50% -C50% -U0 --inter-hunk-context=3 --diff-algorithm=myers --indent-heuristic` between the
parent and the commit, with git's system and global configuration disabled, `core.quotePath=off` and a rename limit
of 100,000. The pinned n and the byte-identical `truth.jsonl` hold for the git version that `--verify` reports.

## Categories

A commit's categories come from its diff alone, by these rules. A source file is a `.ts`, `.tsx`, `.mts`, `.cts`,
`.js`, `.jsx`, `.mjs`, `.cjs`, `.py`, `.rs` or `.go` file outside `node_modules/`, `vendor/`, `dist/` and
`third_party/`, and not a `.d.ts` or `.min.js` file.

- `format`: every touched file is modified in place (no add, delete, rename or copy), and two checks hold. First,
  every hunk has the same loosely normalised text before and after: whitespace removed everywhere; in JS, TS and
  Python files also `,` and `;` removed and `'` treated as `"`; in Rust and Go files also `,` removed. Second, each
  whole file has the same strictly normalised text before and after: the same removals, but only outside string
  literals (whose contents, whitespace included, must not change, nested template literals included), comment text
  compared with runs of whitespace collapsed and comment line breaks ignored, and in Python the indentation depth of
  every logical line kept. This is the change a formatter makes (prettier, oxfmt, black, rustfmt, gofmt); a change
  of words in a comment, of spacing inside a string, or of Python block structure is not formatting. A `format` commit
  has no other category, so a format-only commit is one whose categories are exactly `["format"]`.
- `move`: a source file is renamed into another directory.
- `rename`: a source file is renamed within its directory, or at least 3 changed line pairs differ only by one
  identifier replaced by another (both at least 3 characters), the same replacement each time.
- `extract`: the commit adds a function definition whose name it does not remove, and at least 3 removed lines of 12 or
  more characters reappear, trimmed, among its added lines.
- `unrelated`: none of the above; an ordinary edit.

The categories are heuristics over the diff. They say which kinds of change the sample covers; they are not the ground
truth of S-05, which is `truth.jsonl`.

## Sampling

The seed is 20261212. Every random draw is the first 48 bits of `sha256("20261212:<key>")`, so a draw depends on its
key and not on the order of the work. A commit is eligible when it has one parent, touches at least one source file
that exists at the parent, has 5 drawable claims, and its parent carries the repository's licence. The sample takes
exactly 100 format-only commits, then commits until `rename`, `move` and `extract` each reach 100, then `unrelated`
commits up to 500, taking candidates round-robin across repositories in a seeded order.

## Claims

The claim files of a commit are its touched source files that exist at the parent (modified, renamed or deleted), sorted
by path. Claim `i` takes the file at position `(offset + i) mod n`, where `offset` is a seeded draw. Its first line is
near a hunk of that file (within 3 lines of the hunk's start) with probability 0.6, and anywhere in the file otherwise.
It spans 1 to 8 lines, then shrinks so its first and last lines hold a letter or digit. Chain claims are drawn the same
way, from the source files that any commit of the chain touches and that exist at the chain's base.

## Ground truth

Each claimed line is followed through the diff of each commit in turn (one commit for a single claim, ten for a chain
claim). A line that the diff keeps (outside every hunk, or a context line) moves by the hunk offsets. A line that the
diff removes is gone, except in a `format` commit, where it maps to the child line that holds the same position in the
loosely normalised text of its hunk. A file that is renamed takes its new path; a file that is deleted removes every line. The
truth range runs from the first to the last surviving line; a claim with no surviving line is `deleted`. Code that git
reports as removed and added elsewhere (a moved block, an extracted function body) counts as removed, because the
truth is what `git diff -M -C` says and nothing more.
