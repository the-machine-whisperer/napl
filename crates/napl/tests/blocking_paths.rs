use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const EXPECTED: &str = r##"
[K-08 1: the commit gate and the CI spec-sync check]
action/scripts/spec-sync.sh | - | exit "$status" | 1
crates/napl/src/review/policy.rs | invalid | POLICY_INVALID_EXIT | 1
crates/napl/src/review/policy.rs | invalid | exit_code = POLICY_INVALID_EXIT | 1
crates/napl/src/review/precommit.rs | first_refusal | FINDINGS_EXIT | 7
crates/napl/src/review/precommit.rs | prompt_refusal | FINDINGS_EXIT | 1
crates/napl/src/review/precommit.rs | run_precommit | emit exit_code | 1
crates/napl/src/review/precommit.rs | secret_gate | FINDINGS_EXIT | 1
crates/napl/src/review/precommit.rs | secret_refusal | FINDINGS_EXIT | 1
crates/napl/src/review/precommit.rs | spec_gate_on | FINDINGS_EXIT | 1
crates/napl/src/review/precommit.rs | undispositioned_refusal | FINDINGS_EXIT | 1
crates/napl/src/review/spec_sync.rs | govern | emit failure . exit_code | 1
crates/napl/src/review/spec_sync.rs | spec_sync | FINDINGS_EXIT | 1
crates/napl/src/review/spec_sync.rs | spec_sync | emit if failing { FINDINGS_EXIT } else { 0 } | 1
[K-08 2: the Stop reminder]
crates/napl/src/hook.rs | stop_reply | Reply::Block | 1
[K-08 3: the opt-in pre-tool gate]
crates/napl/src/hook.rs | gate_reply | Reply::Block | 1
[K-08 2 and 3: the words each harness reads for those two]
crates/napl/src/hook.rs | render | "block" | 1
crates/napl/src/hook.rs | render | "deny" | 3
crates/napl/src/hook.rs | render | "followup_message" | 1
crates/napl/src/hook.rs | render | "permissionDecision" | 2
crates/napl/src/hook.rs | render | "permissionDecisionReason" | 2
crates/napl/src/hook.rs | render | Reply::Block | 5
[K-08 4: the privacy block on a sync push]
crates/napl-sync/src/push.rs | blocked | EXIT_SECRET | 1
[not among the four: the opt-in drift.ci block of 01 section 9, warn unless set]
action/scripts/drift.sh | - | exit "$status" | 1
crates/napl-sync-api/src/policy.rs | - | "block" | 1
crates/napl/src/ci/checks.rs | drift | "block" | 1
crates/napl/src/ci/checks.rs | drift | FINDINGS_EXIT | 1
crates/napl/src/review/policy.rs | - | "block" | 1
[version pin: K-08's separate class, on the toolchain and never on the spec]
crates/napl-sync/src/app.rs | pin_refusal | EXIT_CONTRACT | 1
crates/napl-sync/src/contract.rs | require_current | EXIT_CONTRACT | 1
crates/napl/src/requires.rs | refuse | exit_code = outcome_exit_code ( err . code ) | 1
crates/napl/src/requires.rs | serve_refusal | exit_code = outcome_exit_code ( OutcomeCode :: UnsupportedVersion ) | 1
crates/napl/src/review/policy.rs | parse_policy | UNSUPPORTED_VERSION_EXIT | 1
crates/napl/src/review/policy.rs | parse_policy | exit_code = UNSUPPORTED_VERSION_EXIT | 1
[not a gate: a command refusing or failing at what it was asked to do]
action/action.yml | - | exit 1 | 1
action/scripts/install-napl.sh | - | die | 5
action/scripts/intent-diff.sh | - | die | 2
action/scripts/land.sh | - | die | 3
action/scripts/lib.sh | - | die | 8
action/scripts/lib.sh | - | exit 1 | 1
action/scripts/update-branch.sh | - | die | 2
action/scripts/update-branch.sh | - | exit "$failed" | 1
crates/napl-redact/src/main.rs | parity | ExitCode::from 1 | 1
crates/napl-redact/src/main.rs | parity | ExitCode::from 3 | 1
crates/napl-redact/src/main.rs | rules | ExitCode::from 2 | 2
crates/napl-redact/src/main.rs | usage | ExitCode::from 2 | 1
crates/napl-sync-api/src/main.rs | main | ExitCode::from 2 | 1
crates/napl-sync-api/src/main.rs | main | ExitCode::from u8 :: try_from ( code ) . unwrap_or ( 1 ) | 1
crates/napl-sync/src/app.rs | cycle | EXIT_MOVED | 1
crates/napl-sync/src/auth.rs | denied | EXIT_UNAUTHENTICATED | 1
crates/napl-sync/src/auth.rs | login | EXIT_REFUSED | 1
crates/napl-sync/src/credentials.rs | unanswered | EXIT_IO | 1
crates/napl-sync/src/keychain.rs | failed | EXIT_IO | 1
crates/napl-sync/src/outcome.rs | filter_absent | EXIT_FILTER_ABSENT | 1
crates/napl-sync/src/outcome.rs | integrity | EXIT_INTEGRITY | 1
crates/napl-sync/src/outcome.rs | io_error | EXIT_IO | 1
crates/napl-sync/src/outcome.rs | prerequisite | EXIT_USAGE | 1
crates/napl-sync/src/outcome.rs | unauthenticated | EXIT_UNAUTHENTICATED | 1
crates/napl-sync/src/outcome.rs | unavailable | EXIT_UNAVAILABLE | 1
crates/napl-sync/src/outcome.rs | usage | EXIT_USAGE | 1
crates/napl-sync/src/push.rs | moved | EXIT_MOVED | 1
crates/napl-sync/src/push.rs | within_limit | EXIT_RESOURCE_LIMIT | 1
crates/napl-sync/src/remote.rs | refused_by_server | EXIT_REFUSED | 1
crates/napl-sync/src/remote.rs | refused_by_server | EXIT_RESOURCE_LIMIT | 1
crates/napl-sync/src/signins.rs | me | EXIT_REFUSED | 1
crates/napl-sync/src/signins.rs | out_of_reach | EXIT_REFUSED | 1
crates/napl/src/agent.rs | unresolved | exit_code = 2 | 1
crates/napl/src/capture.rs | record_reference | exit_code = crate :: error :: outcome_exit_code ( report . outcome ) | 1
crates/napl/src/capture.rs | refusal | exit_code = crate :: error :: outcome_exit_code ( err . code ) | 1
crates/napl/src/check.rs | run_check | exit_code = if valid { 0 } else { 1 } | 1
crates/napl/src/check.rs | usage | exit_code = 2 | 1
crates/napl/src/ci/checks.rs | land | FINDINGS_EXIT | 1
crates/napl/src/cli.rs | emit_usage | USAGE_EXIT_CODE | 1
crates/napl/src/cli.rs | emit_usage | exit_code = USAGE_EXIT_CODE | 1
crates/napl/src/cli.rs | prerequisite_json | USAGE_EXIT_CODE | 1
crates/napl/src/cli.rs | run_cli | exit_code = outcome_exit_code ( err . code ) | 1
crates/napl/src/cli.rs | usage_json | USAGE_EXIT_CODE | 1
crates/napl/src/commandset.rs | run_commit | exit_code = outcome_exit_code ( report . outcome ) | 1
crates/napl/src/commandset.rs | run_fsck | exit_code = if healthy { 0 } else { outcome_exit_code ( OutcomeCode :: StoreIntegrity ) } | 1
crates/napl/src/commandset.rs | run_lint | USAGE_EXIT_CODE | 1
crates/napl/src/commandset.rs | run_lint | exit_code = USAGE_EXIT_CODE | 1
crates/napl/src/commandset.rs | run_lint | exit_code = outcome_exit_code ( outcome . outcome ) | 1
crates/napl/src/commandset.rs | run_lint | exit_code = source_exit_code | 2
crates/napl/src/commandset.rs | run_mv | exit_code = outcome_exit_code ( report . outcome ) | 1
crates/napl/src/commandset.rs | run_remove | exit_code = outcome_exit_code ( report . outcome ) | 1
crates/napl/src/doctor.rs | run_doctor | PROBLEMS_EXIT | 1
crates/napl/src/doctor.rs | run_doctor | exit_code = if failed { PROBLEMS_EXIT } else { 0 } | 1
crates/napl/src/init.rs | run_setup | INCOMPLETE_EXIT | 1
crates/napl/src/merge.rs | absent_theirs | refusal 33 | 1
crates/napl/src/merge.rs | base_view | refusal 25 | 1
crates/napl/src/merge.rs | base_view | refusal 32 | 1
crates/napl/src/merge.rs | from_error | refusal outcome_exit_code ( err . code ) | 1
crates/napl/src/merge.rs | infer_theirs | refusal 31 | 1
crates/napl/src/merge.rs | integrity_refusal | refusal 25 | 1
crates/napl/src/merge.rs | load_sides | refusal 25 | 1
crates/napl/src/merge.rs | merge_snapshot | refusal 30 | 1
crates/napl/src/merge.rs | repair_head | refusal 25 | 2
crates/napl/src/merge.rs | run_merge | exit_code = refused . exit | 1
crates/napl/src/promptbuild.rs | fail_stale | exit_code = 20 | 1
crates/napl/src/promptbuild.rs | run_prompt | fail 2 | 8
crates/napl/src/query.rs | run_markdown | fail 2 | 1
crates/napl/src/query.rs | run_q | fail 2 | 3
crates/napl/src/query.rs | run_q | fail 3 | 1
crates/napl/src/query.rs | run_q | fail 4 | 2
crates/napl/src/reanchor.rs | refuse | EXIT_REFUSED | 1
crates/napl/src/reanchor.rs | refuse | exit_code = EXIT_REFUSED | 1
crates/napl/src/review/adopt.rs | adopt | emit failure . exit_code | 1
crates/napl/src/review/adopt.rs | refused | REFUSED_EXIT | 2
crates/napl/src/review/adopt.rs | refused | emit REFUSED_EXIT | 1
crates/napl/src/review/queue.rs | run_review | REFUSED_EXIT | 2
crates/napl/src/review/queue.rs | run_review | emit REFUSED_EXIT | 1
crates/napl/src/review/queue.rs | run_review | emit failure . exit_code | 1
crates/napl/src/review/spec_sync.rs | policy_input_refusal | emit 2 | 1
crates/napl/src/review/surfaces.rs | refused | REFUSED_EXIT | 1
crates/napl/src/staging.rs | commit_all | exit_code = crate :: error :: outcome_exit_code ( report . outcome ) | 1
[not a new answer: a code or a word made elsewhere, or data]
crates/napl-redact/src/config.rs | parse_config | "\"deny\" must be an array of strings" | 1
crates/napl-redact/src/config.rs | parse_config | "deny" | 2
crates/napl-redact/src/library.rs | deny_matches | "deny" | 1
crates/napl-redact/src/library.rs | tokens | "deny" | 1
crates/napl-sync/src/filter.rs | - | "deny" | 1
crates/napl-sync/src/main.rs | main | exit reply . exit_code | 1
crates/napl-sync/src/outcome.rs | failed | exit_code = failure . exit_code | 1
crates/napl-sync/src/outcome.rs | new | exit_code | 1
crates/napl-sync/src/outcome.rs | success | exit_code = EXIT_OK | 1
crates/napl-sync/src/remote.rs | refused_by_server | Failure outcome exit_code | 1
crates/napl-sync/src/remote.rs | refused_by_server | exit_code | 1
crates/napl/src/check.rs | run_check | exit_code | 1
crates/napl/src/ci/mod.rs | report | exit_code | 1
crates/napl/src/ci/mod.rs | run_ci | report exit_code | 2
crates/napl/src/commandset.rs | run_commit | exit_code | 1
crates/napl/src/commandset.rs | run_lint | exit_code | 1
crates/napl/src/hook.rs | finish_files | Reply::Block | 1
crates/napl/src/init.rs | run_setup | exit_code | 1
crates/napl/src/installers/record.rs | name | "block" | 1
crates/napl/src/interop/mod.rs | run_export | "block" | 1
crates/napl/src/main.rs | main | exit result . exit_code | 1
crates/napl/src/promptbuild.rs | fail | exit_code = code | 1
crates/napl/src/query.rs | fail | exit_code = code | 1
crates/napl/src/query.rs | run_markdown | fail code | 1
crates/napl/src/query.rs | run_q | fail code | 1
crates/napl/src/review/mod.rs | emit | exit_code | 1
crates/napl/src/scrub.rs | - | "deny" | 1
"##;

const OTHER_GIT_HOOKS: &[&str] = &[
    "prepare-commit-msg",
    "commit-msg",
    "pre-merge-commit",
    "pre-rebase",
    "pre-push",
    "pre-receive",
    "post-checkout",
    "post-merge",
];
const WIRE_WORDS: &[&str] = &["block", "deny", "stopReason"];
const WIRE_KEYS: &[&str] = &[
    "permissionDecision",
    "followup_message",
    "\"block\"",
    "\"deny\"",
];
const EXIT_HELPERS: &[(&str, &str, usize)] = &[
    ("", "emit", 1),
    ("src/ci/mod.rs", "report", 1),
    ("src/merge.rs", "refusal", 0),
    ("src/promptbuild.rs", "fail", 0),
    ("src/query.rs", "fail", 0),
];
const SCRIPTS: &[&str] = &["action/action.yml", "action/scripts"];
const HOOK_FILES: &[&str] = &[
    "plugins/claude-code/hooks/hooks.json",
    "plugins/codex/hooks.json",
    "plugins/codex/requirements.toml",
];

#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Word,
    Text,
    Punct,
}

