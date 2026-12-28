# The napl GitHub Action

A composite action that runs the `napl` binary in your own CI. It has no hosted dependency and it is opt-in. It gives a
repository that uses napl:

- one pull request comment with the intent diff, kept up to date;
- three checks: `napl intent diff`, `napl spec sync` and `napl drift`;
- an update-branch job that repairs pull request branches whose spec head conflicts after the base branch moved;
- a landing job that verifies the merged spec head.

## Set it up

1. Copy `example-workflow.yml` to `.github/workflows/napl.yml`.
2. Replace every `conciv-dev/napl/action@000...` with the full commit SHA of the release you use, and `napl-version` and
   `napl-sha256` with a release tag and the SHA-256 of its `napl-x86_64-unknown-linux-gnu` asset. Leave both empty if an
   earlier step puts `napl` on `PATH`. To push to a hosted copy, see [Push after landing](#push-after-landing).
3. Create the update-branch credential: a GitHub App installation token or a fine-grained token with `contents: write`
   on the repository, stored as the `NAPL_PUSH_TOKEN` secret. A push made with the default `GITHUB_TOKEN` starts no
   workflow run, so required checks would never report on the repair commit. Without the secret the job pushes nothing
   and comments the local steps.
4. Mark `napl spec sync` as a required check. Nothing blocks a merge until a person sets this in the branch rules of the
   forge.
5. Protect `.github/` with a `CODEOWNERS` rule. A pull request can change the workflow it runs under.
6. Turn off rebase merging in the repository settings. Merge commits and squash merges keep the repaired spec head; a
   rebase merge replays commits without the repair and can conflict on it again.

The pull request jobs check out the head commit (`ref: github.event.pull_request.head.sha`) with `fetch-depth: 0`. The
action refuses a checkout that is not that commit.

## Inputs

| Input          | Default                  | Meaning                                                        |
| -------------- | ------------------------ | -------------------------------------------------------------- |
| `mode`         | required                 | `intent-diff`, `spec-sync`, `drift`, `update-branch` or `land` |
| `workspace`    | `.`                      | the napl workspace, relative to the repository root            |
| `napl-version` | empty                    | release tag to download                                        |
| `napl-sha256`  | empty                    | required with `napl-version`                                   |
| `sync-sha256`  | empty                    | required with `napl-version` and `sync: true`                  |
| `sync-token`   | empty                    | project token, used only by `land` with `sync: true`           |
| `github-token` | `github.token`           | reads pull requests and writes the napl comments               |
| `push-token`   | empty                    | used only by `update-branch`, only to push                     |
| `base-branch`  | the repository's default | branch `update-branch` merges into open pull requests          |
| `sync`         | `false`                  | `land` also runs `napl-sync push` after the check passes       |

## Push after landing

With `sync: true` and `napl-version` set, the action installs `napl-sync` from the same release and checks it against
`sync-sha256`, the SHA-256 of its `napl-sync-x86_64-unknown-linux-gnu` asset. With `napl-version` empty, an earlier step
puts `napl-sync` on `PATH`.

Store a project token as a secret and pass it as `sync-token`. The action gives it to `napl-sync push` as
`NAPL_SYNC_TOKEN` and to no other process, and never prints it. The workspace names the server in `.napl/remote.json`.
Without `sync-token`, `napl-sync` uses the login of an earlier step.

```yaml
- uses: conciv-dev/napl/action@0000000000000000000000000000000000000000
  with:
    mode: land
    napl-version: v0.0.0
    napl-sha256: '0000000000000000000000000000000000000000000000000000000000000000'
    sync: true
    sync-sha256: '0000000000000000000000000000000000000000000000000000000000000000'
    sync-token: ${{ secrets.NAPL_SYNC_TOKEN }}
```

## What each check reads

`napl spec sync` judges the change the pull request would land, from the spec head at the merge base to the head's. Every
sentence added or removed must be covered by a proposal that the base branch's policy finds approved. The policy comes
from the base commit, never from the pull request. A change to `.napl/policy.json` needs its own decision, shared
proposals that are still waiting follow `ci.pendingProposals`, and `napl fsck` must pass. A repository whose base has no
napl store yet is warned and not blocked.

A new hand-written `.napl` module blocks until it is approved. It only warns in the pull request that first adopts napl,
and when the base commit already holds the file with the same text. A shared proposal that only says the code still does
what the spec says warns and never blocks.

CI sees only shared proposals. An agent shares a waiting one with `napl proposal share <id>` before it commits the code.

The `napl intent diff` comment also lists code no sentence explains, code said to change no requirement, code a waiting
proposal claims, and changed files outside every `covers`. These lists do not fail a check.

`napl drift` warns. It fails only when the base policy sets `drift.ci` to `block`.

A module removed with `napl remove` records no decision, so it is a warning.

## Fork pull requests and secrets

A fork's `GITHUB_TOKEN` is read-only, so the comment cannot be written and the job summary holds the intent diff
instead. No job that holds a secret checks out or runs a pull request's code: the update-branch job runs on pushes to the
base branch, skips forks, works in throwaway clones with hooks and symlinks switched off, and hands the push credential
to nothing but `git push`. It never force-pushes, and it pushes nothing when a sentence or a file conflicts.
