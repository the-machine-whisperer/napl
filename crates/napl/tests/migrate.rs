//! `napl migrate` and the contract-4 stores it converts, through the real
//! binary over the bytes a contract-4 napl wrote.

mod common;
#[path = "common/repo.rs"]
mod repo;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{data_home, read, scratch, write, Scratch};
use napl::disk;
use napl::objects::event_json;
use napl::store_view::ObjectSource as _;
use napl_store::store_hash::ObjectKind;
use repo::{approve_in, ci, commit_all, git, land as land_module, spec_head};
use serde_json::{json, Value};

const PIN: &str = ".napl/requires.json";

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn unhex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

/// Lay the contract-4 workspace down, or the branch cut from it with one more
/// contract-4 landing.
fn contract_4(ws: &Path, open_branch: bool) {
    let recorded: Value = serde_json::from_str(&read(
        &repository().join("fixtures/migrate/contract-4.json"),
    ))
    .unwrap();
    let mut files = recorded["base"].as_object().unwrap().clone();
    if open_branch {
        files.extend(recorded["openBranch"].as_object().unwrap().clone());
    }
    for (path, held) in files {
        let bytes = match held["text"].as_str() {
            Some(text) => text.as_bytes().to_vec(),
            None => unhex(held["hex"].as_str().unwrap()),
        };
        let full = ws.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, bytes).unwrap();
    }
}

fn workspace(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    contract_4(&ws, false);
    (scratch, ws)
}

fn run(ws: &Path, args: &[&str], stdin: &str) -> (i32, Vec<u8>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .args(args)
        .current_dir(ws)
        .env("XDG_DATA_HOME", data_home())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let _ = input.write_all(stdin.as_bytes());
    drop(input);
    let output = child.wait_with_output().unwrap();
    (output.status.code().unwrap(), output.stdout)
}

fn napl(ws: &Path, args: &[&str]) -> (i32, Value) {
    let (code, stdout) = run(ws, args, "");
    (code, serde_json::from_slice(&stdout).unwrap_or(Value::Null))
}

fn ok(ws: &Path, args: &[&str]) -> Value {
    let (code, value) = napl(ws, args);
    assert_eq!(code, 0, "napl {args:?}: {value}");
    value
}

fn files(root: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files(&path, out);
        } else {
            let bytes = std::fs::read(&path).unwrap();
            out.insert(path, bytes);
        }
    }
}

fn records(ws: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    files(&ws.join(".napl"), &mut out);
    out
}

fn head(ws: &Path) -> String {
    disk::open(ws).head().unwrap().unwrap()
}

/// What `napl status` says about each module, with the head, the pin and the
/// state names apart: migration writes the prompt path into each state.
fn standing(ws: &Path) -> Value {
    let mut status = ok(ws, &["status"]);
    for member in ["head", "pin", "contractVersion"] {
        status.as_object_mut().unwrap().remove(member);
    }
    for module in status["modules"].as_array_mut().into_iter().flatten() {
        module.as_object_mut().unwrap().remove("baseStateKey");
    }
    status
}

fn healthy(ws: &Path) {
    let report = ok(ws, &["fsck"]);
    assert_eq!(report["healthy"], true, "{report}");
}

fn land(ws: &Path, module: &str, body: &str) {
    write(&ws.join(format!("crates/{module}/src/api.rs")), body);
    ok(ws, &["add", "--module", module, "--no-verify"]);
    let report = ok(ws, &["commit"]);
    assert_eq!(report["installed"], 1, "{report}");
}

/// What git leaves after stopping on HEAD: every file of the other side that
/// this side does not have, and its version of the files named.
fn bring(from: &Path, to: &Path, theirs: &[&str]) {
    let mut held = BTreeMap::new();
    files(from, &mut held);
    for (path, bytes) in held {
        let relative = path.strip_prefix(from).unwrap();
        let target = to.join(relative);
        if !target.exists() || theirs.iter().any(|name| relative == Path::new(name)) {
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(target, bytes).unwrap();
        }
    }
}