#[derive(Debug, Clone)]
struct Token {
    kind: Kind,
    text: String,
}

type Sites = BTreeMap<(String, String, String), usize>;

fn string_end(chars: &[char], from: usize, hashes: usize, raw: bool) -> usize {
    let mut at = from;
    while at < chars.len() {
        if !raw && chars[at] == '\\' {
            at += 2;
            continue;
        }
        let closing = chars[at + 1..].iter().take(hashes);
        if chars[at] == '"' && closing.filter(|c| **c == '#').count() == hashes {
            return at;
        }
        at += 1;
    }
    chars.len()
}

fn tokens(source: &str) -> Vec<Token> {
    let chars: Vec<char> = source.chars().collect();
    let mut found = Vec::new();
    let mut at = 0;
    let next = |at: usize| chars.get(at).copied().unwrap_or(' ');
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let slice = |from: usize, to: usize| -> String {
        chars[from.min(chars.len())..to.min(chars.len())]
            .iter()
            .collect()
    };
    while at < chars.len() {
        let current = chars[at];
        let mut push = |kind: Kind, text: String| found.push(Token { kind, text });
        if current.is_whitespace() {
            at += 1;
        } else if current == '/' && next(at + 1) == '/' {
            while at < chars.len() && chars[at] != '\n' {
                at += 1;
            }
        } else if current == '/' && next(at + 1) == '*' {
            let mut depth = 1;
            at += 2;
            while at < chars.len() && depth > 0 {
                match (chars[at], next(at + 1)) {
                    ('/', '*') => (depth, at) = (depth + 1, at + 2),
                    ('*', '/') => (depth, at) = (depth - 1, at + 2),
                    _ => at += 1,
                }
            }
        } else if current == '"' {
            let end = string_end(&chars, at + 1, 0, false);
            push(Kind::Text, slice(at + 1, end));
            at = end + 1;
        } else if current == '\'' {
            if next(at + 1) == '\\' {
                at += 3;
                while at < chars.len() && chars[at] != '\'' {
                    at += 1;
                }
                at += 1;
            } else if next(at + 2) == '\'' {
                at += 3;
            } else {
                at += 1;
            }
        } else if word(current) {
            let start = at;
            while at < chars.len() && word(chars[at]) {
                at += 1;
            }
            let text = slice(start, at);
            let hashes = chars[at..].iter().take_while(|c| **c == '#').count();
            if matches!(text.as_str(), "r" | "br" | "b") && next(at + hashes) == '"' {
                let from = at + hashes + 1;
                let end = string_end(&chars, from, hashes, text != "b");
                push(Kind::Text, slice(from, end));
                at = end + 1 + hashes;
            } else {
                push(Kind::Word, text);
            }
        } else {
            let pair: String = [current, next(at + 1)].iter().collect();
            if matches!(
                pair.as_str(),
                "::" | "==" | "=>" | "!=" | "<=" | ">=" | "->"
            ) {
                push(Kind::Punct, pair);
                at += 2;
            } else {
                push(Kind::Punct, current.to_string());
                at += 1;
            }
        }
    }
    found
}

