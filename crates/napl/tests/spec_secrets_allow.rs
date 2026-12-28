mod common;
#[path = "common/repo.rs"]
mod repo;

use std::path::Path;
use std::process::Output;

use common::{napl_source, read, scratch, write};
use napl::review::{decision_json, policy_subject, record_policy_decision};
use repo::{ci, git, land, run, spec_head, NAPL, PRICING, PROMPT};
use serde_json::{json, Value};

const KEY: &str = "AKIAQ7ZRN2PMV4XWT6LB";
const OTHER_KEY: &str = "AKIAJ5HDW8KTQ3NVB9YC";
const DENIED: &str = "nightjar";
const OTHER_PROMPT: &str = "crates/leaf/leaf.napl";

fn said(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn tells_nothing(output: &Output, secrets: &[&str]) {
    let said = said(output).to_lowercase();
    for secret in secrets {
        let chars: Vec<char> = secret.to_lowercase().chars().collect();
        for window in chars.windows(chars.len().min(8)) {
            let part: String = window.iter().collect();
            assert!(
                !said.contains(&part),
                "the output holds a part of a secret: {said}"
            );
        }
    }
}

fn json_of(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| panic!("{err}: {}", said(output)))
}

fn found_in(body: &Value) -> Vec<(String, String)> {
    body["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|finding| finding["code"] == "secret-in-spec")
        .map(|finding| {
            let text = |member: &str| finding[member].as_str().unwrap().to_string();
            (text("path"), text("rule"))
        })
        .collect()
}

fn aws(path: &str) -> (String, String) {
    (path.to_string(), "aws-access-key-id".to_string())
}

fn precommit(ws: &Path, repository: &Path) -> Output {
    let listed = git(
        repository,
        &[
            "diff",
            "--cached",
            "--name-only",
            "--no-renames",
            "--relative",
        ],
    );
    run(ws, NAPL, &["precommit"], &[], &listed)
}

fn printed_entry(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .find_map(|line| line.find("{\"path\"").map(|at| line[at..].to_string()))
        .unwrap_or_else(|| panic!("no entry is printed: {}", said(output)))
}

fn redact_json(deny: &str, entries: &[&str]) -> String {
    format!(
        r#"{{"v":1,"deny":[{deny}],"allowInSpec":[{}]}}"#,
        entries.join(",")
    )
}

#[test]
fn s3_a_false_match_is_allowed_for_that_text_that_rule_and_that_prompt() {
    let dir = scratch("s3-allow");
    let ws = repo::workspace(&dir.root, "");
    let config = ws.join(".napl/redact.json");
    let text = format!("{PRICING}\nThe sample id is {KEY}.\n");
    write(&ws.join(PROMPT), &text);
    land(&ws, "pricing");
    git(&dir.root, &["add", "-A"]);

    let refused = precommit(&ws, &dir.root);
    let body = json_of(&refused);
    assert_eq!(refused.status.code(), Some(1), "{body}");
    assert_eq!(body["outcome"], "secret-in-spec", "{body}");
    assert!(
        body["detail"].as_str().unwrap().contains("not a secret"),
        "{body}"
    );
    let entry = printed_entry(&refused);
    let parsed: Value = serde_json::from_str(&entry).unwrap();
    assert_eq!(parsed["path"], PROMPT);
    assert_eq!(parsed["rule"], "aws-access-key-id");
    assert_eq!(body["findings"][0]["allow"], parsed, "{body}");
    tells_nothing(&refused, &[KEY]);

    write(&config, &redact_json("", &[&entry]));
    let unstaged = precommit(&ws, &dir.root);
    assert_eq!(unstaged.status.code(), Some(1), "{}", said(&unstaged));
    tells_nothing(&unstaged, &[KEY]);

    git(&dir.root, &["add", "-A"]);
    let taken = precommit(&ws, &dir.root);
    assert_eq!(taken.status.code(), Some(0), "{}", said(&taken));
    assert_eq!(found_in(&json_of(&taken)), []);
    tells_nothing(&taken, &[KEY]);

    write(&ws.join(PROMPT), &format!("{text}\nOne plain line.\n"));
    for args in [
        vec!["check", PROMPT, "--lines"],
        vec!["add", "--module", "pricing", "--check"],
        vec!["add", PROMPT],
    ] {
        let output = run(&ws, NAPL, &args, &[], "");
        assert_eq!(output.status.code(), Some(0), "{args:?} {}", said(&output));
        assert_eq!(found_in(&json_of(&output)), [], "{args:?}");
        tells_nothing(&output, &[KEY]);
    }

    let more = format!("{text}\nThe live id is {OTHER_KEY}.\n");
    write(&ws.join(PROMPT), &more);
    let checked = run(&ws, NAPL, &["check", PROMPT], &[], "");
    assert_eq!(found_in(&json_of(&checked)), [aws(PROMPT)]);
    let added = run(&ws, NAPL, &["add", "--module", "pricing"], &[], "");
    assert_eq!(found_in(&json_of(&added)), [aws(PROMPT)]);
    land(&ws, "pricing");
    git(&dir.root, &["add", "-A"]);
    let other = precommit(&ws, &dir.root);
    assert_eq!(other.status.code(), Some(1), "{}", said(&other));
    let body = json_of(&other);
    assert_eq!(found_in(&body), [aws(PROMPT)], "{body}");
    assert_ne!(printed_entry(&other), entry);
    for output in [&checked, &added, &other] {
        tells_nothing(output, &[KEY, OTHER_KEY]);
    }

    write(&ws.join(PROMPT), &text);
    napl_source(
        &ws,
        "leaf",
        &[],
        &format!("# leaf\n\nThe sample id is {KEY}."),
    );
    let elsewhere = run(&ws, NAPL, &["check", OTHER_PROMPT], &[], "");
    assert_eq!(found_in(&json_of(&elsewhere)), [aws(OTHER_PROMPT)]);
    tells_nothing(&elsewhere, &[KEY]);
    std::fs::remove_file(ws.join(OTHER_PROMPT)).unwrap();

    let block = format!("-----BEGIN RSA PRIVATE KEY-----\n{DENIED}\n-----END RSA PRIVATE KEY-----");
    write(&ws.join(PROMPT), &format!("{PRICING}\n{block}\n"));
    write(&config, &redact_json("", &[]));
    let first = run(&ws, NAPL, &["check", PROMPT], &[], "");
    assert_eq!(
        found_in(&json_of(&first)),
        [(PROMPT.to_string(), "private-key-block".to_string())]
    );
    git(&dir.root, &["add", "-A"]);
    let block_refused = precommit(&ws, &dir.root);
    let block_entry = printed_entry(&block_refused);
    write(
        &config,
        &redact_json(&format!("\"{DENIED}\""), &[&block_entry]),
    );
    let denied = run(&ws, NAPL, &["check", PROMPT], &[], "");
    assert_eq!(
        found_in(&json_of(&denied)),
        [(PROMPT.to_string(), "deny-list".to_string())],
        "a deny match is not silenced by an entry"
    );
    tells_nothing(&denied, &[DENIED]);

    write(&config, &redact_json("", &[&entry]));
    let log = json_of(&run(&ws, NAPL, &["log"], &[], ""));
    let transition = log["entries"][0]["transition"].as_str().unwrap();
    let note = format!("the sample id is {KEY}");
    let noted = run(
        &ws,
        NAPL,
        &["notes", "add", "--to", transition, "--note", &note],
        &[],
        "",
    );
    assert_eq!(
        json_of(&noted)["redacted"],
        json!(["aws-access-key-id"]),
        "{}",
        said(&noted)
    );
    let name = json_of(&noted)["note"].as_str().unwrap().to_string();
    let stored = napl::store_view::get_blob(&napl::disk::open(&ws), &name).unwrap();
    let stored = String::from_utf8(stored).unwrap();
    assert!(stored.contains("[redacted:secret]"), "{stored}");
    assert!(!stored.contains(&KEY[..8]), "{stored}");
    tells_nothing(&noted, &[KEY]);
}

fn base_file(dir: &Path, policy: &str) -> String {
    write(&dir.join("base.json"), policy);
    common::display(&dir.join("base.json"))
}

fn warned_fields(findings: &Value) -> Vec<String> {
    findings
        .as_array()
        .into_iter()
        .flatten()
        .filter(|finding| finding["code"] == "policy-value-refused")
        .map(|finding| {
            assert_eq!(finding["level"], "warn", "{finding}");
            finding["field"].as_str().unwrap().to_string()
        })
        .collect()
}

fn failed_codes(body: &Value) -> Vec<String> {
    body["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|finding| finding["level"] == "fail")
        .map(|finding| finding["code"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn s4_a_refused_value_in_the_base_policy_locks_nobody_out() {
    let dir = scratch("s4-base");
    let ws = repo::workspace(&dir.root, "");
    let policy = ws.join(".napl/policy.json");
    let held = r#"{"v":1,"review":{"viaPr":true,"approvers":["principal:lead"]}}"#;
    let base = base_file(&dir.root, held);
    let sync = || {
        let output = run(&ws, NAPL, &["spec-sync", "--base-policy", &base], &[], "");
        (output.status.code().unwrap(), json_of(&output))
    };

    write(&policy, held);
    let (code, body) = sync();
    assert_eq!(code, 0, "{body}");
    assert_eq!(warned_fields(&body["findings"]), ["review.viaPr"], "{body}");
    assert_eq!(warned_fields(&body["policy"]["warnings"]), ["review.viaPr"]);
    assert_eq!(body["policy"]["effective"]["review"]["viaPr"], false);
    assert_eq!(
        body["policy"]["effective"]["review"]["approvers"],
        json!(["principal:lead"])
    );
    let snapshot = spec_head(&ws);
    let (code, body) = ci(
        &ws,
        &["spec-sync", "--base", &snapshot, "--base-policy", &base],
        "",
    );
    assert_eq!(code, 0, "{body}");
    assert_eq!(warned_fields(&body["findings"]), ["review.viaPr"], "{body}");
    let (code, body) = ci(&ws, &["drift", "--base-policy", &base], "");
    assert_eq!(code, 0, "{body}");
    assert_eq!(warned_fields(&body["policy"]["warnings"]), ["review.viaPr"]);

    let repaired = r#"{"v":1,"review":{"approvers":["principal:lead"]}}"#;
    write(&policy, repaired);
    let (code, body) = sync();
    assert_eq!(code, 1, "{body}");
    assert_eq!(failed_codes(&body), ["policy-changed-undecided"], "{body}");
    let subject = policy_subject(Some(repaired.as_bytes()));
    let decision = decision_json(&subject, "approved", "lead", "tty", None);
    record_policy_decision(&ws, &subject, &decision).unwrap();
    let (code, body) = sync();
    assert_eq!(code, 0, "{body}");
    assert_eq!(warned_fields(&body["findings"]), ["review.viaPr"], "{body}");

    write(&policy, r#"{"v":1,"rawSync":true}"#);
    for given in [
        base_file(&dir.root, r#"{"v":1}"#),
        base_file(&dir.root, held),
    ] {
        let output = run(&ws, NAPL, &["spec-sync", "--base-policy", &given], &[], "");
        let body = json_of(&output);
        assert_eq!(output.status.code(), Some(1), "{body}");
        assert_eq!(failed_codes(&body), ["policy-changed-undecided"], "{body}");
    }
    let broken = base_file(&dir.root, r#"{"v":1,"rawSync":true,"nope":1}"#);
    let output = run(&ws, NAPL, &["spec-sync", "--base-policy", &broken], &[], "");
    assert_eq!(output.status.code(), Some(36), "{}", said(&output));
}

#[test]
fn s5_a_parse_error_of_add_status_and_lint_quotes_no_secret() {
    let dir = scratch("s5-veil");
    let ws = repo::workspace(&dir.root, "");
    write(
        &ws.join(".napl/redact.json"),
        &format!(r#"{{"v":1,"deny":["{DENIED}"]}}"#),
    );
    for secret in [KEY, DENIED] {
        write(
            &ws.join(PROMPT),
            &format!("---\nmodule: pricing\nkind: spec\n{secret}\n---\n# Pricing\n"),
        );
        for args in [
            vec!["add", "--module", "pricing"],
            vec!["add", "--module", "pricing", "--check"],
            vec!["add", PROMPT],
            vec!["status"],
            vec!["status", "--module", "pricing"],
            vec!["lint", "rust"],
        ] {
            let output = run(&ws, NAPL, &args, &[], "");
            assert_ne!(output.status.code(), Some(0), "{args:?} {}", said(&output));
            assert!(said(&output).contains(PROMPT), "{args:?} {}", said(&output));
            assert!(
                said(&output).contains("withheld"),
                "{args:?} {}",
                said(&output)
            );
            tells_nothing(&output, &[secret]);
        }
    }
    write(
        &ws.join(PROMPT),
        "---\nmodule: pricing\nkind: spec\nplain words\n---\n# Pricing\n",
    );
    let plain = run(&ws, NAPL, &["status"], &[], "");
    assert!(said(&plain).contains("plain words"), "{}", said(&plain));
    assert!(read(&ws.join(PROMPT)).contains("plain words"));
}