#[test]
fn an_unmigrated_store_answers_every_read_and_refuses_every_write_until_it_is_migrated() {
    let (_scratch, ws) = workspace("behind");
    for pin in [None, Some("{\"contract\":4,\"napl\":\"^0.1.0\",\"v\":1}\n")] {
        if let Some(pin) = pin {
            write(&ws.join(PIN), pin);
        }
        let before = records(&ws);
        let status = ok(&ws, &["status"]);
        assert_eq!(status["pending"], json!([]));
        assert_eq!(status["pin"]["state"], "behind");
        assert_eq!(status["pin"]["fix"], "napl migrate");
        healthy(&ws);
        ok(&ws, &["log"]);
        ok(&ws, &["migrate", "--plan"]);
        for args in [
            vec!["add", "--module", "leaf", "--no-verify"],
            vec!["commit"],
            vec!["remove", "top"],
            vec!["gc", "--apply"],
            vec!["merge", "--repair-head"],
        ] {
            let (code, refused) = napl(&ws, &args);
            assert_eq!(code, 24, "{args:?}: {refused}");
            assert_eq!(refused["outcome"], "unsupported-version");
            assert!(refused["detail"].as_str().unwrap().contains("napl migrate"));
        }
        let call = |tool: &str, arguments: Value| {
            let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": arguments}});
            let open = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}});
            let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
            let (_, stdout) = run(&ws, &["mcp"], &format!("{open}\n{ready}\n{line}\n"));
            let last = String::from_utf8(stdout)
                .unwrap()
                .lines()
                .last()
                .unwrap()
                .to_string();
            serde_json::from_str::<Value>(&last).unwrap()["result"].clone()
        };
        assert_eq!(call("napl_state", json!({}))["isError"], false);
        let proposed = call(
            "napl_propose",
            json!({"promptEventIds": [], "disposition": "transient"}),
        );
        assert_eq!(proposed["isError"], true);
        assert_eq!(
            proposed["structuredContent"]["refusal"]["code"],
            "unsupported-version"
        );
        let event = json!({"session_id": "s", "prompt": "be kinder", "cwd": ws}).to_string();
        assert_eq!(run(&ws, &["hook", "claude-code", "prompt"], &event).0, 0);
        let gaps = ok(&ws, &["status"])["captureGaps"].clone();
        assert!(gaps
            .as_array()
            .is_some_and(|gaps| gaps.iter().any(|gap| gap["reason"] == "version-skew")));
        assert_eq!(records(&ws), before, "a refused write left a byte behind");
    }
}

#[test]
fn migrate_converts_a_store_without_moving_a_module_and_the_next_commit_lands_on_it() {
    let (_scratch, ws) = workspace("eager");
    write(
        &ws.join("crates/top/top.napl"),
        "---\nmodule: top\ndeps: [middle]\ntargets: [rust]\n---\nThe top changed.\n",
    );
    let (before, log, old) = (standing(&ws), ok(&ws, &["log"]), head(&ws));
    assert_eq!(before["pending"], json!(["top"]));
    let report = ok(&ws, &["migrate"]);
    assert_eq!(report["outcome"], "migrated");
    assert_eq!(report["migration"]["equivalences"], 2);
    assert_eq!(standing(&ws), before);
    assert_eq!(ok(&ws, &["log"])["entries"], log["entries"]);
    healthy(&ws);
    assert_eq!(
        serde_json::from_str::<Value>(&read(&ws.join(PIN))).unwrap()["contract"],
        5
    );
    let snapshot = ok(&ws, &["show", &head(&ws)])["body"].clone();
    assert_eq!(snapshot["contractVersion"], 5);
    assert_eq!(snapshot["parents"], json!([old]));
    let migration = ok(
        &ws,
        &["show", report["migration"]["object"].as_str().unwrap()],
    );
    assert_eq!(migration["kind"], "migration");
    assert_eq!(migration["body"]["base"], json!(old));

    let held = records(&ws);
    assert_eq!(ok(&ws, &["migrate"])["outcome"], "unchanged");
    assert_eq!(records(&ws), held, "a second run wrote something");

    write(
        &ws.join("crates/top/top.napl"),
        "---\nmodule: top\ndeps: [middle]\ntargets: [rust]\n---\nThe top asks the middle.\n",
    );
    assert_eq!(standing(&ws)["pending"], json!([]), "a reverted edit");
    let app = ok(&ws, &["status", "--module", "app"]);
    for sentence in app["plan"]["sentences"].as_array().unwrap() {
        assert_eq!(
            sentence["claims"].as_array().unwrap().len(),
            1,
            "{sentence}"
        );
    }
    assert_ne!(
        napl(&ws, &["add", "--module", "rules"]).0,
        0,
        "nothing to land"
    );

    let converted = head(&ws);
    land(&ws, "leaf", "pub fn leaf() -> u32 { 7 }\n");
    assert_eq!(standing(&ws)["pending"], json!([]));
    let landed = ok(&ws, &["show", &head(&ws)])["body"].clone();
    assert_eq!(landed["parents"], json!([converted]));
    healthy(&ws);
}