fn opens(token: &Token) -> bool {
    token.kind == Kind::Punct && matches!(token.text.as_str(), "(" | "[" | "{")
}

fn closes(token: &Token) -> bool {
    token.kind == Kind::Punct && matches!(token.text.as_str(), ")" | "]" | "}")
}

fn is(token: Option<&Token>, text: &str) -> bool {
    token.is_some_and(|token| token.kind != Kind::Text && token.text == text)
}

fn after_item(all: &[Token], from: usize) -> usize {
    let mut depth = 0usize;
    for (at, token) in all.iter().enumerate().skip(from) {
        if opens(token) {
            depth += 1;
        } else if closes(token) {
            depth = depth.saturating_sub(1);
            if depth == 0 && token.text == "}" {
                return at + 1;
            }
        } else if depth == 0 && is(Some(token), ";") {
            return at + 1;
        }
    }
    all.len()
}

fn without_tests(all: &[Token]) -> Vec<Token> {
    let mut kept = Vec::new();
    let mut at = 0;
    while at < all.len() {
        let attribute: Vec<&str> = all[at..].iter().take(7).map(|t| t.text.as_str()).collect();
        if attribute == ["#", "[", "cfg", "(", "test", ")", "]"] {
            at = after_item(all, at + 7);
        } else {
            kept.push(all[at].clone());
            at += 1;
        }
    }
    kept
}

