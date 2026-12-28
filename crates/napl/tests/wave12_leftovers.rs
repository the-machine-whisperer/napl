//! The leftovers of wave 12: the refused-policy warning in CI, `napl fsck` on
//! adoption records and the running turn at the commit gate.

#![cfg(unix)]

mod common;
#[path = "common/repo.rs"]
mod repo;

use std::io::Cursor;
use std::path::Path;

use common::{read, scratch, write};
use repo::{commit_all, git, run, workspace, NAPL, PRICING, PROMPT};
use serde_json::{json, Value};

const HELD: &str = "{\"v\":1,\"rawSync\":true}\n";

fn script(checkout: &Path, temp: &Path, name: &str, base: &str, head: &str) -> (String, String) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../action/scripts")
        .join(name);
    let path = format!(
        "{}:{}",
        Path::new(NAPL).parent().unwrap().display(),
        std::env::var("PATH").unwrap()
    );
    let summary = temp.join(format!("{name}.md"));
    write(&summary, "");
    let output = run(
        checkout,
        "bash",
        &[script.to_str().unwrap()],
        &[
            ("PATH", &path),
            ("RUNNER_TEMP", temp.to_str().unwrap()),
            ("NAPL_WORKSPACE", "svc"),
            ("GITHUB_STEP_SUMMARY", summary.to_str().unwrap()),
            ("PR_BASE_SHA", base),
            ("PR_HEAD_SHA", head),
            ("PR_NUMBER", ""),
        ],
        "",
    );
    let printed = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{name}: {printed}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    (printed, read(&summary))
}

#[test]
fn l1_the_job_summaries_of_intent_diff_and_drift_name_a_refused_policy_value() {
    let dir = scratch("leftovers-warned");
    let checkout = dir.root.join("checkout");
    let temp = dir.root.join("runner-temp");
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::create_dir_all(&temp).unwrap();
    let ws = workspace(&checkout, "svc");
    write(&ws.join(".napl/policy.json"), HELD);
    let base = commit_all(&checkout, "a policy written before napl refused the value");
    write(&ws.join("README.md"), "notes\n");
    let head = commit_all(&checkout, "a change");

    for (name, heading) in [
        ("intent-diff.sh", "## napl intent diff"),
        ("drift.sh", "## napl drift"),
    ] {
        let (printed, summary) = script(&checkout, &temp, name, &base, &head);
        eprintln!("== {name} output\n{printed}== {name} job summary\n{summary}");
        assert!(summary.contains(heading), "{summary}");
        assert!(
            summary.contains("the base policy holds a value of rawSync that napl refuses"),
            "{name}: {summary}"
        );
        let body: Value = serde_json::from_str(printed.lines().next().unwrap()).unwrap();
        let warnings = if name == "drift.sh" {
            &body["policy"]["warnings"]
        } else {
            &body["warnings"]
        };
        assert_eq!(warnings[0]["code"], "policy-value-refused", "{body}");
        assert_eq!(warnings[0]["field"], "rawSync", "{body}");
    }

    write(&ws.join(".napl/policy.json"), "{\"v\":1}\n");
    let repaired = commit_all(&checkout, "repaired");
    write(&ws.join("README.md"), "more notes\n");
    let next = commit_all(&checkout, "after the repair");
    for name in ["intent-diff.sh", "drift.sh"] {
        let (printed, summary) = script(&checkout, &temp, name, &repaired, &next);
        assert!(!summary.contains("refuses"), "{name}: {summary}");
        assert!(!printed.contains("warnings"), "{name}: {printed}");
    }
}

fn fsck(ws: &Path) -> (i32, Value) {
    let output = run(ws, NAPL, &["fsck"], &[], "");
    (
        output.status.code().unwrap(),
        serde_json::from_slice(&output.stdout).unwrap(),
    )
}

#[test]
fn l2_fsck_reports_an_object_an_adoption_record_names_and_the_store_lost() {
    let dir = scratch("leftovers-adopted");
    let root = dir.root.join("ws");
    std::fs::create_dir_all(&root).unwrap();
    let ws = workspace(&root, ".");
    write(&ws.join(PROMPT), &PRICING.replace("10000 cents", "1 cent"));
    commit_all(&ws, "merged by hand");
    let mut screen = Vec::new();
    let done = napl::review::adopt(&ws, "ann", &mut Cursor::new("y\n"), &mut screen).unwrap();
    let body: Value = serde_json::from_slice(&done.stdout).unwrap();
    assert_eq!(body["outcome"], "adopted", "{body}");

    let (code, intact) = fsck(&ws);
    assert_eq!((code, &intact["findings"]), (0, &json!([])), "{intact}");

    let record = body["record"].as_str().unwrap();
    let lost = "0".repeat(64);
    let held = read(&ws.join(record));
    write(&ws.join(record), &format!("{held}{lost}\n"));
    let (code, damaged) = fsck(&ws);
    assert_eq!(code, 25, "{damaged}");
    assert_eq!(
        damaged["findings"],
        json!([{"from": record, "kind": "missing-object", "missing": lost}])
    );
}

#[test]
fn fsck_reports_an_object_the_policy_record_names_and_the_store_lost() {
    let dir = scratch("leftovers-policy");
    let root = dir.root.join("ws");
    std::fs::create_dir_all(&root).unwrap();
    let ws = workspace(&root, ".");
    let lost = "0".repeat(64);
    write(&ws.join(".napl/store/policy"), &format!("absent\n{lost}\n"));
    let (code, damaged) = fsck(&ws);
    assert_eq!(code, 25, "{damaged}");
    assert_eq!(
        damaged["findings"],
        json!([{"from": ".napl/store/policy", "kind": "missing-object", "missing": lost}])
    );
}

#[test]
fn l3_the_commit_gate_sets_aside_the_running_turn_of_each_named_session() {
    let dir = scratch("leftovers-turn");
    let root = dir.root.join("ws");
    std::fs::create_dir_all(&root).unwrap();
    let ws = workspace(&root, ".");
    let hook = |session: &str, event: &str, prompt: &str| {
        let payload = json!({"session_id": session, "cwd": ws, "prompt": prompt});
        let output = run(
            &ws,
            NAPL,
            &["hook", "claude-code", event],
            &[],
            &payload.to_string(),
        );
        assert!(output.status.success());
    };
    hook("s1", "prompt", "Offer gift wrapping");
    hook("s1", "stop", "");
    hook("s1", "stop", "");
    hook("s1", "prompt", "Commit the work");
    hook("s2", "prompt", "Commit it too");
    git(&ws, &["status", "--porcelain"]);

    let output = run(
        &ws,
        NAPL,
        &["precommit"],
        &[("CLAUDE_CODE_SESSION_ID", "s1"), ("CODEX_THREAD_ID", "s2")],
        "",
    );
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["outcome"], "prompts-undispositioned", "{body}");
    let detail = body["detail"].as_str().unwrap();
    assert!(detail.starts_with("1 prompt(s)"), "{body}");
}
