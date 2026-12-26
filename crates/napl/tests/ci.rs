//! `napl ci`: the intent diff, spec sync, drift and landing checks, run through
//! the binary on scripted git repositories.

#![cfg(unix)]

mod common;
#[path = "common/repo.rs"]
mod repo;

use common::{read, scratch, write, Scratch};
use repo::{
    approve, ci, commit_all, git, land, pr_diff, propose, run, spec_head, workspace, NAPL, PRICING,
    PROMPT,
};
use serde_json::{json, Value};
use std::path::PathBuf;

fn repository(label: &str) -> (Scratch, PathBuf, String) {
    let dir = scratch(label);
    let root = dir.root.join("ws");
    std::fs::create_dir_all(&root).unwrap();
    let ws = workspace(&root, ".");
    let base = spec_head(&ws);
    (dir, root, base)
}

fn codes(body: &Value) -> Vec<(&str, &str)> {
    body["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|finding| {
            (
                finding["code"].as_str().unwrap(),
                finding["level"].as_str().unwrap(),
            )
        })
        .collect()
}

#[test]
fn an_approved_branch_has_its_intent_reported_and_passes_spec_sync() {
    let (_dir, root, base) = repository("ci-intent");
    let base_commit = git(&root, &["rev-parse", "HEAD"]);
    approve(&root, "shipping", "Express orders ship the same day.");
    commit_all(&root, "express");
    let diff = pr_diff(&root, &base_commit);

    let args = [
        "intent-diff",
        "--base",
        &base,
        "--base-policy-absent",
        "--hunks",
        "-",
    ];
    let (code, body) = ci(&root, &args, &diff);
    assert_eq!(code, 0, "{body}");
    let mut keys: Vec<&str> = body
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "pendingProposals",
            "policyChanged",
            "promptRefs",
            "sentencesAdded",
            "sentencesChanged",
            "sentencesRemoved",
            "uncoveredHunks",
            "undispositioned"
        ]
    );
    assert_eq!(
        body["sentencesAdded"],
        json!([{"module": "pricing", "sentence": "Express orders ship the same day."}])
    );
    assert_eq!(body["sentencesChanged"], json!([]));
    assert_eq!(body["sentencesRemoved"], json!([]));
    assert_eq!(body["uncoveredHunks"], json!([]));
    assert_eq!(body["pendingProposals"], json!([]));
    assert_eq!(body["undispositioned"], Value::Null);
    assert_eq!(body["policyChanged"], false);
    assert_eq!(body["promptRefs"].as_array().unwrap().len(), 1);

    let mut markdown = vec!["ci"];
    markdown.extend_from_slice(&args);
    markdown.push("--markdown");
    let first = run(&root, NAPL, &markdown, &[], &diff);
    let again = run(&root, NAPL, &markdown, &[], &diff);
    let text = String::from_utf8(first.stdout).unwrap();
    assert_eq!(
        text.as_bytes(),
        again.stdout.as_slice(),
        "the comment is stable"
    );
    assert!(text.starts_with("<!-- napl:intent-diff -->\n"), "{text}");
    assert!(
        text.contains("- added: `Express orders ship the same day.`"),
        "{text}"
    );

    let (code, body) = ci(
        &root,
        &["spec-sync", "--base", &base, "--base-policy-absent"],
        "",
    );
    assert_eq!(code, 0, "{body}");
    assert_eq!(body["findings"], json!([]), "{body}");
    assert_eq!(body["notEvaluated"], json!([]));

    let lead = r#"{"v":1,"review":{"approvers":["principal:lead"]}}"#;
    write(&root.join(".napl/policy.json"), lead);
    write(&root.join("lead.json"), lead);
    let (code, body) = ci(
        &root,
        &["spec-sync", "--base", &base, "--base-policy", "lead.json"],
        "",
    );
    assert_eq!(
        code, 1,
        "an approval the base policy does not count: {body}"
    );
    assert_eq!(codes(&body), [("transition-undecided", "fail")]);
}

