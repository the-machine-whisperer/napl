# Merge golden fixtures (S-04 step 1)

Forty hand-written cases for the three-way merge of 01 section 8.2, as inert data. Each case is `{base, ours, theirs, expected}` plus the rule it derives from. The V-13 property generator and the C-10 merge engine read these files later. Today only `validate-golden.ts` reads them, and `scripts/verify/git-merge.sh` runs it as its `golden-fixtures` check.

```sh
node --experimental-strip-types fixtures/merge/validate-golden.ts fixtures/merge/golden
```

The last line is `golden: <files> cases, <valid> valid, <invalid> invalid`. Exit 0 requires exactly 40 files, all valid, and at least 6 cases in each of the six categories.

## Layout and inertness

- `golden/NN-<slug>.json`: one case per file. `NN` is `01`..`40`, and the file name matches `^\d{2}-[a-z0-9]+(-[a-z0-9]+)*\.json$`.
- Prompt sources are JSON strings, never files, so no case file carries the prompt extension or either of its two alias extensions, and none is a `.napl/` directory (Z-4). Generated code is also a string.
- Nothing in the directory is named `package.json` or `Cargo.toml`.

## Case file

Exactly these keys, nothing else.

| key         | type             | meaning                                                                                 |
| ----------- | ---------------- | --------------------------------------------------------------------------------------- |
| `id`        | string           | `G-NN`, equal to the file number                                                        |
| `category`  | string           | one of the six categories below                                                         |
| `title`     | string           | one line, non-empty                                                                     |
| `rule`      | string           | the primary 01 section 8.2 rule, one id from the rule table                             |
| `ruleText`  | string           | the rule text from the table, so a reader sees what the case derives from               |
| `alsoRules` | array of strings | other rule ids the case also exercises, each distinct from `rule`, possibly empty       |
| `base`      | side             | the lowest common ancestor                                                              |
| `ours`      | side             | the side the merge runs on                                                              |
| `theirs`    | side             | the other side                                                                          |
| `expected`  | outcome          | the result of merge(base, ours, theirs), compared by exact canonical JSON equality      |

A side is `{"modules": {<path>: <module>}}`. A path matches `^crates/[a-z0-9_]+/[a-z0-9_]+\.napl$`. A module is `{"source": string, "generated"?: {<path>: string}}`. `source` is the exact bytes of the prompt file and ends in a newline. `generated` maps each generated file path to its exact text, and its absence means the module has no committed generated output.

### Outcomes

`merged`: `{"outcome": "merged", "parents": "ours+theirs", "modules": {<path>: <module>}}`. `parents` is always the string `ours+theirs` (01 section 8.2 item 7: a snapshot with parents `[ours, theirs]`).

`conflict`: `{"outcome": "conflict", "conflicts": [<conflict>...], "merged": {"modules": {<path>: <module>}}}`.

- `conflicts` is ordered by module path ascending, then by document position (frontmatter atoms first, then body atoms, then sentences within an atom), then the module's `generated` conflict last.
- `merged.modules` carries every module whose prose merged without a conflict (01 section 8.2 item 5: "the conflict object carries the merged prose where it merged"). A module whose only conflict is `generated` carries its merged `source` and no `generated`. A module with a prose or frontmatter conflict is absent, because its three texts are in `conflicts`. A module that merged cleanly keeps its `generated`.

A conflict entry has a `level`:

| level                | extra keys                                                       |
| -------------------- | ---------------------------------------------------------------- |
| `sentence`           | `module`, `atomIndex`, `subIndex`, `base`, `ours`, `theirs`       |
| `atom`               | `module`, `atomIndex`, `base`, `ours`, `theirs`                   |
| `frontmatter-scalar` | `module`, `atomIndex`, `field`, `base`, `ours`, `theirs`          |
| `generated`          | `module`, `base`, `ours`, `theirs` (each a `generated` map)       |

`atomIndex` is the zero-based index of the base atom over the whole document (frontmatter atoms first). `subIndex` is the zero-based index of the base sentence inside that atom. The three texts are the exact bytes of the atom or sentence (a sentence keeps its trailing whitespace), or `null` where that side deleted it. For `frontmatter-scalar` they are the value text after `field: `. A missing `generated` side is `null`.

### Properties every case also satisfies

The validator checks each of these for every case, not only the stated `expected`.

- Symmetric: merge(base, theirs, ours) is merge(base, ours, theirs) with `ours` and `theirs` exchanged inside conflict entries. For a `merged` outcome the two are equal.
- Idempotent: merge(base, ours, ours) is `ours`.
- Deterministic: the derivation is a pure function of the three sides.

## Rule table (01 section 8.2)

The ids are this fixture set's labels for the items and sub-bullets of section 8.2. `ruleText` must equal the text shown. The text is the wording of section 8.2 without the plan's trailing finding citation: rule `8.2.5` is shown without the `(F0.1-23)` that the plan prints after its first sentence, and no `ruleText` carries a citation.