fn expression(all: &[Token], from: usize) -> String {
    let mut depth = 0usize;
    let mut words = Vec::new();
    for token in all.iter().skip(from) {
        if depth == 0 && (closes(token) || is(Some(token), ",") || is(Some(token), ";")) {
            break;
        }
        depth += usize::from(opens(token));
        depth -= usize::from(closes(token));
        words.push(match token.kind {
            Kind::Text => format!("\"{}\"", token.text),
            _ => token.text.clone(),
        });
    }
    words.join(" ")
}

fn arguments(all: &[Token], open: usize) -> Vec<String> {
    let mut found = Vec::new();
    let mut at = open + 1;
    while at < all.len() && !closes(&all[at]) {
        found.push(expression(all, at));
        let mut depth = 0usize;
        while at < all.len() && !(depth == 0 && (closes(&all[at]) || is(all.get(at), ","))) {
            depth += usize::from(opens(&all[at]));
            depth -= usize::from(closes(&all[at]));
            at += 1;
        }
        at += usize::from(is(all.get(at), ","));
    }
    found
}

fn exit_name(word: &str) -> bool {
    word != "EXIT_OK"
        && word.chars().all(|c| c.is_ascii_uppercase() || c == '_')
        && (word.starts_with("EXIT_") || word.ends_with("_EXIT") || word.ends_with("_EXIT_CODE"))
}