#[test]
fn unapproved_prose_and_shared_drafts_fail_spec_sync() {
    let (_dir, root, base) = repository("ci-unapproved");
    write(
        &root.join(PROMPT),
        &PRICING.replace("within 30 days", "within 14 days"),
    );
    land(&root, "pricing");
    let (code, body) = ci(
        &root,
        &["spec-sync", "--base", &base, "--base-policy-absent"],
        "",
    );
    assert_eq!(code, 1, "{body}");
    assert_eq!(codes(&body), [("transition-undecided", "fail")]);
    assert_eq!(
        body["findings"][0]["added"],
        json!(["Returns are accepted within 14 days."])
    );
    assert_eq!(
        body["findings"][0]["removed"],
        json!(["Returns are accepted within 30 days."])
    );

    let (_, intent) = ci(&root, &["intent-diff", "--base", &base], "");
    assert_eq!(
        intent["sentencesChanged"],
        json!([{"module": "pricing", "before": "Returns are accepted within 30 days.", "after": "Returns are accepted within 14 days."}])
    );
    assert_eq!(intent["uncoveredHunks"], Value::Null);
    assert_eq!(intent["policyChanged"], Value::Null);

    let (code, body) = ci(
        &root,
        &["spec-sync", "--base-absent", "--base-policy-absent"],
        "",
    );
    assert_eq!(code, 0, "adoption warns and never blocks: {body}");
    assert!(
        codes(&body).iter().all(|(_, level)| *level == "warn"),
        "{body}"
    );

    let id = propose(&root, "shipping", "Gift wrap is free.");
    let shared = common::napl(&root, &["proposal", "share", &id]);
    assert_eq!(shared.exit_code, 0);
    let (code, body) = ci(
        &root,
        &["spec-sync", "--base", &base, "--base-policy-absent"],
        "",
    );
    assert_eq!(code, 1, "{body}");
    assert!(
        codes(&body).contains(&("pending-proposals", "fail")),
        "{body}"
    );
    commit_all(&root, "shared draft");
    let base_commit = git(&root, &["rev-parse", "HEAD~1"]);
    let (_, intent) = ci(
        &root,
        &["intent-diff", "--base", &base, "--hunks", "-"],
        &pr_diff(&root, &base_commit),
    );
    assert_eq!(
        intent["pendingProposals"],
        json!([{"id": id, "module": "pricing", "state": "proposed"}])
    );
}

#[test]
fn drift_warns_unless_the_base_policy_blocks_and_landing_verifies_the_store() {
    let (_dir, root, _) = repository("ci-drift");
    write(
        &root.join("crates/refunds/refunds.napl"),
        "---\nmodule: refunds\nkind: anchored\ncovers: [\"app/**\"]\n---\n# Refunds\n\nA refund is issued within one day.\n",
    );
    write(&root.join("app/refunds.py"), "def refund():\n    pass\n");
    land(&root, "refunds");
    let base = spec_head(&root);
    let base_commit = commit_all(&root, "refunds");
    write(
        &root.join("app/refunds.py"),
        "def refund():\n    pass\n\n\ndef audit():\n    return 1\n",
    );
    commit_all(&root, "audit");
    let diff = pr_diff(&root, &base_commit);

    let (code, body) = ci(
        &root,
        &["drift", "--base-policy-absent", "--hunks", "-"],
        &diff,
    );
    assert_eq!(
        (code, body["conclusion"].as_str()),
        (0, Some("warning")),
        "{body}"
    );
    assert!(
        body["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| finding["type"] == "uncovered-change"
                && finding["path"] == "app/refunds.py"),
        "{body}"
    );
    write(
        &root.join("block.json"),
        r#"{"v":1,"drift":{"ci":"block"}}"#,
    );
    let (code, body) = ci(
        &root,
        &["drift", "--base-policy", "block.json", "--hunks", "-"],
        &diff,
    );
    assert_eq!(
        (code, body["conclusion"].as_str()),
        (1, Some("failure")),
        "{body}"
    );

    let (_, intent) = ci(
        &root,
        &["intent-diff", "--base", &base, "--hunks", "-"],
        &diff,
    );
    assert_eq!(
        intent["uncoveredHunks"][0]["path"], "app/refunds.py",
        "{intent}"
    );

    let (code, body) = ci(&root, &["land"], "");
    assert_eq!(
        (code, body["outcome"].as_str()),
        (0, Some("success")),
        "{body}"
    );
    assert_eq!(body["head"], json!(spec_head(&root)));

    let head = read(&root.join(".napl/store/HEAD"));
    write(
        &root.join(".napl/store/HEAD"),
        &format!("{}\n", "0".repeat(64)),
    );
    let (code, body) = ci(&root, &["land"], "");
    assert_eq!(code, 1, "{body}");
    assert_eq!(body["findings"][0]["kind"], "head-absent");
    let (code, body) = ci(
        &root,
        &["spec-sync", "--base", &base, "--base-policy-absent"],
        "",
    );
    assert_eq!(code, 1, "{body}");
    assert!(codes(&body).contains(&("fsck-failed", "fail")), "{body}");
    write(&root.join(".napl/store/HEAD"), &head);
}

