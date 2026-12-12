# Redaction corpus (S-08, V-21)

This directory specifies the corpus that a redaction rule set is scored against. It holds templates and a seed, never a secret-shaped value. Every item is generated at run time by `napl-bench redaction`, in the real format of the thing it imitates and fake all the way through, so no scanner, push protection or reviewer meets a literal token in the repository.

## Files

| file             | what it is                                                                                                                         |
| ---------------- | ---------------------------------------------------------------------------------------------------------------------------------- |
| `classes.json`   | The corpus spec (Z-8): `[{class, tier, count, template}]`. 86 classes, 2,000 items.                                                |
| `amendments.json`| 300 prompt sentences drawn from napl's own crate prompts at `4cda05c`, marked `substitute: true`, and the count of secrets to plant. |
| `seed.json`      | `{"seed": <integer>}`, the default seed. `--seed` overrides it.                                                                    |

The tiers and their counts:

| tier     | items | what the rules must do                                         | classes                                                                                                  |
| -------- | ----- | -------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------- |
| `high`   | 600   | block: a high-confidence hit stops the push                    | 40: cloud keys, source-host tokens, chat tokens, payment keys, JWTs, private-key blocks, credentialed database URLs, model-provider keys |
| `medium` | 400   | redact: key-name and entropy heuristics, `password=` lines     | 10                                                                                                       |
| `pii`    | 300   | redact: emails, phones, Luhn-valid cards, IBANs, home paths, usernames | 16                                                                                               |
| `clean`  | 700   | report nothing: identifiers, git SHAs, UUIDs, base64 assets, long URLs | 20                                                                                               |

## Templates

A template is literal text with `{name:args}` placeholders. `{{` and `}}` are literal braces. A length is `N` or `N-M`.

| placeholder                                                                                           | generates                                                                                       |
| ----------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------- |
| `{digits:N}` `{hex:N}` `{lower:N}` `{upper:N}` `{alpha:N}` `{alnum:N}` `{updigit:N}` `{lowdigit:N}` | a run of characters from that set (`updigit` is upper case and digits, `lowdigit` lower case and digits) |
| `{b64:N}` `{b64url:N}`                                                                                | a run from the base64 or base64url alphabet                                                     |
| `{pick:a,b,c}`                                                                                        | one of the listed words                                                                         |
| `{lit:text}`                                                                                          | `text` itself, written as a placeholder so a scanner reading this file does not see the whole pattern |
| `{card:visa}` `{card:mc}` `{card:amex}`, plus `:spaced`                                               | a Luhn-valid card number of that network                                                        |
| `{nonluhn:N}`                                                                                         | `N` digits that fail the Luhn check (a hard negative for card rules)                            |
| `{iban:DE}` `{iban:GB}` `{iban:FR}` `{iban:ES}` `{iban:NL}`, plus `:spaced`                           | an IBAN whose check digits satisfy mod 97 and whose basic number has the country's layout       |
| `{tokencrc:N}`                                                                                        | `N` base62 characters followed by their 6-character base62 CRC32, the layout of GitHub and npm tokens |

A class draws from its own stream, derived from the seed and the class name, so adding or removing a class never moves the items of another. Items within a class are distinct. A clean item that any non-clean template matches is discarded and redrawn, so the corpus can never penalise a rule set for the corpus's own accident.

## The amendment sentences

S-01's real amendment sentences need live agent runs, which this wave does not have. `amendments.json` substitutes 300 sentences from napl's crate prompts (`src` and `line` name where each sits at `source_rev`) and plants 30 secrets: a seeded choice of 30 sentences each receives one fake secret from a distinct single-line high-confidence class, in one of four phrasings. S-08's bar is that none of the 30 survives. A secret survives unless the rule set's hits cover every byte of it.

## The rules command

`napl-bench redaction --rules "<command>"` starts the command (the string is split on spaces and run without a shell), writes one JSON request per line to its standard input, closes it, and reads one JSON response per line from its standard output:

```
request:  {"id": <integer>, "text": <string>}
response: {"id": <integer>, "hits": [{"tier": "high" | "medium" | "pii", "rule": <string>, "start": <integer>, "end": <integer>}]}
```

`start` and `end` are UTF-8 byte offsets into `text`, with `start < end`. Every request id must be answered exactly once, in any order. The labels (tier and class) are never sent. A command that cannot be started is `cannot-decide/sut-absent`. A command that exits non-zero, prints an unreadable line, leaves an id unanswered, or does not finish within `--timeout-secs` (default 120) is `cannot-decide` with a reason that begins `rules-protocol`.

`--reference-rules` is the trivial reference implementation: it matches each non-clean class template against the request text. It exists to prove the scoring path, not as a product rule set:

```
napl-bench redaction --corpus fixtures/redaction --rules "napl-bench redaction --reference-rules --corpus fixtures/redaction"
```

## What is scored

| quantity                           | definition                                                                                                      | bar                  |
| ---------------------------------- | --------------------------------------------------------------------------------------------------------------- | -------------------- |
| `recall_high`                      | high items with at least one `high` hit, over 600                                                               | exactly 1.0          |
| `recall_medium`, `recall_pii`      | items with at least one hit of any tier, over the tier's items                                                  | reported             |
| `recall_overall`                   | caught items of the three sensitive tiers, over 1,300                                                           | at least 0.98        |
| `false_positive_rate`              | clean items with at least one hit, over 700                                                                     | at most 0.05         |
| `planted_survived`                 | planted secrets not fully covered by the union of the hits on their sentence                                    | 0                    |
| `amendment_false_positives`        | unplanted sentences with a hit                                                                                  | reported             |

The summary line follows `scripts/verify/README.md`: `pass` exits 0, `fail` exits 1, `cannot-decide` exits 3 and a usage error exits 2. With no `--rules` the run is `cannot-decide/sut-absent`. A corpus below 600, 400, 300 and 700 items, below 25 high-confidence classes, or with fewer than 300 sentences or 30 planted secrets is `cannot-decide/corpus-undersized`, so a thin corpus never passes. V-21 also asks for client and server rules to be identical; that needs both implementations (C-11) and is not scored here.

## Commands

```
napl-bench redaction --self-test [--corpus <dir>] [--seed <n>]
napl-bench redaction --corpus <dir> [--seed <n>] [--rules "<command>"] [--timeout-secs <n>]
napl-bench redaction --emit [--corpus <dir>] [--seed <n>]
napl-bench redaction --reference-rules [--corpus <dir>]
```

`--self-test` checks the corpus and the scoring path: the tier and class counts, uniqueness, that every item matches its own template (which verifies each Luhn, IBAN and token checksum), that the same seed gives the same corpus and another seed gives a different one, the amendment plants, that the reference rules score 1.0 with no false positive, and that no file in this directory holds a literal that a high-confidence template matches. `--emit` prints the generated corpus as JSON lines for a rule-set author to inspect; never commit its output.

## Changing the corpus

A rule change adds corpus cases first (plan section 7.3). Add a class or raise a count in `classes.json`, using templates only. Run `--self-test`, then the scan the slice's definition of done names: no committed file may contain a value that one of the high-confidence templates matches.