fn sites_at(file: &str, all: &[Token], at: usize, replies: bool) -> Vec<String> {
    let token = &all[at];
    let back = |n: usize| at.checked_sub(n).and_then(|i| all.get(i));
    let ahead = |n: usize| all.get(at + n);
    let word = token.text.as_str();
    let mut found = Vec::new();
    if token.kind == Kind::Text {
        let blocks = WIRE_WORDS.contains(&word)
            || WIRE_KEYS
                .iter()
                .any(|key| word.replace('\\', "").contains(key))
            || (word == "continue" && is(ahead(1), ":") && is(ahead(2), "false"));
        if blocks || OTHER_GIT_HOOKS.contains(&word) {
            found.push(format!("\"{word}\""));
        }
    }
    if token.kind != Kind::Word {
        return found;
    }
    let variant = word == "Block"
        && is(back(1), "::")
        && (is(back(2), "Reply") || (replies && is(back(2), "Self")));
    if variant {
        found.push("Reply::Block".to_string());
    }
    if replies && word == "use" {
        let imported = expression(all, at + 1);
        if imported.split(' ').any(|part| part == "Reply") {
            found.push(format!("use {imported}"));
        }
    }
    if exit_name(word) && !is(back(1), "const") {
        found.push(word.to_string());
    }
    if word == "Failure" && is(ahead(1), "::") && is(ahead(2), "new") && is(ahead(3), "(") {
        let given = arguments(all, at + 3);
        if !given.get(1).is_some_and(|code| exit_name(code)) {
            found.push(format!("Failure {}", given[..given.len().min(2)].join(" ")));
        }
    }
    if word == "exit_code" {
        if is(ahead(1), ":") || is(ahead(1), "=") {
            let value = expression(all, at + 2);
            if value != "0" && value != "i32" {
                found.push(format!("exit_code = {value}"));
            }
        } else if (is(back(1), "{") || is(back(1), ",")) && (is(ahead(1), "}") || is(ahead(1), ","))
        {
            found.push("exit_code".to_string());
        }
    }
    let helper = EXIT_HELPERS
        .iter()
        .find(|(suffix, name, _)| *name == word && file.ends_with(suffix));
    if let Some((_, _, index)) = helper {
        if is(ahead(1), "(") && !is(back(1), "fn") && !is(back(1), ".") {
            let given = arguments(all, at + 1);
            if let Some(code) = given.get(*index).filter(|code| *code != "0") {
                found.push(format!("{word} {code}"));
            }
        }
    }
    let ends = is(ahead(1), "(")
        && ((matches!(word, "exit" | "abort") && is(back(2), "process"))
            || (word == "exit" && is(back(1), ".")));
    if ends {
        found.push(format!("{word} {}", expression(all, at + 2)));
    }
    if word == "ExitCode" && is(ahead(1), "::") {
        let member = ahead(2).map(|t| t.text.as_str()).unwrap_or_default();
        if member != "SUCCESS" {
            let value = if is(ahead(3), "(") {
                expression(all, at + 4)
            } else {
                String::new()
            };
            found.push(format!("ExitCode::{member} {value}").trim_end().to_string());
        }
    }
    found
}