#[test]
fn a_raised_pin_lets_the_first_write_convert_the_branch_to_the_store_migrate_gives() {
    let (_scratch, eager) = workspace("eager-twin");
    let (_other, lazy) = workspace("lazy-twin");
    ok(&eager, &["migrate"]);
    write(&lazy.join(PIN), &read(&eager.join(PIN)));
    assert_eq!(ok(&lazy, &["status"])["pending"], json!([]));
    ok(&lazy, &["recover"]);
    assert_eq!(head(&lazy), head(&eager));
    for ws in [&eager, &lazy] {
        land(ws, "leaf", "pub fn leaf() -> u32 { 7 }\n");
    }
    assert_eq!(head(&lazy), head(&eager));
    healthy(&lazy);
}

#[test]
fn migrated_branches_merge_and_an_open_contract_4_branch_joins_a_migrated_one_from_either_side() {
    let scratch = scratch("branches");
    let made = |name: &str, open_branch: bool| {
        let ws = scratch.root.join(name);
        contract_4(&ws, open_branch);
        ws
    };
    let top = ["crates/top/top.napl", "crates/top/src/api.rs"];
    let leaf = ["crates/leaf/src/api.rs"];
    let main = made("main", false);
    ok(&main, &["migrate"]);
    land(&main, "leaf", "pub fn leaf() -> u32 { 7 }\n");
    let open = made("open", true);
    let both = made("both", true);
    ok(&both, &["migrate"]);
    for (label, branch) in [("open", &open), ("both", &both)] {
        for (side, ours, theirs, taken) in [
            ("into-main", &main, branch, &top[..]),
            ("into-branch", branch, &main, &leaf[..]),
        ] {
            let joined = scratch.root.join(format!("{label}-{side}"));
            bring(ours, &joined, &[]);
            bring(theirs, &joined, taken);
            let result = ok(
                &joined,
                &["merge", "--repair-head", "--theirs", &head(theirs)],
            );
            assert_eq!(result["result"], "merged", "{label} {side}");
            let snapshot = ok(&joined, &["show", &head(&joined)])["body"].clone();
            assert_eq!(snapshot["parents"].as_array().unwrap().len(), 2);
            assert_eq!(standing(&joined)["pending"], json!([]), "{label} {side}");
            healthy(&joined);
            assert_eq!(
                ok(&joined, &["log"])["entries"].as_array().unwrap().len(),
                8
            );
        }
    }
    land(&main, "middle", "pub fn middle() -> u32 { 9 }\n");
    healthy(&main);
}

/// The prompt path each committed state records, by module.
fn placed(ws: &Path) -> BTreeMap<String, Value> {
    let store = disk::open(ws);
    let states = napl::objects::snapshot_states(&store, &head(ws)).unwrap();
    states
        .into_iter()
        .map(|((_, module), state)| {
            let body = ok(ws, &["show", &state])["body"].clone();
            (module, body["promptPath"].clone())
        })
        .collect()
}

#[test]
fn every_state_records_its_prompt_path_after_migration_and_after_a_landing() {
    let (_scratch, ws) = workspace("placed");
    ok(&ws, &["migrate"]);
    let expected = json!({
        "app": "app.napl",
        "leaf": "crates/leaf/leaf.napl",
        "middle": "crates/middle/middle.napl",
        "rules": "rules.napl",
        "top": "crates/top/top.napl",
    });
    assert_eq!(json!(placed(&ws)), expected);
    land(&ws, "leaf", "pub fn leaf() -> u32 { 7 }\n");
    write(
        &ws.join("glossary.napl"),
        "---\nmodule: glossary\nkind: spec\n---\n# Words\n\nA greeting is one sentence.\n",
    );
    land_module(&ws, "glossary");
    let landed = placed(&ws);
    assert_eq!(landed["leaf"], "crates/leaf/leaf.napl");
    assert_eq!(landed["glossary"], "glossary.napl");
    assert_eq!(standing(&ws)["pending"], json!([]));
    healthy(&ws);
}

