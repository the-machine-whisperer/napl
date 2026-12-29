mod common;
#[path = "common/repo.rs"]
mod repo;

use std::path::Path;
use std::process::Output;

use common::{read, scratch, write};
use repo::{commit_all, git, land, run, NAPL, PRICING, PROMPT};
use serde_json::Value;

const KEY: &str = "AKIAQ7ZRN2PMV4XWT6LB";
const DENIED: &str = "nightjar";
const PEM_BODY: &str = "Zm9yIGEgdGVzdCBvbmx5IG5vdCBhIHJlYWwga2V5IGF0IGFsbA";

fn pem() -> String {
    let fence = |edge: &str| format!("-----{edge} RSA PRIVATE KEY-----");
    format!("{}\n{PEM_BODY}\n{}", fence("BEGIN"), fence("END"))
}

fn tells_nothing(output: &Output, secrets: &[&str]) {
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
    .to_lowercase();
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
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "no JSON ({err}): {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn named<'a>(body: &'a Value, code: &str) -> Vec<&'a Value> {
    body["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|finding| finding["code"] == code)
        .collect()
}

fn line_of(text: &str, needle: &str) -> u64 {
    text.lines().position(|line| line.contains(needle)).unwrap() as u64 + 1
}

fn precommit(ws: &Path, repository: &Path, command: &str) -> Output {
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
    let paths = if command == "postcommit" {
        git(
            ws,
            &[
                "diff",
                "--name-only",
                "--no-renames",
                "--relative",
                "HEAD~1",
                "HEAD",
            ],
        )
    } else {
        listed
    };
    run(ws, NAPL, &[command], &[], &paths)
}

#[test]
fn y1_the_policy_takes_the_two_new_fields_and_defaults_them() {
    let dir = scratch("y1");
    let ws = repo::workspace(&dir.root, "");
    let read_with = |policy: &str| {
        write(&dir.root.join("base.json"), policy);
        let base = common::display(&dir.root.join("base.json"));
        run(&ws, NAPL, &["spec-sync", "--base-policy", &base], &[], "")
    };
    let defaults = json_of(&read_with(r#"{"v":1}"#));
    assert_eq!(
        defaults["policy"]["effective"]["preToolGate"], "off",
        "{defaults}"
    );
    assert_eq!(defaults["policy"]["effective"]["localRetentionDays"], 90);
    let given = json_of(&read_with(
        r#"{"v":1,"preToolGate":"commit","localRetentionDays":3650}"#,
    ));
    assert_eq!(
        given["policy"]["effective"]["preToolGate"], "commit",
        "{given}"
    );
    assert_eq!(given["policy"]["effective"]["localRetentionDays"], 3650);
    for (policy, field) in [
        (r#"{"v":1,"preToolGate":"push"}"#, "preToolGate"),
        (r#"{"v":1,"localRetentionDays":0}"#, "localRetentionDays"),
        (r#"{"v":1,"localRetentionDays":3651}"#, "localRetentionDays"),
        (r#"{"v":1,"localRetentionDays":1.5}"#, "localRetentionDays"),
    ] {
        let output = read_with(policy);
        assert_eq!(output.status.code(), Some(36), "{policy}");
        assert_eq!(json_of(&output)["field"], field, "{policy}");
    }
}

#[test]
fn y2_values_napl_ignores_are_refused_by_every_command_that_reads_them() {
    let dir = scratch("y2");
    let ws = repo::workspace(&dir.root, "");
    for (policy, field, instead) in [
        (
            r#"{"v":1,"review":{"viaPr":true}}"#,
            "review.viaPr",
            "approvers",
        ),
        (r#"{"v":1,"rawSync":true}"#, "rawSync", "never sync"),
        (
            r#"{"v":1,"excerpts":"prompt"}"#,
            "excerpts",
            r#"use "rationale" or "none""#,
        ),
    ] {
        write(&ws.join(".napl/policy.json"), policy);
        commit_all(&dir.root, field);
        let base = common::display(&ws.join(".napl/policy.json"));
        let output = run(&ws, NAPL, &["precommit"], &[], PROMPT);
        let body = json_of(&output);
        assert_eq!(output.status.code(), Some(36), "{body}");
        assert_eq!(body["outcome"], "policy-invalid", "{body}");
        assert_eq!(body["field"], field, "{body}");
        assert!(body["detail"].as_str().unwrap().contains(instead), "{body}");
        let judged = json_of(&run(
            &ws,
            NAPL,
            &["spec-sync", "--base-policy", &base],
            &[],
            "",
        ));
        let warned = named(&judged, "policy-value-refused");
        assert_eq!(warned[0]["field"], field, "{judged}");
        assert!(
            warned[0]["detail"].as_str().unwrap().contains(instead),
            "{judged}"
        );
    }
    write(
        &ws.join(".napl/policy.json"),
        r#"{"v":1,"review":{"viaPr":false},"rawSync":false,"excerpts":"none"}"#,
    );
    let base = common::display(&ws.join(".napl/policy.json"));
    let taken = run(&ws, NAPL, &["spec-sync", "--base-policy", &base], &[], "");
    assert_eq!(json_of(&taken)["policy"]["effective"]["excerpts"], "none");
}

#[test]
fn s1_check_warns_about_a_secret_in_a_prompt_and_never_quotes_it() {
    let dir = scratch("s1-check");
    let ws = repo::workspace(&dir.root, "");
    write(
        &ws.join(".napl/redact.json"),
        &format!(r#"{{"v":1,"deny":["{DENIED}"]}}"#),
    );
    let text = format!(
        "{PRICING}\nDeploy {DENIED} with the key {KEY} today.\n\n{}\n",
        pem()
    );
    write(&ws.join(PROMPT), &text);
    let output = run(&ws, NAPL, &["check", PROMPT, "--lines"], &[], "");
    let body = json_of(&output);
    assert_eq!(output.status.code(), Some(0), "{body}");
    assert_eq!(body["valid"], true, "{body}");
    let found = named(&body, "secret-in-spec");
    let rules: Vec<&str> = found
        .iter()
        .map(|finding| finding["rule"].as_str().unwrap())
        .collect();
    assert_eq!(
        rules,
        ["deny-list", "aws-access-key-id", "private-key-block"],
        "{body}"
    );
    assert_eq!(found[1]["path"], PROMPT);
    assert_eq!(found[1]["line"], line_of(&text, KEY));
    assert_eq!(found[1]["level"], "warn");
    assert_eq!(found[2]["line"], line_of(&text, "BEGIN RSA"));
    tells_nothing(&output, &[KEY, DENIED, PEM_BODY]);

    write(
        &ws.join(PROMPT),
        &format!("---\nmodule: pricing\nkind: spec\n{KEY}\n---\n# Pricing\n"),
    );
    let refused = run(&ws, NAPL, &["check", PROMPT], &[], "");
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(named(&json_of(&refused), "secret-in-spec").len(), 1);
    tells_nothing(&refused, &[KEY]);
}

#[test]
fn s1_precommit_refuses_a_secret_the_commit_adds_and_postcommit_records_a_bypass() {
    let dir = scratch("s1-added");
    let ws = repo::workspace(&dir.root, "");
    write(
        &ws.join(".napl/redact.json"),
        &format!(r#"{{"v":1,"deny":["{DENIED}"]}}"#),
    );
    for (added, rule, secret) in [
        (format!("The key is {KEY}."), "aws-access-key-id", KEY),
        (format!("Ship it for {DENIED}."), "deny-list", DENIED),
        (pem(), "private-key-block", PEM_BODY),
    ] {
        let text = format!("{PRICING}\n{added}\n");
        write(&ws.join(PROMPT), &text);
        git(&dir.root, &["add", PROMPT]);
        let output = precommit(&ws, &dir.root, "precommit");
        let body = json_of(&output);
        assert_eq!(output.status.code(), Some(1), "{body}");
        assert_eq!(body["outcome"], "secret-in-spec", "{body}");
        assert_eq!(body["findings"][0]["rule"], rule, "{body}");
        assert_eq!(body["findings"][0]["level"], "fail");
        assert_eq!(body["findings"][0]["path"], PROMPT);
        assert_eq!(
            body["findings"][0]["line"],
            PRICING.lines().count() as u64 + 2
        );
        let detail = body["detail"].as_str().unwrap();
        assert!(
            detail.contains("remove it") && detail.contains("redact.json"),
            "{body}"
        );
        tells_nothing(&output, &[secret]);
    }
    git(&dir.root, &["commit", "--quiet", "-m", "bypassed"]);
    let after = precommit(&ws, &dir.root, "postcommit");
    let body = json_of(&after);
    assert_eq!(body["outcome"], "gate-bypassed", "{body}");
    assert_eq!(body["gate"], "secret-in-spec", "{body}");
    tells_nothing(&after, &[PEM_BODY]);

    write(&ws.join(".napl/redact.json"), "{");
    write(&ws.join(PROMPT), &format!("{PRICING}\nMore.\n"));
    git(&dir.root, &["add", PROMPT]);
    let unread = precommit(&ws, &dir.root, "precommit");
    assert_eq!(unread.status.code(), Some(1));
    assert_eq!(json_of(&unread)["outcome"], "redact-config-unreadable");
}

#[test]
fn s1_precommit_only_warns_about_a_secret_git_already_holds() {
    let dir = scratch("s1-held");
    let ws = repo::workspace(&dir.root, "sub");
    let text = format!("{PRICING}\nThe key is {KEY}.\n");
    write(&ws.join(PROMPT), &text);
    land(&ws, "pricing");
    commit_all(&dir.root, "holds a key");
    git(&dir.root, &["gc", "--quiet"]);
    write(&ws.join(PROMPT), &format!("{text}\nOne more line.\n"));
    land(&ws, "pricing");
    git(&dir.root, &["add", "-A"]);
    let output = precommit(&ws, &dir.root, "precommit");
    let body = json_of(&output);
    assert_eq!(output.status.code(), Some(0), "{body}");
    let found = named(&body, "secret-in-spec");
    assert_eq!(found.len(), 1, "{body}");
    assert_eq!(found[0]["level"], "warn");
    assert_eq!(found[0]["line"], line_of(&text, KEY));
    assert!(String::from_utf8_lossy(&output.stderr).contains("secret-in-spec"));
    tells_nothing(&output, &[KEY]);

    git(&dir.root, &["commit", "--quiet", "-m", "more"]);
    let moved = "crates/pricing/prices.napl";
    git(&ws, &["mv", PROMPT, moved]);
    let renamed = precommit(&ws, &dir.root, "precommit");
    let body = json_of(&renamed);
    assert_eq!(renamed.status.code(), Some(0), "{body}");
    assert_eq!(named(&body, "secret-in-spec")[0]["level"], "warn", "{body}");

    write(
        &ws.join(moved),
        &format!("{}\nAgain {KEY}.\n", read(&ws.join(moved))),
    );
    git(&dir.root, &["add", "-A"]);
    let twice = precommit(&ws, &dir.root, "precommit");
    assert_eq!(twice.status.code(), Some(1));
    assert_eq!(json_of(&twice)["outcome"], "secret-in-spec");
    tells_nothing(&twice, &[KEY]);
}
