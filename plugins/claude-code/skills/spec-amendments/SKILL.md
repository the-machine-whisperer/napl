---
name: spec-amendments
description: How to write a good napl_propose amendment to a .napl requirements prompt. Use before sending disposition amended, or when napl_propose refuses a call.
---

# Writing spec amendments

A `.napl` prompt states what the software must do. An amendment changes that statement. A person reads it and approves it, so write it for that reader.

## Decide whether there is anything to amend

Send `amended` only when the request sets behaviour that must still hold next week. Otherwise record one of these, with a `reason` where it helps:

- `no-spec-change`: a question, a fix that restores behaviour the prompt already states, a refactor.
- `transient`: a one-off task, such as running a command or writing a throwaway script.
- `deferred`: wanted, but not decided or not now.
- `abandoned`: the user dropped the request.

## Read first

Call `napl_state` with `depth: "full"` (narrow it with `scope.modules` or `scope.paths`). Each module lists its sections and sentences. A sentence has an `id` such as `3.1:9f2c4a1b7d6e5f80`. Ops name that id exactly as listed.

## Write the sentences

- One requirement per sentence. If it needs "and also", it is two sentences.
- State observable behaviour: what a caller does and what happens. Name the inputs, outputs, limits and error cases.
- Present tense, plain words: "The command exits 24 when the version is outside the pin."
- Leave out how it is built unless the user asked for that design.
- Keep numbers, names, paths and error codes exact. Do not round or paraphrase them.
- Change the sentence that says the old thing (`modify-sentence`) instead of adding a second one that contradicts it. Remove what is no longer true.

## Choose the ops

| op | fields |
|---|---|
| `add-sentence` | `section`, `text`, `after?` |
| `modify-sentence` | `sentence`, `text` |
| `remove-sentence` | `sentence` |
| `add-section` | `title`, `level`, `sentences`, `after?`, `anchor?` |
| `rename-section` | `section`, `title` |
| `remove-section` | `section` |

`section` and `after` name a section anchor (or, for `add-sentence`, `after` names a sentence id). An anchor uses lowercase letters, digits, `-`, `_` and `/`. Send the smallest set of ops that states the change.

## Say why, and point at the code

Add a one line `rationale`. When you also changed code, add `attribution` claims so the sentence can be traced:

```json
{"sentence": "3.1:9f2c4a1b7d6e5f80", "path": "src/limits.rs", "lines": [12, 30]}
```

`lines` may be `"file"` for a whole file. To claim a sentence this call adds, give `sentence` as `{"promptLines": [a, b]}`.

## When a call is refused

The refusal is `{code, where, hint}`. Repair the named place and send the whole call again. `sentence-not-found` usually means the prompt moved: read `napl_state` again. To replace a draft you sent earlier, pass its id as `resolves`.

## What you cannot do

No tool approves, rejects or lands a proposal. When the result says a person must approve it, tell the user that it waits in `napl review`, and do not edit the `.napl` file by hand to get around that.
