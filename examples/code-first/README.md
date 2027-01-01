# Code first: describe code you already have

A small Python project and a description of it. In about 10 minutes you record which lines
each sentence is about, install the git hooks, change the code behind the description, and
watch napl say so.

You need `napl` on your `PATH` ([install it](../../apps/site/content/docs/install.mdx)) and
git. Nothing here needs Python: the code is only read.

## 1. Copy the sample out

The sample becomes a repository of its own. From the root of a napl checkout:

```bash
cp -R examples/code-first ~/napl-code-first
cd ~/napl-code-first
git init
```

It is already a napl workspace: `.napl/requires.json` and `.gitattributes` are what
`napl init` wrote.

## 2. Install the git hooks

```bash
napl init --git-hooks
```

This writes a `pre-commit` and a `post-commit` hook. Where a hook manager owns your hooks
(husky, lefthook, pre-commit or prek, or your own `core.hooksPath`), napl leaves them alone
and prints the lines to add to it.

## 3. Land the description

`pricing.napl` describes the code in `pricing/`. `claims.json` says which lines answer to
which sentence: `promptLines` are line numbers in `pricing.napl`, `lines` are line numbers in
the code.

```bash
napl check pricing.napl
napl add --module pricing --attribution claims.json
napl commit
rm claims.json
```

## 4. Ask the code who it answers to

```bash
napl blame pricing/cart.py
```

Lines 1 and 2 name the sentence about totals, lines 5 and 6 the one about discounts.

```bash
git add -A
git commit -m "describe pricing"
```

## 5. Change the code without the description

```bash
printf '\n\ndef shipping(total):\n    return 5 if total < 50 else 0\n' >> pricing/cart.py
napl drift
```

The report holds an `uncovered-change` finding for the new lines: no sentence says anything
about shipping. Drift only warns. The commit goes through and the hook says what it saw:

```bash
git commit -am "shipping"
```

## 6. With your agent

Set up the harness you use, then start it in this directory and ask for a change, for
example "A discount must never be more than 50 percent."

```bash
napl init --agent claude-code
napl proposal list
```

`napl init --agent` also takes `codex`, `cursor` and `copilot`. The list is empty until your
agent has drafted something. A proposal waits for you: you approve it with `napl review`, in
your own terminal. An agent cannot. See
[approving a proposal](../../apps/site/content/docs/approving.mdx).