| id         | ruleText                                                                                                              |
| ---------- | --------------------------------------------------------------------------------------------------------------------- |
| `8.2.1`    | Take the lowest common ancestor in the snapshot DAG.                                                                  |
| `8.2.2`    | If only one side changed the module, take that side. If both changed it identically, take it once.                    |
| `8.2.3.a`  | Disjoint atom changes apply together.                                                                                 |
| `8.2.3.b`  | If the same atom changed on both sides, align sentences. Disjoint sentence changes apply together.                    |
| `8.2.3.c`  | If the same sentence changed differently, that is a conflict.                                                         |
| `8.2.3.d`  | Inserts at the same position are ordered by content hash, so the result does not depend on which side is "ours".      |
| `8.2.4`    | List fields (`deps`, `covers`, `satisfies`) take a set union of additions and removals. A scalar changed on both sides is a conflict. |
| `8.2.5`    | If both sides changed the same `generated` module, that is a module-level conflict, because code is never text-merged. |

Items 8.2.1 (criss-cross refusal), 8.2.6 (attribution) and 8.2.7 (output) are not covered by a golden case: 8.2.1 and 8.2.6 need the snapshot DAG and the attribution document, which these module-level cases do not model, and 8.2.7 is the shape of every `expected`.

## Categories

| category                       | primary rules       | cases |
| ------------------------------ | ------------------- | ----- |
| `disjoint-atoms`               | `8.2.2`, `8.2.3.a`  | 7     |
| `same-atom-disjoint-sentences` | `8.2.3.b`           | 7     |
| `same-sentence`                | `8.2.3.c`           | 7     |
| `simultaneous-inserts`         | `8.2.3.d`           | 6     |
| `frontmatter-union`            | `8.2.4`             | 6     |
| `generated-module`             | `8.2.5`, `8.2.2`    | 7     |

## Reference derivation and its conventions

01 section 8.2 fixes the rules but not every mechanical detail, so the validator carries a small reference derivation, and each `expected` must equal it. The conventions below are fixture-level choices where section 8.2 is silent. They are not a design for C-10, and C-10 may differ as long as the 40 results hold.

- Segmentation is the subset of `napl-store.napl` `store_blocks` used here: frontmatter atoms (fence, one atom per top-level field, closing fence), then body atoms (heading, fenced block, list item, paragraph), with blank lines absorbed into the atom they follow. Sentences are the sub-spans of paragraph and list-item atoms, split after `.`, `!` or `?` followed by whitespace and an uppercase letter or digit. Headings have no sentences. To stay inside that subset a source holds no backtick, tab or carriage return, no dot between two alphanumerics, and no listed abbreviation before a dot.
- Alignment of one side against the base is the longest common subsequence of exact atom (or sentence) texts. Between two matches, equal-sized runs pair up positionally as replacements, an unmatched base run is a deletion and an unmatched side run is an insertion. A gap that pairs unequal non-empty runs is ambiguous and no case contains one (the validator rejects it).
- Atoms and sentences are unique inside a module and inside an atom. Atom and sentence texts are exact bytes, trailing whitespace included.
- Inserts at one position: at most one insert per side per position when both sides insert there. Identical inserts are taken once. Different inserts are ordered by ascending lowercase-hex SHA-256 of the exact inserted bytes (the `contentHash` of `store_blocks`). Cases are chosen so that ours sorts first in some and last in others, so a result that follows "ours first" or "theirs first" fails.
- A replaced atom on both sides that differ descends into sentences when the atom is a paragraph or list item. A heading, or a deletion against a replacement, is an `atom` conflict. A sentence replaced differently, or deleted against replaced, is a `sentence` conflict. A change both sides made identically is taken once.
- Frontmatter: all three sides hold the same fields in the same order. A field changed by one side takes that side's line unchanged, and one changed identically takes it once. A list field changed differently takes the union of additions and removals, as a sorted inline list `[a, b]`. A scalar changed differently is a `frontmatter-scalar` conflict.
- Generated code: a module that both sides changed differently is a `generated` conflict only when both sides regenerated it (their `generated` maps both differ from the base), and the maps must differ. A module changed by one side only, or changed identically, is item 8.2.2.

## Where 01 section 8.2 is silent (no golden case relies on these)

The reference derivation throws on each, so none can enter the set by accident. They are open questions for C-10.

1. One side regenerated a module while the other side changed only its prose. Item 5 speaks of both sides changing a generated module, but a merged state would still pair one side's code with prose it was not derived from.
2. Both sides regenerated a module to byte-identical code from different prose.
3. Several inserts from one side at a position where the other side also inserts: whether the hash order applies per insert or to the run.
4. A gap where one side deletes and edits adjacent sentences or atoms at once, so the alignment is ambiguous (a deleted sentence next to an edited sentence).
5. The serialization of a merged list field when only one side changed it, and a list field added or removed rather than edited.
6. A module added on both sides with different content.

## Validation

`validate-golden.ts` checks, for every file: the key set, `id` against the file number, `category`, `rule` and `ruleText` against the table, the rule against the category, every side's shape and path pattern, the source subset above, `expected` against the reference derivation, symmetry and idempotence. Across the directory it checks unique ids, exactly 40 files and at least 6 cases per category.