fn scan_rust(file: &str, source: &str, sites: &mut Sites) {
    let all = without_tests(&tokens(source));
    let replies = all
        .windows(2)
        .any(|pair| is(pair.first(), "enum") && is(pair.get(1), "Reply"));
    let mut scopes: Vec<String> = Vec::new();
    let mut pending: Option<String> = None;
    let mut importing = false;
    let mut nested = 0usize;
    for (at, token) in all.iter().enumerate() {
        let token = Some(token);
        if is(token, "fn") {
            pending = all.get(at + 1).map(|name| name.text.clone());
            nested = 0;
        } else if is(token, "(") || is(token, "[") {
            nested += 1;
        } else if is(token, ")") || is(token, "]") {
            nested = nested.saturating_sub(1);
        } else if is(token, "{") {
            let inherited = scopes.last().cloned().unwrap_or_default();
            scopes.push(pending.take().unwrap_or(inherited));
        } else if is(token, "}") {
            scopes.pop();
        } else if is(token, ";") {
            importing = false;
            if nested == 0 {
                pending = None;
            }
        }
        let scope = pending
            .clone()
            .or_else(|| scopes.last().cloned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "-".to_string());
        importing |= is(token, "use");
        for site in sites_at(file, &all, at, replies) {
            if importing && !site.starts_with("use ") {
                continue;
            }
            *sites
                .entry((file.to_string(), scope.clone(), site))
                .or_default() += 1;
        }
    }
    assert!(
        scopes.is_empty(),
        "{file}: the scanner lost count of the braces"
    );
}

fn scan_script(file: &str, source: &str, sites: &mut Sites) {
    for line in source.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let mut found: Vec<String> = words
            .iter()
            .filter(|word| **word == "die")
            .map(|word| word.to_string())
            .collect();
        for pair in words.windows(2) {
            let code = pair[1].trim_end_matches(';');
            if pair[0] == "exit" && code != "0" {
                found.push(format!("exit {code}"));
            }
        }
        for site in found {
            *sites
                .entry((file.to_string(), "-".to_string(), site))
                .or_default() += 1;
        }
    }
}

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn files(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_dir() {
        for entry in std::fs::read_dir(path).unwrap() {
            files(&entry.unwrap().path(), out);
        }
    } else {
        out.push(path.to_path_buf());
    }
}

fn shipped_crates(root: &Path) -> Vec<String> {
    std::fs::read_dir(root.join("crates"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name != "napl-bench")
        .map(|name| format!("crates/{name}/src"))
        .collect()
}

fn product_sites() -> Sites {
    let root = repository();
    let mut sites = Sites::new();
    let mut bases = shipped_crates(&root);
    bases.extend(SCRIPTS.iter().map(|path| path.to_string()));
    for base in bases {
        let mut found = Vec::new();
        files(&root.join(base), &mut found);
        for path in found {
            let name = path
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&path).unwrap();
            if name.ends_with(".rs") {
                scan_rust(&name, &text, &mut sites);
            } else if name.starts_with("action/") {
                scan_script(&name, &text, &mut sites);
            }
        }
    }
    sites
}

