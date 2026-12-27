//! `napl ci`: the intent diff, spec sync, drift and landing checks, run through
//! the binary on scripted git repositories.

#![cfg(unix)]

mod common;
#[path = "common/repo.rs"]
mod repo;

use common::{capture_prompt, napl_json, read, scratch, write, Scratch};
use napl::canon::canonical_bytes;
use napl::review::conduct;
use napl::store_view::ObjectSource;
use napl_store::store_hash::ObjectKind;
use napl_store::store_linemap::fingerprint::{LineMap, Syntax};
use repo::{
    approve, ci, commit_all, git, land, pr_diff, propose, run, spec_head, workspace, NAPL, PRICING,
    PROMPT,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::Cursor;
use std::path::{Path, PathBuf};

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
            "outsideCovers",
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
        vec!["intent-diff", "--base", &base, "--base-commit", &base],
        vec!["spec-sync", "--base", &base, "--base-commit", "HEAD"],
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

const REFUNDS: &str = "app/refunds.py";

const REFUNDS_SPEC: &str = "---\nmodule: refunds\nkind: anchored\ncovers: [\"app/**\"]\n---\n# Refunds\n\n## Rules {#rules}\n\nA refund above the order total is refused.\n\nA refund lowers the balance.\n\nA receipt names the order.\n";

const REFUNDS_CODE: &str = "\"\"\"Refund rules.\"\"\"\n\nLIMIT = 50\n\n\ndef refund(order, amount):\n    if amount > order.total:\n        raise ValueError(\"too much\")\n    order.balance -= amount\n    return order\n\n\ndef receipt(order):\n    return f\"refunded {order.id}\"\n";

fn proposed(ws: &Path, arguments: Value) -> String {
    let mut call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "napl_propose"}});
    let mut given = arguments;
    given["promptEventIds"] = json!([capture_prompt(ws, "change the refunds")]);
    call["params"]["arguments"] = given;
    let mut session = napl::mcp::Session::new(Some(ws.to_path_buf()));
    let reply = napl::mcp::handle_line(&mut session, &call.to_string()).unwrap();
    reply["result"]["structuredContent"]["proposalId"]
        .as_str()
        .unwrap_or_else(|| panic!("{reply}"))
        .to_string()
}

fn refunds_repository(label: &str) -> (Scratch, PathBuf, String, String) {
    let (dir, root, _) = repository(label);
    write(&root.join(REFUNDS), REFUNDS_CODE);
    write(&root.join("requirements/refunds.napl"), REFUNDS_SPEC);
    let claims = dir.root.join("claims.json");
    write(
        &claims,
        &json!([
            {"sentence": {"promptLines": [10, 10]}, "path": REFUNDS, "lines": [7, 8]},
            {"sentence": {"promptLines": [12, 12]}, "path": REFUNDS, "lines": [9, 9]},
            {"sentence": {"promptLines": [14, 14]}, "path": REFUNDS, "lines": [13, 14]},
        ])
        .to_string(),
    );
    let claims = claims.to_str().unwrap();
    napl_json(
        &root,
        &["add", "--module", "refunds", "--attribution", claims],
    );
    napl_json(&root, &["commit"]);
    let base = spec_head(&root);
    let base_commit = commit_all(&root, "refunds");
    (dir, root, base, base_commit)
}

