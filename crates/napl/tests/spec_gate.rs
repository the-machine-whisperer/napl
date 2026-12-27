//! The commit gate and `napl ci spec-sync` over hand-edited specs, staged
//! policy, the running turn's own prompt and an unusable event store, each
//! through a real `git commit` with the installed hook.

#![cfg(unix)]

mod common;
#[path = "common/repo.rs"]
mod repo;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{data_home, local_area, napl, read, scratch, write, Scratch};
use napl::review::conduct;
use repo::{ci, git, land, propose, spec_head, workspace, NAPL, PROMPT};
use serde_json::{json, Value};

const RATES: &str = "crates/rates/rates.napl";
const TILL: &str = "crates/till/till.napl";
const SPEC_SYNC: [&str; 4] = ["spec-sync", "--base", "", "--base-policy-absent"];

fn repository(label: &str) -> (Scratch, PathBuf) {
    let dir = scratch(label);
    let root = dir.root.join("ws");
    std::fs::create_dir_all(&root).unwrap();
    let ws = workspace(&root, ".");
    let installed = napl(&ws, &["init", "--git-hooks"]);
    assert_eq!(installed.exit_code, 0);
    (dir, ws)
}

fn hooked(ws: &Path, args: &[&str], envs: &[(&str, &str)]) -> (bool, String) {
    let bin = Path::new(NAPL).parent().unwrap().display().to_string();
    let home = data_home();
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(ws)
        .env("PATH", format!("{bin}:/usr/bin:/bin"))
        .env("XDG_DATA_HOME", &home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.org")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.org")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("GIT_INDEX_FILE");
    for (name, value) in envs {
        command.env(name, value);
    }
    let output = command.output().unwrap();
    (
        output.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
    )
}

fn commit(ws: &Path, envs: &[(&str, &str)]) -> (bool, String) {
    git(ws, &["add", "-A"]);
    hooked(ws, &["commit", "--quiet", "--allow-empty", "-m", "c"], envs)
}

fn edit(ws: &Path, path: &str, from: &str, to: &str) {
    let text = read(&ws.join(path));
    assert!(text.contains(from), "{path} holds no {from:?}");
    write(&ws.join(path), &text.replace(from, to));
}

fn spec_sync(ws: &Path, base: &str) -> (i32, Vec<(String, String, Value)>) {
    let mut args = SPEC_SYNC;
    args[2] = base;
    let (code, body) = ci(ws, &args, "");
    let findings = body["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|finding| {
            (
                finding["code"].as_str().unwrap().to_string(),
                finding["level"].as_str().unwrap().to_string(),
                finding["module"].clone(),
            )
        })
        .collect();
    (code, findings)
}

fn flagged(findings: &[(String, String, Value)], code: &str) -> Vec<String> {
    findings
        .iter()
        .filter(|(found, _, _)| found == code)
        .filter_map(|(_, _, module)| module.as_str().map(str::to_string))
        .collect()
}

fn draft_text(ws: &Path, id: &str) -> String {
    let draft = local_area(ws).join("proposals").join(format!("{id}.json"));
    let draft: Value = serde_json::from_str(&read(&draft)).unwrap();
    draft["result"]["text"].as_str().unwrap().to_string()
}