fn expected() -> Sites {
    let mut sites = Sites::new();
    for line in EXPECTED.lines().filter(|line| line.contains(" | ")) {
        let (file, rest) = line.split_once(" | ").unwrap();
        let (scope, rest) = rest.split_once(" | ").unwrap();
        let (site, count) = rest.rsplit_once(" | ").unwrap();
        let key = (file.to_string(), scope.to_string(), site.to_string());
        assert!(
            sites.insert(key, count.parse().unwrap()).is_none(),
            "{line}"
        );
    }
    sites
}

fn lines_missing_from(sites: &Sites, other: &Sites) -> Vec<String> {
    sites
        .iter()
        .filter(|(key, count)| other.get(*key) != Some(*count))
        .map(|((file, scope, site), count)| format!("{file} | {scope} | {site} | {count}"))
        .collect()
}

#[test]
fn only_the_listed_places_block_or_exit_with_a_gating_code() {
    let (found, listed) = (product_sites(), expected());
    let new = lines_missing_from(&found, &listed);
    let gone = lines_missing_from(&listed, &found);
    assert!(
        new.is_empty() && gone.is_empty(),
        "K-08 permits four blocking paths. A place that answers block or ends with a code of its own changed.\n\
         Found but not listed (a fifth path, unless it belongs to one of the groups in EXPECTED):\n{}\n\
         Listed but not found:\n{}",
        new.join("\n"),
        gone.join("\n")
    );
}

#[test]
fn a_harness_hook_file_runs_nothing_but_napl_hook() {
    for file in HOOK_FILES {
        let text = std::fs::read_to_string(repository().join(file)).unwrap();
        let commands: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("\"command\":") || line.starts_with("command ="))
            .collect();
        assert!(!commands.is_empty(), "{file}");
        for line in commands {
            assert!(
                line.contains("napl hook ") && line.trim_end_matches(',').ends_with("exit 0\""),
                "{file}: a hook that is not napl hook, or passes on its exit code, can block: {line}"
            );
        }
    }
}

#[test]
fn the_scanner_sees_each_way_to_block() {
    let planted = r#"
        enum Reply { Allow, Block(String) }
        fn fifth() -> Reply { use Reply::*; Reply::Block("no".into()); Self::Block(x) }
        fn words() { json!({"decision": "block"}); json!({"continue": false}); "permissionDecision"; }
        fn written() { "{\"decision\":\"deny\"}"; }
        fn gate() -> CliResult { CliResult { stdout, exit_code: 1 } }
        fn gate_by_name() { emit(&body, FINDINGS_EXIT); Failure::new("behind", 1, "x"); }
        fn gate_by_code() { let exit_code = if drifted { 1 } else { 0 }; emit(&body, code) }
        fn ends() { std::process::exit(1); ExitCode::from(3); ExitCode::FAILURE }
        fn hooked() { install("pre-push") }
        #[cfg(test)]
        mod tests { fn ignored() { std::process::exit(9) } }
        // std::process::exit(8)
    "#;
    let mut sites = Sites::new();
    scan_rust("planted.rs", planted, &mut sites);
    scan_script(
        "planted.sh",
        "exit 2\nx || die \"drift\"\nexit 0\n",
        &mut sites,
    );
    let seen: Vec<String> = sites
        .keys()
        .map(|(_, scope, site)| format!("{scope}: {site}"))
        .collect();
    assert_eq!(
        seen,
        [
            "ends: ExitCode::FAILURE",
            "ends: ExitCode::from 3",
            "ends: exit 1",
            "fifth: Reply::Block",
            "fifth: use Reply :: *",
            "gate: exit_code = 1",
            "gate_by_code: emit code",
            "gate_by_code: exit_code = if drifted { 1 } else { 0 }",
            "gate_by_name: FINDINGS_EXIT",
            "gate_by_name: Failure \"behind\" 1",
            "gate_by_name: emit FINDINGS_EXIT",
            "hooked: \"pre-push\"",
            "words: \"block\"",
            "words: \"continue\"",
            "words: \"permissionDecision\"",
            "written: \"{\\\"decision\\\":\\\"deny\\\"}\"",
            "-: die",
            "-: exit 2",
        ]
    );
}