fn pending_states(body: &Value) -> Vec<(&str, &str)> {
    body["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| finding["code"] == "pending-proposals")
        .map(|finding| {
            (
                finding["state"].as_str().unwrap(),
                finding["level"].as_str().unwrap(),
            )
        })
        .collect()
}

#[test]
fn a_pull_request_names_the_proposals_behind_its_hunks_and_keeps_unexplained_code_apart() {
    let (_dir, root, base, base_commit) = refunds_repository("ci-claims");
    let refused =
        napl_json(&root, &["status", "--module", "refunds"])["plan"]["sentences"][0]["id"].clone();
    let code = REFUNDS_CODE
        .replace("LIMIT = 50", "LIMIT = 80")
        .replace("order.balance -= amount", "order.balance -= amount + 0")
        .replace("refunded {order.id}", "paid back {order.id}");
    write(&root.join(REFUNDS), &code);
    write(&root.join("scripts/deploy.sh"), "true\n");
    let unchanged = proposed(
        &root,
        json!({"disposition": "no-spec-change", "reason": "a new bound", "module": "refunds",
            "attribution": [{"sentence": refused, "path": REFUNDS, "lines": [3, 3]}]}),
    );
    napl_json(&root, &["proposal", "share", &unchanged]);
    commit_all(&root, "claims");
    let spec_sync = ["spec-sync", "--base", &base, "--base-policy-absent"];
    let (status, body) = ci(&root, &spec_sync, "");
    assert_eq!(status, 0, "a claims-only proposal only warns: {body}");
    assert_eq!(pending_states(&body), [("claims-only", "warn")], "{body}");

    let amended = proposed(
        &root,
        json!({"disposition": "amended", "module": "refunds", "rationale": "keep a ledger",
            "ops": [{"op": "add-sentence", "section": "rules", "text": "A refund is written to the ledger."}],
            "attribution": [{"sentence": {"promptLines": [16, 16]}, "path": REFUNDS, "lines": [9, 9]}]}),
    );
    napl_json(&root, &["proposal", "share", &amended]);
    commit_all(&root, "amendment");
    let (status, body) = ci(&root, &spec_sync, "");
    assert_eq!(status, 1, "{body}");
    assert_eq!(
        pending_states(&body),
        [("proposed", "fail"), ("claims-only", "warn")],
        "{body}"
    );

    let diff = pr_diff(&root, &base_commit);
    let args = ["intent-diff", "--base", &base, "--hunks", "-"];
    let (status, body) = ci(&root, &args, &diff);
    assert_eq!(status, 0, "{body}");
    assert_eq!(
        body["uncoveredHunks"],
        json!([
            {"module": "refunds", "path": REFUNDS, "lines": [3, 3], "proposal": unchanged},
            {"module": "refunds", "path": REFUNDS, "lines": [9, 9], "proposal": amended},
            {"module": "refunds", "path": REFUNDS, "lines": [14, 14]},
        ]),
        "{body}"
    );
    assert_eq!(
        body["outsideCovers"],
        json!(["scripts/deploy.sh"]),
        "{body}"
    );

    let mut markdown = vec!["ci"];
    markdown.extend_from_slice(&args);
    markdown.push("--markdown");
    let comment = String::from_utf8(run(&root, NAPL, &markdown, &[], &diff).stdout).unwrap();
    for section in [
        "### Unexplained code\n- `app/refunds.py` line 14 (module `refunds`)\n".to_string(),
        format!("### Code said to change no requirement\n- `app/refunds.py` line 3 (module `refunds`, proposal `{unchanged}`): `A refund above the order total is refused.`\n"),
        format!("### Code a waiting proposal claims\n- `app/refunds.py` line 9 (module `refunds`, proposal `{amended}`)\n"),
        "### Code outside every `covers`\n- `scripts/deploy.sh`\n".to_string(),
    ] {
        assert!(comment.contains(&section), "{section}{comment}");
    }
}

#[test]
fn a_new_module_blocks_a_pull_request_unless_the_base_has_no_store() {
    let (_dir, root, base) = repository("ci-new-module");
    write(
        &root.join("crates/gifts/gifts.napl"),
        "---\nmodule: gifts\nkind: spec\n---\n# Gifts\n\nGifts are wrapped.\n",
    );
    commit_all(&root, "gifts");
    let new = |body: &Value| -> Vec<String> {
        codes(body)
            .into_iter()
            .filter(|(code, _)| *code == "spec-new")
            .map(|(_, level)| level.to_string())
            .collect()
    };
    let adopting = ["spec-sync", "--base-absent", "--base-policy-absent"];
    let (status, body) = ci(&root, &adopting, "");
    assert_eq!(
        (status, new(&body)),
        (0, vec!["warn".to_string()]),
        "{body}"
    );
    let adopted = ["spec-sync", "--base", &base, "--base-policy-absent"];
    let (status, body) = ci(&root, &adopted, "");
    assert_eq!(
        (status, new(&body)),
        (1, vec!["fail".to_string()]),
        "{body}"
    );

    let id = proposed(
        &root,
        json!({"disposition": "amended", "module": "gifts", "rationale": "wrap gifts", "fromWorkingTree": true}),
    );
    napl_json(&root, &["proposal", "share", &id]);
    commit_all(&root, "shared");
    let (status, body) = ci(&root, &adopted, "");
    assert_eq!(new(&body), ["warn"], "{body}");
    assert_eq!(status, 1, "the waiting proposal still blocks: {body}");

    let reviewed = conduct(&root, "me", &mut Cursor::new("y\n"), &mut Vec::new()).unwrap();
    assert!(reviewed["decisions"][0]["landed"].is_string(), "{reviewed}");
    commit_all(&root, "approved");
    let (status, body) = ci(&root, &adopted, "");
    assert_eq!((status, new(&body)), (0, Vec::new()), "{body}");
}

#[test]
fn doctor_notes_a_forge_remote_whose_workflows_never_run_spec_sync() {
    let (_dir, root, _) = repository("ci-doctor");
    let checked = || -> (String, String) {
        let output = run(&root, NAPL, &["doctor", "--json"], &[], "");
        let body: Value = serde_json::from_slice(&output.stdout).unwrap();
        let check = body["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["id"] == "ci")
            .unwrap()
            .clone();
        (
            check["status"].as_str().unwrap().to_string(),
            check["detail"].as_str().unwrap().to_string(),
        )
    };
    git(&root, &["remote", "add", "origin", "/srv/git/pricing.git"]);
    assert_eq!(checked().0, "pass", "a path is not a forge");
    git(
        &root,
        &["remote", "set-url", "origin", "git@github.com:o/r.git"],
    );
    assert_eq!(checked().0, "note");
    let workflow = root.join(".github/workflows/napl.yml");
    write(
        &workflow,
        "jobs:\n  spec-sync:\n    name: napl spec sync\n    # run: napl ci spec-sync\n",
    );
    assert_eq!(checked().0, "note", "a job name runs nothing");
    for step in [
        "          mode: spec-sync\n",
        "      - run: napl ci spec-sync --base-absent\n",
    ] {
        write(&workflow, &format!("jobs:\n  check:\n    steps:\n{step}"));
        let (status, detail) = checked();
        assert_eq!(status, "pass", "{detail}");
        assert!(detail.contains(".github/workflows/napl.yml"), "{detail}");
    }
}

fn claimed_code() -> String {
    REFUNDS_CODE
        .replace("LIMIT = 50", "LIMIT = 80")
        .replace("> order.total:", "> order.total + LIMIT:")
        .replace("\"too much\"", "\"too much by far\"")
        .replace("balance -= amount\n", "balance -= amount + 0\n")
}

fn drafted_claim(root: &Path, code: &str) -> String {
    let sentences =
        napl_json(root, &["status", "--module", "refunds"])["plan"]["sentences"].clone();
    write(&root.join(REFUNDS), code);
    proposed(
        root,
        json!({"disposition": "no-spec-change", "reason": "a new bound", "module": "refunds",
        "attribution": [
            {"sentence": sentences[0]["id"], "path": REFUNDS, "lines": [3, 3]},
            {"sentence": sentences[1]["id"], "path": REFUNDS, "lines": [7, 9]},
        ]}),
    )
}

fn shared_claim(root: &Path) -> String {
    let id = drafted_claim(root, &claimed_code());
    napl_json(root, &["proposal", "share", &id]);
    commit_all(root, "claims");
    id
}

type Hunk = (u64, u64, bool);

fn hunks(body: &Value) -> Vec<Hunk> {
    body["uncoveredHunks"]
        .as_array()
        .unwrap_or_else(|| panic!("{body}"))
        .iter()
        .map(|hunk| {
            (
                hunk["lines"][0].as_u64().unwrap(),
                hunk["lines"][1].as_u64().unwrap(),
                hunk.get("proposal").is_some(),
            )
        })
        .collect()
}

fn hunks_in_a_clone(scratch: &Path, name: &str, base: &str, base_commit: &str) -> Vec<Hunk> {
    git(scratch, &["clone", "--quiet", "ws", name]);
    let clone = scratch.join(name);
    let empty = scratch.join(format!("{name}-data"));
    let diff = pr_diff(&clone, base_commit);
    let args = [
        "ci",
        "intent-diff",
        "--base",
        base,
        "--base-policy-absent",
        "--hunks",
        "-",
    ];
    let envs = [("XDG_DATA_HOME", empty.to_str().unwrap())];
    let output = run(&clone, NAPL, &args, &envs, &diff);
    hunks(&serde_json::from_slice(&output.stdout).unwrap())
}

fn moved_code() -> String {
    let code = claimed_code().replace("refunded {order.id}", "paid back {order.id}");
    format!("import os\n{code}")
}

#[test]
fn a_shared_claim_explains_in_a_pull_request_only_the_claimed_lines_that_still_stand_once() {
    let (dir, root, base, base_commit) = refunds_repository("ci-follow");
    shared_claim(&root);
    napl_json(&root, &["gc", "--apply"]);
    commit_all(&root, "swept");
    let read_in = |name: &str| hunks_in_a_clone(&dir.root, name, &base, &base_commit);
    let rewritten = |name: &str, code: String| {
        write(&root.join(REFUNDS), &code);
        commit_all(&root, name);
        read_in(name)
    };

    assert_eq!(read_in("drafted"), [(3, 3, true), (7, 9, true)]);
    assert_eq!(
        rewritten("moved", moved_code()),
        [(1, 1, false), (4, 4, true), (8, 10, true), (15, 15, false)]
    );
    let inside = moved_code().replace("too much by far", "far too much");
    assert_eq!(
        rewritten("inside", inside),
        [
            (1, 1, false),
            (4, 4, true),
            (8, 8, true),
            (9, 9, false),
            (10, 10, true),
            (15, 15, false)
        ]
    );
    let drafted_here = [
        "intent-diff",
        "--base",
        &base,
        "--base-policy-absent",
        "--hunks",
        "-",
    ];
    let (_, body) = ci(&root, &drafted_here, &pr_diff(&root, &base_commit));
    assert!(
        hunks(&body).contains(&(8, 10, true)),
        "a reader with the draft follows it as before: {body}"
    );
    let same_length = moved_code().replace("LIMIT = 80", "LIMIT = 90");
    assert_eq!(
        rewritten("same-length", same_length),
        [(1, 1, false), (4, 4, false), (8, 10, true), (15, 15, false)]
    );
    let twice = format!("{}\nLIMIT = 80\n", moved_code());
    assert_eq!(
        rewritten("twice", twice),
        [(1, 1, false), (4, 4, false), (8, 10, true), (15, 17, false)]
    );
}

#[test]
fn a_shared_claim_on_a_line_with_an_unclaimed_double_never_moves_to_the_double() {
    let (dir, root, base, base_commit) = refunds_repository("ci-double");
    let sentences =
        napl_json(&root, &["status", "--module", "refunds"])["plan"]["sentences"].clone();
    let code =
        "def a(order):\n    check(order)\n    return order.paid\n\n\ndef b(order):\n    return order.paid\n";
    write(&root.join(REFUNDS), code);
    let shared = |lines: [u32; 2]| {
        let id = proposed(
            &root,
            json!({"disposition": "no-spec-change", "reason": "same rule", "module": "refunds",
                "attribution": [{"sentence": sentences[0]["id"], "path": REFUNDS, "lines": lines}]}),
        );
        napl_json(&root, &["proposal", "share", &id]);
    };
    let explained = |name: &str, code: String| -> Vec<(u64, u64)> {
        write(&root.join(REFUNDS), &code);
        commit_all(&root, name);
        hunks_in_a_clone(&dir.root, name, &base, &base_commit)
            .into_iter()
            .filter(|(_, _, claimed)| *claimed)
            .map(|(first, last, _)| (first, last))
            .collect()
    };
    let rewritten = code.replacen("    return order.paid\n", "    return None\n", 1);

    shared([3, 3]);
    assert_eq!(explained("alone", code.to_string()), [(3, 3)]);
    assert_eq!(explained("alone-rewritten", rewritten.clone()), []);
    write(&root.join(REFUNDS), code);
    shared([2, 3]);
    assert_eq!(
        explained("pair-moved", format!("import os\n{code}")),
        [(3, 4)]
    );
    assert_eq!(explained("pair-rewritten", rewritten), [(2, 2)]);
}

fn renamed_record(root: &Path, id: &str, case: &str) {
    let store = napl::disk::open(root);
    let read_object = |name: &str| -> Value {
        let (_, payload) = napl::store_view::get_object(&store, name).unwrap();
        serde_json::from_slice(&payload).unwrap()
    };
    let reference = root.join(".napl/store/proposals").join(id);
    let object = read(&reference).lines().next().unwrap().to_string();
    let mut proposal = read_object(&object);
    let mut record = read_object(proposal["claimLines"][REFUNDS].as_str().unwrap());
    let publish = |record: &Value| {
        json!(napl_store::store_io::publish_object(
            &store.root,
            ObjectKind::ClaimLines,
            &canonical_bytes(record),
            &object,
        )
        .unwrap())
    };
    match case {
        "older" => assert!(proposal
            .as_object_mut()
            .unwrap()
            .remove("claimLines")
            .is_some()),
        "missing" => proposal["claimLines"][REFUNDS] = json!("0".repeat(64)),
        "damaged" => {
            record.as_object_mut().unwrap().remove("salt");
            proposal["claimLines"][REFUNDS] = publish(&record);
        }
        "another-file" => {
            record["fileHash"] = json!("2".repeat(64));
            proposal["claimLines"][REFUNDS] = publish(&record);
        }
        _ => {
            assert_eq!(record["runs"].as_array_mut().unwrap().pop().unwrap()[0], 7);
            proposal["claimLines"][REFUNDS] = publish(&record);
        }
    }
    let renamed = napl::disk::publish(
        &store,
        ObjectKind::Proposal,
        &canonical_bytes(&proposal),
        &object,
    )
    .unwrap();
    write(&reference, &format!("{renamed}\n"));
}

#[test]
fn a_shared_claim_with_no_usable_record_counts_only_on_the_bytes_it_was_read_from() {
    for case in ["older", "missing", "damaged", "another-file", "short"] {
        let (dir, root, base, base_commit) = refunds_repository(&format!("ci-unrecorded-{case}"));
        let id = shared_claim(&root);
        renamed_record(&root, &id, case);
        commit_all(&root, case);
        let read_in = |name: &str| hunks_in_a_clone(&dir.root, name, &base, &base_commit);

        assert_eq!(read_in("drafted"), [(3, 3, true), (7, 9, true)], "{case}");
        write(&root.join(REFUNDS), &moved_code());
        commit_all(&root, "moved");
        assert_eq!(
            read_in("moved"),
            [
                (1, 1, false),
                (4, 4, case == "short"),
                (8, 10, false),
                (15, 15, false)
            ],
            "{case}"
        );
        napl_json(&root, &["gc", "--apply"]);
        let (_, land) = ci(&root, &["land"], "");
        let found: Vec<&str> = land["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|finding| finding["kind"].as_str())
            .collect();
        let wanted: &[&str] = if case == "damaged" {
            &["invalid-record"]
        } else {
            &[]
        };
        assert_eq!(found, wanted, "{case}: {land}");

        let teammate = dir.root.join("drafted");
        let reviewed = conduct(&teammate, "me", &mut Cursor::new("y\n"), &mut Vec::new()).unwrap();
        assert!(
            reviewed["decisions"][0]["landed"].is_string(),
            "{case}: {reviewed}"
        );
        let shown = napl_json(&teammate, &["proposal", "show", &id]);
        assert_eq!(shown["state"], "landed", "{case}: {shown}");
    }
}

fn store_names(root: &Path) -> BTreeSet<String> {
    let store = napl::disk::open(root);
    ObjectSource::names(&store).unwrap().into_iter().collect()
}

fn stored(root: &Path, name: &str) -> (ObjectKind, Vec<u8>) {
    napl::store_view::get_object(&napl::disk::open(root), name).unwrap()
}

#[test]
fn a_share_and_an_approval_that_lands_nothing_store_fingerprints_of_the_claimed_lines_only() {
    let code = claimed_code().replace("refunded {order.id}", "paid back {order.id}")
        + "\n\nTOKEN = \"not claimed\"\n";
    let prints = LineMap::from_bytes(code.as_bytes(), Syntax::Python).prints;
    let claimed = json!([[3, [prints[2]]], [7, prints[6..9]]]);
    for act in ["share", "approve"] {
        let (_dir, root, _, _) = refunds_repository(&format!("ci-claimed-only-{act}"));
        let before = store_names(&root);
        let id = drafted_claim(&root, &code);
        assert_eq!(store_names(&root), before, "a draft stores nothing");
        if act == "share" {
            napl_json(&root, &["proposal", "share", &id]);
        } else {
            let rewritten = code
                .replace("LIMIT = 80", "LIMIT = order_total")
                .replace(
                    "    if amount > order.total + LIMIT:\n",
                    "    order.check()\n",
                )
                .replace("        raise ValueError(\"too much by far\")\n", "")
                .replace(
                    "    order.balance -= amount + 0\n",
                    "    order.pay_back(amount)\n",
                );
            write(&root.join(REFUNDS), &rewritten);
            let reviewed = conduct(&root, "me", &mut Cursor::new("y\n"), &mut Vec::new()).unwrap();
            assert_eq!(
                reviewed["decisions"][0]["superseded"], "claims-gone",
                "{reviewed}"
            );
        }

        let new: Vec<String> = store_names(&root).difference(&before).cloned().collect();
        let mut kinds: Vec<&str> = new
            .iter()
            .map(|name| stored(&root, name).0.as_wire())
            .collect();
        kinds.sort_unstable();
        let wanted: &[&str] = if act == "share" {
            &["claim-lines", "proposal"]
        } else {
            &["claim-lines", "decision", "proposal"]
        };
        assert_eq!(kinds, wanted, "{act}: {new:?}");
        let name = new
            .iter()
            .find(|name| stored(&root, name).0 == ObjectKind::ClaimLines)
            .unwrap();
        let record: Value = serde_json::from_slice(&stored(&root, name).1).unwrap();
        assert_eq!(record["runs"], claimed, "{act}");
        assert_eq!(record["repeated"], json!([]), "{act}");
        for name in &new {
            let payload = String::from_utf8_lossy(&stored(&root, name).1).into_owned();
            assert!(!payload.contains("not claimed"), "{act}: {payload}");
        }
        let salt = record["salt"].as_str().unwrap();
        assert_eq!(salt.len(), 64, "{record}");
        for command in ["cat-file", "show"] {
            let output = run(&root, NAPL, &[command, name], &[], "");
            let printed = String::from_utf8_lossy(&output.stdout);
            assert!(printed.contains("\"runs\""), "{command}: {printed}");
            assert!(!printed.contains(salt), "{command} prints the salt");
        }
    }
}

#[test]
fn a_claim_lines_record_is_kept_by_the_commit_gate_the_repack_and_gc() {
    let dir = scratch("ci-kept");
    let root = dir.root.join("ws");
    write(&root.join(REFUNDS), REFUNDS_CODE);
    write(&root.join("requirements/refunds.napl"), REFUNDS_SPEC);
    git(&root, &["init", "--quiet", "-b", "main"]);
    napl_json(&root, &["init"]);
    let id = proposed(
        &root,
        json!({"disposition": "amended", "module": "refunds", "rationale": "keep a ledger",
            "ops": [{"op": "add-sentence", "section": "rules", "text": "A refund is written to the ledger."}],
            "attribution": [{"sentence": {"promptLines": [16, 16]}, "path": REFUNDS, "lines": [9, 9]}]}),
    );
    napl_json(&root, &["proposal", "share", &id]);
    let name = store_names(&root)
        .into_iter()
        .find(|name| stored(&root, name).0 == ObjectKind::ClaimLines)
        .unwrap();
    let loose = format!(".napl/store/objects/{}/{}", &name[..2], &name[2..]);
    assert!(root.join(&loose).is_file(), "nothing is packed yet");

    git(&root, &["add", ".napl/store"]);
    git(&root, &["rm", "--cached", "--quiet", &loose]);
    let gate = || -> Value {
        let staged = git(&root, &["diff", "--cached", "--name-only"]);
        let output = run(&root, NAPL, &["precommit"], &[], &staged);
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let refused = gate();
    assert_eq!(refused["outcome"], "store-objects-unstaged", "{refused}");
    assert_eq!(refused["missing"], json!([loose]), "{refused}");
    git(&root, &["add", &loose]);
    assert_eq!(gate()["outcome"], "success", "{}", gate());

    napl_json(&root, &["add", "--module", "refunds"]);
    napl_json(&root, &["commit"]);
    assert!(!root.join(&loose).is_file(), "the commit repacked");
    assert!(store_names(&root).contains(&name));
    napl_json(&root, &["gc", "--apply"]);
    assert!(store_names(&root).contains(&name));
    let checked = napl_json(&root, &["fsck"]);
    assert_eq!(checked["healthy"], true, "{checked}");
}

fn new_modules(body: &Value) -> Vec<(&str, &str)> {
    body["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| finding["code"] == "spec-new")
        .map(|finding| {
            (
                finding["module"].as_str().unwrap(),
                finding["level"].as_str().unwrap(),
            )
        })
        .collect()
}

fn hand_written(root: &Path, module: &str, sentence: &str) {
    write(
        &root.join(format!("crates/{module}/{module}.napl")),
        &format!("---\nmodule: {module}\nkind: spec\n---\n# {module}\n\n{sentence}\n"),
    );
}

#[test]
fn a_spec_file_the_base_commit_already_held_unrecorded_warns_and_a_new_one_fails() {
    let dir = scratch("ci-adopted");
    let root = dir.root.join("ws");
    write(&root.join("notes.txt"), "before napl\n");
    git(&root, &["init", "--quiet", "-b", "main"]);
    let before = commit_all(&root, "before napl");
    assert_eq!(common::napl(&root, &["init"]).exit_code, 0);
    write(&root.join(PROMPT), PRICING);
    land(&root, "pricing");
    hand_written(&root, "gifts", "Gifts are wrapped.");
    let adopted = commit_all(&root, "adopt napl");

    let args = [
        "spec-sync",
        "--base-absent",
        "--base-commit",
        &before,
        "--base-policy-absent",
    ];
    let (status, body) = ci(&root, &args, "");
    assert_eq!((status, new_modules(&body)), (0, vec![("gifts", "warn")]));

    let base = spec_head(&root);
    write(&root.join("notes.txt"), "something else\n");
    let later = commit_all(&root, "something else");
    let against = |commit: Option<&str>| {
        let mut args = vec!["spec-sync", "--base", &base, "--base-policy-absent"];
        args.extend(commit.into_iter().flat_map(|sha| ["--base-commit", sha]));
        ci(&root, &args, "")
    };
    let detail = |body: &Value| body["findings"][0]["detail"].as_str().unwrap().to_string();

    let (status, body) = against(Some(&adopted));
    assert_eq!(
        (status, new_modules(&body)),
        (0, vec![("gifts", "warn")]),
        "{body}"
    );
    assert!(detail(&body).contains("already holds this file"), "{body}");

    let unfetched = "1".repeat(40);
    for commit in [None, Some(unfetched.as_str())] {
        let (status, body) = against(commit);
        assert_eq!(
            (status, new_modules(&body)),
            (1, vec![("gifts", "fail")]),
            "{commit:?}: {body}"
        );
        assert!(
            detail(&body).contains("the base commit was not compared"),
            "{commit:?}: {body}"
        );
    }
    let local = run(&root, NAPL, &["spec-sync", "--base-policy-absent"], &[], "");
    let body: Value = serde_json::from_slice(&local.stdout).unwrap();
    assert!(local.status.success(), "{body}");
    assert!(
        detail(&body).contains("the base commit was not compared"),
        "{body}"
    );

    hand_written(&root, "returns", "Returns are free.");
    commit_all(&root, "a new module");
    git(&root, &["gc", "--quiet", "--aggressive"]);
    let (status, body) = against(Some(&later));
    assert_eq!(
        (status, new_modules(&body)),
        (1, vec![("gifts", "warn"), ("returns", "fail")]),
        "{body}"
    );

    hand_written(&root, "gifts", "Gifts are never wrapped.");
    commit_all(&root, "the unrecorded module changed");
    let (status, body) = against(Some(&later));
    assert_eq!(
        (status, new_modules(&body)),
        (1, vec![("gifts", "fail"), ("returns", "fail")]),
        "{body}"
    );
}