#[test]
fn a_hand_edited_spec_of_any_kind_is_refused_at_commit_and_fails_ci() {
    let (_dir, ws) = repository("spec-gate-hand-edit");
    write(
        &ws.join(RATES),
        "---\nmodule: rates\ndeps: []\nroots: [rates]\ntargets: [rust]\n---\n# Rates\n\nRates are in cents.\n",
    );
    write(&ws.join("crates/rates/src/api.rs"), "pub fn rate() {}\n");
    land(&ws, "rates");
    write(
        &ws.join(TILL),
        "---\nmodule: till\nkind: anchored\ncovers: [src/till.py]\n---\n# Till\n\nTotals include tax.\n",
    );
    write(&ws.join("src/till.py"), "def total():\n    return 0\n");
    land(&ws, "till");
    let (ok, log) = commit(&ws, &[]);
    assert!(ok, "landed modules commit: {log}");
    let base = spec_head(&ws);

    edit(&ws, PROMPT, "10000 cents", "5000 cents");
    edit(&ws, RATES, "in cents", "in pence");
    edit(&ws, TILL, "include tax", "exclude tax");
    let (ok, log) = commit(&ws, &[]);
    assert!(!ok, "{log}");
    assert!(log.contains(r#""outcome":"spec-unexplained""#), "{log}");
    assert!(log.contains("fromWorkingTree: true"), "{log}");
    for path in [PROMPT, RATES, TILL] {
        assert!(log.contains(path), "{path}: {log}");
    }

    let (ok, log) = hooked(
        &ws,
        &["commit", "--quiet", "--no-verify", "-m", "hand"],
        &[],
    );
    assert!(ok, "{log}");
    let (code, findings) = spec_sync(&ws, &base);
    assert_eq!(code, 1, "{findings:?}");
    assert_eq!(
        flagged(&findings, "spec-unexplained"),
        ["pricing", "rates", "till"]
    );
    let local = napl(&ws, &["spec-sync", "--base-policy-absent"]);
    assert_eq!(local.exit_code, 1, "the local half says the same");
}

#[test]
fn a_new_module_is_reported_and_a_proposal_or_landing_explains_an_edit() {
    let (_dir, ws) = repository("spec-gate-explained");
    let base = spec_head(&ws);
    write(
        &ws.join("crates/gifts/gifts.napl"),
        "---\nmodule: gifts\nkind: spec\n---\n# Gifts\n\nGifts are wrapped.\n",
    );
    let (ok, log) = commit(&ws, &[]);
    assert!(ok, "a module never recorded does not block: {log}");
    assert!(log.contains(r#""code":"spec-new""#), "{log}");
    let (code, findings) = spec_sync(&ws, &base);
    assert_eq!(code, 1, "a new spec blocks the pull request: {findings:?}");
    assert_eq!(flagged(&findings, "spec-new"), ["gifts"]);

    let id = propose(&ws, "shipping", "Gift wrap is free.");
    let (ok, log) = commit(&ws, &[]);
    assert!(ok, "a waiting proposal blocks nothing: {log}");
    write(&ws.join(PROMPT), &draft_text(&ws, &id));
    let (ok, log) = commit(&ws, &[]);
    assert!(ok, "the text a proposal holds commits: {log}");
    let (_, findings) = spec_sync(&ws, &base);
    assert_eq!(
        flagged(&findings, "spec-unexplained"),
        ["pricing"],
        "CI cannot see a private draft"
    );
    assert_eq!(napl(&ws, &["proposal", "share", &id]).exit_code, 0);
    let (ok, log) = commit(&ws, &[]);
    assert!(ok, "{log}");
    let (_, findings) = spec_sync(&ws, &base);
    assert_eq!(flagged(&findings, "spec-unexplained"), Vec::<String>::new());

    edit(&ws, PROMPT, "30 days", "3 days");
    let (ok, log) = commit(&ws, &[]);
    assert!(!ok, "an edit beside the proposal's is unexplained: {log}");
    edit(&ws, PROMPT, "3 days", "30 days");

    edit(&ws, PROMPT, "weekdays", "weekends");
    land(&ws, "pricing");
    git(&ws, &["add", PROMPT]);
    let (ok, log) = hooked(&ws, &["commit", "--quiet", "-m", "half"], &[]);
    assert!(!ok, "{log}");
    assert!(log.contains("run git add .napl"), "{log}");
    let (ok, log) = commit(&ws, &[]);
    assert!(ok, "a landing explains the edit: {log}");

    std::fs::remove_file(ws.join(PROMPT)).unwrap();
    let (ok, log) = commit(&ws, &[]);
    assert!(!ok, "{log}");
    assert!(log.contains("run napl remove pricing"), "{log}");
}

#[test]
fn the_gate_takes_its_policy_from_the_staged_file_never_from_an_unstaged_edit() {
    let (_dir, ws) = repository("spec-gate-policy");
    let base = spec_head(&ws);
    common::capture_prompt(&ws, "ship express orders");
    git(&ws, &["add", "-A"]);
    write(
        &ws.join(".napl/policy.json"),
        "{\"v\":1,\"commitGate\":\"off\"}\n",
    );
    let (ok, log) = hooked(
        &ws,
        &["commit", "--quiet", "--allow-empty", "-m", "unstaged"],
        &[],
    );
    assert!(!ok, "an unstaged edit does not switch the gate off: {log}");
    assert!(log.contains("prompts-undispositioned"), "{log}");

    let reviewed = conduct(&ws, "me", &mut std::io::Cursor::new("y\n"), &mut Vec::new()).unwrap();
    assert_eq!(
        reviewed["decisions"][0]["satisfied"],
        json!(true),
        "{reviewed}"
    );
    let (ok, log) = commit(&ws, &[]);
    assert!(ok, "the staged, approved policy switches it off: {log}");

    write(&ws.join(".napl/policy.json"), "{\"v\":1}\n");
    let (ok, log) = hooked(
        &ws,
        &["commit", "--quiet", "--allow-empty", "-m", "unstaged"],
        &[],
    );
    assert!(
        ok,
        "with nothing staged the committed policy governs: {log}"
    );

    git(&ws, &["checkout", "--", ".napl/policy.json"]);
    let (_, findings) = spec_sync(&ws, &base);
    assert!(
        flagged(&findings, "spec-unexplained").is_empty(),
        "{findings:?}"
    );
}

fn hook(ws: &Path, harness: &str, event: &str, payload: Value) -> Value {
    let mut child = Command::new(NAPL)
        .args(["hook", harness, event])
        .current_dir(ws)
        .env("XDG_DATA_HOME", data_home())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut body = payload;
    body["cwd"] = json!(ws);
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    serde_json::from_slice(&output.stdout).unwrap_or(Value::Null)
}

fn prompted(ws: &Path, harness: &str, session: &str, turn: &str) -> String {
    let reply = hook(
        ws,
        harness,
        "prompt",
        json!({"session_id": session, "prompt_id": turn, "turn_id": turn, "prompt": "change it and commit"}),
    );
    common::injected_event_id(
        reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap(),
    )
}

#[test]
fn the_running_turn_commits_past_its_own_prompt_and_older_prompts_still_count() {
    let (_dir, ws) = repository("spec-gate-turn");
    let base = spec_head(&ws);
    let claude: &[(&str, &str)] = &[("CLAUDE_CODE_SESSION_ID", "s1")];
    let own = prompted(&ws, "claude-code", "s1", "t1");

    let (ok, log) = commit(&ws, &[]);
    assert!(!ok, "a commit from outside the session counts it: {log}");
    let (ok, log) = commit(&ws, claude);
    assert!(ok, "the running turn commits: {log}");

    let stopped = hook(
        &ws,
        "claude-code",
        "stop",
        json!({"session_id": "s1", "prompt_id": "t1"}),
    );
    assert!(
        stopped.to_string().contains(&own),
        "it stays open for Stop: {stopped}"
    );
    let (ok, log) = commit(&ws, claude);
    assert!(ok, "a blocked stop leaves the turn running: {log}");
    hook(
        &ws,
        "claude-code",
        "stop",
        json!({"session_id": "s1", "prompt_id": "t1", "stop_hook_active": true}),
    );
    let (ok, log) = commit(&ws, claude);
    assert!(!ok, "the turn is over: {log}");

    let later = prompted(&ws, "claude-code", "s1", "t2");
    let (ok, log) = commit(&ws, claude);
    assert!(!ok, "{log}");
    assert!(log.contains(&own) && !log.contains(&later), "{log}");

    napl::event_store::links::dispose(&ws, &[own], "transient", None, None).unwrap();
    let (ok, log) = commit(&ws, claude);
    assert!(ok, "{log}");
    let thread = prompted(&ws, "codex", "c1", "u1");
    let (ok, log) = commit(&ws, claude);
    assert!(
        !ok && log.contains(&thread),
        "another session counts: {log}"
    );
    let (ok, log) = commit(
        &ws,
        &[("CLAUDE_CODE_SESSION_ID", "s1"), ("CODEX_THREAD_ID", "c1")],
    );
    assert!(ok, "{log}");
    let (code, findings) = spec_sync(&ws, &base);
    assert_eq!(code, 0, "{findings:?}");
}

#[test]
fn an_unusable_event_store_refuses_the_commit_and_fails_doctor() {
    let (dir, ws) = repository("spec-gate-store");
    let base = spec_head(&ws);
    let blocked = dir.root.join("blocked");
    write(&blocked, "a file where the data home should be\n");
    let blocked = blocked.display().to_string();
    let absent = dir.root.join("never/made/yet").display().to_string();

    let (ok, log) = commit(&ws, &[("XDG_DATA_HOME", &blocked)]);
    assert!(!ok, "{log}");
    assert!(log.contains(r#""outcome":"store-unusable""#), "{log}");
    let (ok, log) = commit(&ws, &[("XDG_DATA_HOME", &absent)]);
    assert!(ok, "a data directory that can be made is usable: {log}");

    let doctor = |home: &str| -> (bool, Value) {
        let output = Command::new(NAPL)
            .args(["doctor", "--json"])
            .current_dir(&ws)
            .env("XDG_DATA_HOME", home)
            .output()
            .unwrap();
        let body: Value = serde_json::from_slice(&output.stdout).unwrap();
        let events = body["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["id"] == "events")
            .unwrap()
            .clone();
        (output.status.success(), events)
    };
    let (healthy, events) = doctor(&blocked);
    assert!(!healthy, "{events}");
    assert_eq!(events["status"], "fail", "{events}");
    assert_ne!(doctor(&absent).1["status"], "fail");
    assert!(napl::event_store::usable::check(&ws).is_ok());

    let (code, findings) = spec_sync(&ws, &base);
    assert_eq!(code, 0, "CI keeps no event store: {findings:?}");
}

fn packed_as_delta(ws: &Path, spec: &str) -> bool {
    let id = git(ws, &["rev-parse", &format!(":{spec}")]);
    std::fs::read_dir(ws.join(".git/objects/pack"))
        .unwrap()
        .map(|pack| pack.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "idx"))
        .any(|index| {
            git(ws, &["verify-pack", "-v", index.to_str().unwrap()])
                .lines()
                .any(|line| line.starts_with(&id) && line.split_whitespace().count() == 7)
        })
}

#[test]
fn a_commit_passes_the_gate_after_git_gc_packed_the_objects_it_reads() {
    let (_dir, ws) = repository("spec-gate-packed");
    let rules: String = (0..40)
        .map(|number| format!("Rule number {number} holds for every cart.\n\n"))
        .collect();
    write(
        &ws.join(TILL),
        &format!("---\nmodule: till\nkind: spec\n---\n# Till\n\n{rules}Totals include tax.\n"),
    );
    land(&ws, "till");
    let (ok, log) = commit(&ws, &[]);
    assert!(ok, "{log}");
    edit(&ws, TILL, "\nTotals include tax.\n", "");
    land(&ws, "till");

    git(&ws, &["add", "-A"]);
    git(&ws, &["gc", "--quiet"]);
    let loose = git(&ws, &["count-objects"]);
    assert!(loose.starts_with("0 objects"), "{loose}");
    assert!(packed_as_delta(&ws, TILL), "the gate reads through a delta");
    let (ok, log) = commit(&ws, &[]);
    assert!(ok, "{log}");

    edit(&ws, TILL, "Rule number 7 ", "Rule number seven ");
    git(&ws, &["add", "-A"]);
    git(&ws, &["gc", "--quiet"]);
    let (ok, log) = commit(&ws, &[]);
    assert!(!ok && log.contains("spec-unexplained"), "{log}");
}

#[test]
fn a_hand_edit_the_gate_refuses_passes_after_napl_propose_from_the_working_tree() {
    let (_dir, ws) = repository("spec-gate-drafted");
    edit(&ws, PROMPT, "10000 cents", "5000 cents");
    let (ok, log) = commit(&ws, &[]);
    assert!(!ok, "{log}");
    assert!(log.contains(r#""outcome":"spec-unexplained""#), "{log}");
    assert!(log.contains("fromWorkingTree: true"), "{log}");

    let event = common::capture_prompt(&ws, "free shipping starts at 5000 now");
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "napl_propose", "arguments": {
        "promptEventIds": [event], "disposition": "amended", "module": "pricing", "fromWorkingTree": true,
    }}});
    let served = repo::run(&ws, NAPL, &["mcp"], &[], &format!("{call}\n"));
    let reply: Value = serde_json::from_slice(&served.stdout).unwrap();
    assert_eq!(
        reply["result"]["structuredContent"]["outcome"], "proposed",
        "{reply}"
    );

    let (ok, log) = commit(&ws, &[]);
    assert!(ok, "{log}");
}