#[cfg(unix)]
#[test]
fn two_migrated_branches_git_merges_repair_the_head_and_pass_fsck_and_spec_sync() {
    let (_scratch, ws) = workspace("git-branches");
    ok(&ws, &["migrate"]);
    write(
        &ws.join("glossary.napl"),
        "---\nmodule: glossary\nkind: spec\n---\n# Words\n\nA greeting is one sentence.\n",
    );
    git(&ws, &["init", "--quiet", "-b", "main"]);
    land_module(&ws, "glossary");
    commit_all(&ws, "migrated base");

    git(&ws, &["switch", "--quiet", "-c", "feature"]);
    approve_in(&ws, "rules", "tone", "Every message names the reader.");
    commit_all(&ws, "feature");
    git(&ws, &["switch", "--quiet", "main"]);
    approve_in(&ws, "glossary", "words", "A farewell is one sentence.");
    commit_all(&ws, "main");
    let base = spec_head(&ws);

    git(&ws, &["switch", "--quiet", "feature"]);
    let merged = repo::run(
        &ws,
        "git",
        &["merge", "--no-ff", "--no-commit", "main"],
        &[],
        "",
    );
    assert!(!merged.status.success(), "the spec head conflicts");
    assert_eq!(
        git(&ws, &["diff", "--name-only", "--diff-filter=U"]),
        ".napl/store/HEAD"
    );
    let theirs = git(&ws, &["show", "MERGE_HEAD:.napl/store/HEAD"]);
    assert_eq!(theirs, base);

    let repaired = ok(&ws, &["merge", "--repair-head", "--theirs", &theirs]);
    assert_eq!(repaired["result"], "merged", "{repaired}");
    commit_all(&ws, "merge main");
    healthy(&ws);
    let (code, checked) = ci(
        &ws,
        &["spec-sync", "--base", &base, "--base-policy-absent"],
        "",
    );
    assert_eq!(code, 0, "{checked}");
    assert_eq!(checked["findings"], json!([]), "{checked}");
    for (module, sentence) in [
        ("rules.napl", "Every message names the reader."),
        ("glossary.napl", "A farewell is one sentence."),
    ] {
        assert!(read(&ws.join(module)).contains(sentence), "{module}");
    }
}

#[test]
fn fsck_refuses_a_contract_4_transition_on_a_contract_5_parent() {
    let (_scratch, ws) = workspace("forged");
    ok(&ws, &["migrate"]);
    let store = disk::open(&ws);
    let publish = |kind: ObjectKind, value: &Value| {
        disk::publish(&store, kind, &napl::canon::canonical_bytes(value), "old").unwrap()
    };
    let parent = ok(&ws, &["show", &head(&ws)])["body"]["event"].clone();
    let transition = publish(
        ObjectKind::Transition,
        &json!({"contractVersion": 4, "module": "leaf", "target": "rust", "writeSet": []}),
    );
    let event = publish(
        ObjectKind::Event,
        &event_json(&transition, &[parent.as_str().unwrap().to_string()]),
    );
    let (code, report) = napl(&ws, &["fsck"]);
    assert_eq!(code, 25);
    let finding = &report["findings"][0];
    assert_eq!(finding["kind"], "contract-regression");
    assert_eq!(finding["event"], json!(event));
    assert_eq!(finding["parent"], parent);
}

#[test]
fn a_record_that_is_not_what_its_kind_says_is_never_published_and_fsck_names_a_planted_one() {
    let (_scratch, ws) = workspace("record");
    ok(&ws, &["migrate"]);
    let store = disk::open(&ws);
    let forged = napl::canon::canonical_bytes(&json!({"v": 1, "verdict": "fine"}));
    assert!(disk::publish(&store, ObjectKind::Verdict, &forged, "t").is_err());
    let planted =
        napl_store::store_io::publish_object(&store.root, ObjectKind::Verdict, &forged, "t")
            .unwrap();
    let (code, report) = napl(&ws, &["fsck"]);
    assert_eq!(code, 25);
    assert_eq!(report["findings"][0]["kind"], "invalid-record");
    assert_eq!(report["findings"][0]["object"], json!(planted));
}

#[test]
fn the_repositorys_own_store_reads_the_same_before_and_after_it_is_migrated() {
    let scratch = scratch("own-store");
    let ws = scratch.root.join("ws");
    let mut held = BTreeMap::new();
    files(&repository().join(".napl"), &mut held);
    files(&repository().join("crates"), &mut held);
    for (path, bytes) in held {
        let target = ws.join(path.strip_prefix(repository()).unwrap());
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(target, bytes).unwrap();
    }
    let (before, log) = (standing(&ws), ok(&ws, &["log"]));
    ok(&ws, &["migrate"]);
    assert_eq!(standing(&ws), before);
    assert_eq!(ok(&ws, &["log"])["entries"], log["entries"]);
    ok(&ws, &["gc", "--apply"]);
    healthy(&ws);
}

#[test]
fn a_new_workspace_is_pinned_to_contract_5_and_writes_it() {
    let scratch = scratch("fresh");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    ok(&ws, &["init"]);
    assert_eq!(
        serde_json::from_str::<Value>(&read(&ws.join(PIN))).unwrap()["contract"],
        5
    );
    common::napl_source(&ws, "leaf", &[], "The leaf.");
    land(&ws, "leaf", "pub fn leaf() -> u32 { 1 }\n");
    let first = head(&ws);
    land(&ws, "leaf", "pub fn leaf() -> u32 { 2 }\n");
    let second = ok(&ws, &["show", &head(&ws)])["body"].clone();
    assert_eq!(second["contractVersion"], 5);
    assert_eq!(second["parents"], json!([first]));
    assert_eq!(second["migrations"], Value::Null);
}