#[test]
fn the_ci_grammar_refuses_what_it_cannot_read() {
    let (_dir, root, base) = repository("ci-usage");
    for args in [
        vec!["nope"],
        vec!["land", "--markdown"],
        vec!["intent-diff"],
        vec!["intent-diff", "--base", "abc"],
        vec!["intent-diff", "--base", &base, "--base-absent"],
        vec!["spec-sync", "--base-policy-absent"],
        vec!["drift", "--base-policy", "-", "--hunks", "-"],
    ] {
        let (code, body) = ci(&root, &args, "");
        assert_eq!(code, 2, "{args:?}: {body}");
    }
    let (code, body) = ci(&root, &["spec-sync", "--base", &base], "");
    assert_eq!(
        (code, body["outcome"].as_str()),
        (2, Some("policy-input-absent"))
    );
    let (code, body) = ci(
        &root,
        &[
            "intent-diff",
            "--base",
            &"1".repeat(64),
            "--base-policy-absent",
        ],
        "",
    );
    assert_ne!(code, 0, "{body}");
    assert_eq!(body["outcome"], "reference-unresolvable", "{body}");
}

#[test]
fn a_head_conflict_resolved_by_keeping_ours_fails_and_the_repair_passes() {
    let (_dir, root, _) = repository("ci-keep-ours");
    git(&root, &["switch", "--quiet", "-c", "feature"]);
    approve(&root, "shipping", "Express orders ship the same day.");
    commit_all(&root, "feature");
    git(&root, &["switch", "--quiet", "main"]);
    approve(&root, "returns", "Refunds take five days.");
    commit_all(&root, "main");
    let main_tip = git(&root, &["rev-parse", "HEAD"]);
    let base = spec_head(&root);
    git(&root, &["switch", "--quiet", "feature"]);
    let ours = read(&root.join(".napl/store/HEAD"));
    let merged = run(
        &root,
        "git",
        &["merge", "--no-ff", "--no-commit", "main"],
        &[],
        "",
    );
    assert!(!merged.status.success(), "the spec head conflicts");

    write(&root.join(".napl/store/HEAD"), &ours);
    commit_all(&root, "keep ours");
    let args = ["spec-sync", "--base", &base, "--base-policy-absent"];
    let (code, body) = ci(&root, &args, "");
    assert_eq!(code, 1, "{body}");
    assert_eq!(
        body["findings"][0]["removed"],
        json!(["Refunds take five days."]),
        "{body}"
    );

    let repaired = run(
        &root,
        NAPL,
        &["merge", "--repair-head", "--theirs", &base],
        &[],
        "",
    );
    assert!(
        repaired.status.success(),
        "{}",
        String::from_utf8_lossy(&repaired.stdout)
    );
    commit_all(&root, "repair");
    assert_eq!(git(&root, &["merge-base", "main", "HEAD"]), main_tip);
    let (code, body) = ci(&root, &args, "");
    assert_eq!(code, 0, "{body}");
}
