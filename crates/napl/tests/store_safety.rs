//! The store under a crash, a concurrent writer and an old defect: nothing a
//! writer, a person or recovery still needs is swept, moved or overwritten.

mod common;

use common::{
    commit_ok, head, napl, napl_json, napl_source, read, rust_candidate, scratch, write, Scratch,
};
use serde_json::json;
use std::path::{Path, PathBuf};

const BASE_LIB: &str = "pub fn greet() -> &'static str { \"hi\" }\n";

fn one_module(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let workspace = scratch.root.join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    napl_source(&workspace, "base", &[], "Expose a greeting.");
    (scratch, workspace)
}

fn committed(label: &str) -> (Scratch, PathBuf, serde_json::Value) {
    let (scratch, ws) = one_module(label);
    let candidate = rust_candidate(&scratch, "base", "base", BASE_LIB);
    let payload = commit_ok(&scratch, &ws, "base", "base", &candidate);
    (scratch, ws, payload)
}

fn loose_path(ws: &Path, name: &str) -> PathBuf {
    ws.join(".napl/store/objects")
        .join(&name[..2])
        .join(&name[2..])
}

fn notes_of(ws: &Path, transition: &str) -> Vec<String> {
    let mut notes: Vec<String> = napl_json(ws, &["show", transition])["notes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|note| note["note"].as_str().unwrap().to_string())
        .collect();
    notes.sort();
    notes
}

fn add_note(ws: &Path, transition: &str, note: &str) -> String {
    napl_json(ws, &["notes", "add", "--to", transition, "--note", note])["note"]
        .as_str()
        .unwrap()
        .to_string()
}

fn spawn(ws: &Path, args: &[&str]) -> std::process::Child {
    std::process::Command::new(env!("CARGO_BIN_EXE_napl"))
        .arg("--workspace")
        .arg(ws)
        .args(args)
        .current_dir(ws)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

fn finished(child: std::process::Child) -> (bool, String) {
    let output = child.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    (output.status.success(), said)
}

#[test]
fn gc_apply_between_a_crash_and_recover_keeps_what_recovery_installs() {
    let (scratch, ws) = one_module("gc-before-recover");
    let entry = ws.join("crates/base/src/lib.rs");
    std::fs::create_dir_all(&entry).unwrap();

    let candidate = rust_candidate(&scratch, "base", "base", BASE_LIB);
    let crashed = common::commit(&scratch, &ws, "base", "base", &candidate);
    assert_ne!(
        crashed.exit_code, 0,
        "the install could not write the entry file"
    );
    let snapshot = head(&ws).expect("the pointer had already moved");

    napl_json(&ws, &["gc", "--apply"]);
    std::fs::remove_dir(&entry).unwrap();

    let recovered = napl_json(&ws, &["recover"]);
    assert_eq!(recovered["applied"], json!([snapshot]));
    assert_eq!(read(&entry), "pub mod api;\n");
    assert_eq!(read(&ws.join("crates/base/src/api.rs")), BASE_LIB);
    assert_eq!(napl_json(&ws, &["fsck"])["healthy"], json!(true));
}

#[test]
fn concurrent_note_writers_drop_no_note() {
    let (_scratch, ws, payload) = committed("concurrent-notes");
    let transition = payload["transition"].as_str().unwrap().to_string();
    let texts: Vec<String> = (0..16).map(|writer| format!("note {writer:02}")).collect();

    let writers: Vec<std::process::Child> = texts
        .iter()
        .map(|text| spawn(&ws, &["notes", "add", "--to", &transition, "--note", text]))
        .collect();
    for writer in writers {
        let (success, said) = finished(writer);
        assert!(success, "{said}");
    }

    assert_eq!(notes_of(&ws, &transition), texts);
    assert_eq!(napl_json(&ws, &["fsck"])["healthy"], json!(true));
}

#[test]
fn concurrent_commits_lose_no_published_object_to_each_others_repack() {
    let scratch = scratch("concurrent-commits");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let modules: Vec<String> = (0..8).map(|index| format!("unit_{index}")).collect();
    let mut records: Vec<String> = Vec::new();
    for module in &modules {
        napl_source(&ws, module, &[], &format!("Expose the number of {module}."));
        let candidate = rust_candidate(
            &scratch,
            module,
            module,
            &format!("pub fn {module}() {{}}\n"),
        );
        let staged = napl_json(
            &ws,
            &[
                "add",
                &common::display(&candidate),
                "--module",
                module,
                "--no-verify",
            ],
        );
        records.push(staged["record"].as_str().unwrap().to_string());
    }

    let committers: Vec<std::process::Child> = records
        .iter()
        .map(|record| spawn(&ws, &["commit", "--staged", record]))
        .collect();
    for committer in committers {
        let (success, said) = finished(committer);
        assert!(success, "{said}");
    }

    assert_eq!(
        napl_json(&ws, &["log"])["entries"]
            .as_array()
            .unwrap()
            .len(),
        modules.len()
    );
    assert_eq!(napl_json(&ws, &["fsck"])["healthy"], json!(true));
}

#[test]
fn a_sweep_and_a_repack_stand_off_while_a_publication_is_in_flight() {
    let (_scratch, ws, _) = committed("publication-in-flight");
    let store = napl::disk::open(&ws);
    let lock = ws.join(".napl/store/locks/publish.lock");
    write(
        &lock,
        &format!(
            "{{\"host\":\"\",\"pid\":{},\"purpose\":\"publish\",\"startTime\":0,\"token\":\"planted\"}}\n",
            std::process::id()
        ),
    );
    let unnamed = napl_store::store_io::publish_object(
        &store.root,
        napl_store::store_hash::ObjectKind::Blob,
        b"published, not yet named by any head\n",
        "publisher",
    )
    .unwrap();

    let skipped = napl::porcelain::repack_if_loose(&store).unwrap();
    assert!(matches!(
        skipped,
        napl::porcelain::RepackAttempt::Skipped("lock-contended")
    ));
    assert!(loose_path(&ws, &unnamed).is_file());

    std::thread::scope(|scope| {
        let sweeper = scope.spawn(|| napl(&ws, &["gc", "--apply"]));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            loose_path(&ws, &unnamed).is_file(),
            "the sweep waits for the publication"
        );
        std::fs::remove_file(&lock).unwrap();
        assert_eq!(sweeper.join().unwrap().exit_code, 0);
    });
    assert!(
        !loose_path(&ws, &unnamed).is_file(),
        "and then sweeps what nothing named"
    );
}

#[test]
fn restore_never_moves_or_writes_through_a_file_no_module_owns() {
    let (scratch, ws) = one_module("restore-unowned");
    let candidate = rust_candidate(&scratch, "base", "base", BASE_LIB);
    write(&candidate.join("crates/base/src/empty.rs"), "");
    commit_ok(&scratch, &ws, "base", "base", &candidate);
    let api = ws.join("crates/base/src/api.rs");
    let empty = ws.join("crates/base/src/empty.rs");

    let keep = ws.join("crates/base/.keep");
    let scratch_file = ws.join("crates/base/src/scratch.rs");
    let copy = ws.join("crates/base/backup/api.rs");
    write(&keep, "");
    write(&scratch_file, "");
    write(&copy, BASE_LIB);
    std::fs::remove_file(&api).unwrap();
    std::fs::remove_file(&empty).unwrap();

    let applied = napl_json(&ws, &["restore", "rust", "--apply"]);
    assert_eq!(applied["outcome"], json!("applied"));
    assert!(applied["steps"]
        .as_array()
        .unwrap()
        .iter()
        .all(|step| step["op"] == json!("write")));
    assert_eq!(read(&api), BASE_LIB);
    assert_eq!(read(&empty), "");
    assert!(keep.is_file() && scratch_file.is_file() && copy.is_file());

    write(&api, "pub fn edited() {}\n");
    let alias = ws.join("kept-edit.rs");
    std::fs::hard_link(&api, &alias).unwrap();
    napl_json(&ws, &["restore", "rust", "--apply"]);
    assert_eq!(read(&api), BASE_LIB);
    assert_eq!(
        read(&alias),
        "pub fn edited() {}\n",
        "the other name keeps its bytes"
    );

    let mine = ws.join("mine.txt");
    write(&mine, "mine\n");
    std::fs::remove_file(&api).unwrap();
    std::os::unix::fs::symlink(&mine, &api).unwrap();
    let blocked = napl_json(&ws, &["restore", "rust", "--apply"]);
    assert_eq!(blocked["outcome"], json!("blocked"));
    assert_eq!(blocked["path"], json!("crates/base/src/api.rs"));
    assert_eq!(read(&mine), "mine\n");
    assert!(std::fs::symlink_metadata(&api)
        .unwrap()
        .file_type()
        .is_symlink());
}

#[test]
fn notes_lost_by_the_old_defect_are_reported_with_the_repair_gc_apply_performs() {
    let (scratch, ws, first) = committed("lost-notes");
    let first = first["transition"].as_str().unwrap().to_string();
    napl_source(&ws, "other", &[], "Another module.");
    let other = rust_candidate(&scratch, "other", "other", "pub fn other() {}\n");
    let second = commit_ok(&scratch, &ws, "other", "other", &other);
    let second = second["transition"].as_str().unwrap().to_string();
    add_note(&ws, &first, "kept");
    let lost = add_note(&ws, &first, "lost");
    let only = add_note(&ws, &second, "the only one, lost");
    std::fs::remove_file(loose_path(&ws, &lost)).unwrap();
    std::fs::remove_file(loose_path(&ws, &only)).unwrap();

    let index = |transition: &str| {
        ws.join(".napl/store/notes")
            .join(format!("{transition}.json"))
    };
    let report = napl(&ws, &["fsck"]);
    assert_eq!(report.exit_code, 25);
    let report: serde_json::Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(report["findings"].as_array().unwrap().len(), 2);
    let repairs = report["repairs"].as_array().unwrap();
    assert_eq!(repairs.len(), 2);
    for repair in repairs {
        assert_eq!(repair["command"], json!("napl gc --apply"));
    }
    assert!(repairs
        .iter()
        .any(|repair| repair["dropped"] == json!([lost])));
    assert!(repairs
        .iter()
        .any(|repair| repair["dropped"] == json!([only])));

    let before_head = head(&ws);
    let before_api = read(&ws.join("crates/base/src/api.rs"));
    let planned = napl_json(&ws, &["gc"]);
    assert_eq!(planned["noteRepairs"].as_array().unwrap().len(), 2);
    assert!(index(&second).is_file(), "the dry run changes nothing");

    let applied = napl_json(&ws, &["gc", "--apply"]);
    assert_eq!(applied["noteRepairs"].as_array().unwrap().len(), 2);
    let healthy = napl_json(&ws, &["fsck"]);
    assert_eq!(healthy["healthy"], json!(true));
    assert!(healthy.get("repairs").is_none());
    assert_eq!(notes_of(&ws, &first), ["kept"]);
    assert!(!index(&second).exists());
    assert_eq!(head(&ws), before_head);
    assert_eq!(read(&ws.join("crates/base/src/api.rs")), before_api);
    assert!(napl_json(&ws, &["gc", "--apply"])
        .get("noteRepairs")
        .is_none());
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(files_under(&path));
        } else {
            out.push(path);
        }
    }
    out
}

fn bring_objects(from: &Path, to: &Path) {
    let source = from.join(".napl/store/objects");
    for path in files_under(&source) {
        let target = to
            .join(".napl/store/objects")
            .join(path.strip_prefix(&source).unwrap());
        if !target.exists() {
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::copy(&path, &target).unwrap();
        }
    }
}

fn copy_of(from: &Path, to: &Path) {
    for path in files_under(from) {
        let target = to.join(path.strip_prefix(from).unwrap());
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::copy(&path, &target).unwrap();
    }
}

fn commit_named(scratch: &Scratch, ws: &Path, module: &str) -> serde_json::Value {
    napl_source(ws, module, &[], "Another module.");
    let lib = format!("pub fn {module}() {{}}\n");
    let candidate = rust_candidate(scratch, module, module, &lib);
    commit_ok(scratch, ws, module, module, &candidate)
}

fn brought(label: &str, packed: bool) -> (Scratch, PathBuf, String) {
    let (scratch, ws, _) = committed(label);
    let theirs = scratch.root.join("theirs");
    copy_of(&ws, &theirs);
    let store = napl::disk::open(&theirs);
    let held = (!packed).then(|| napl::disk::take_lock(&store, napl::disk::OBJECTS_LOCK).unwrap());
    commit_named(&scratch, &theirs, "gamma");
    if let Some(held) = held {
        napl::disk::release_lock(held).unwrap();
    }
    let tip = head(&theirs).unwrap();
    bring_objects(&theirs, &ws);
    (scratch, ws, tip)
}

fn holds(ws: &Path, name: &str) -> bool {
    napl(ws, &["show", name]).exit_code == 0
}

#[test]
fn a_branch_git_brought_in_survives_the_repack_and_the_sweep_until_dropped() {
    for packed in [false, true] {
        let (scratch, ws, tip) = brought(&format!("brought-{packed}"), packed);

        commit_named(&scratch, &ws, "beta");
        assert!(holds(&ws, &tip), "packed={packed}: the repack kept it");

        let swept = napl_json(&ws, &["gc", "--apply"]);
        assert_eq!(swept["unmergedTips"], json!([tip]), "{swept}");
        assert_eq!(swept["unmergedTipsKept"], json!(true));
        assert!(holds(&ws, &tip), "packed={packed}: the sweep kept it");
        assert_eq!(napl_json(&ws, &["fsck"])["healthy"], json!(true));

        let dropping = napl_json(&ws, &["gc", "--drop-tips"]);
        assert!(dropping["swept"].as_array().unwrap().contains(&json!(tip)));

        let merged = napl_json(&ws, &["merge", "--repair-head", "--theirs", &tip]);
        assert_eq!(merged["result"], json!("merged"), "{merged}");
        assert!(napl_json(&ws, &["gc"]).get("unmergedTips").is_none());
    }
}

#[test]
fn the_hosted_head_a_sync_recorded_is_a_root_even_when_tips_are_dropped() {
    let (scratch, ws, tip) = brought("tracked", false);
    write(
        &ws.join(".napl/sync-state.json"),
        &json!({"v": 1, "branch": "main", "local": head(&ws), "remote": tip, "relation": "behind"})
            .to_string(),
    );
    commit_named(&scratch, &ws, "beta");
    napl_json(&ws, &["gc", "--apply", "--drop-tips"]);
    assert!(holds(&ws, &tip));
    assert_eq!(napl_json(&ws, &["fsck"])["healthy"], json!(true));

    let tracked = napl_json(&ws, &["gc", "--drop-tips"]);
    assert!(!tracked["swept"].as_array().unwrap().contains(&json!(tip)));

    std::fs::remove_file(ws.join(".napl/sync-state.json")).unwrap();
    let untracked = napl_json(&ws, &["gc", "--drop-tips"]);
    assert!(
        untracked["swept"].as_array().unwrap().contains(&json!(tip)),
        "nothing tracks it any more: {untracked}"
    );
}

#[test]
fn the_locks_a_dead_writer_left_are_stolen_and_its_marker_is_rolled_forward() {
    let (scratch, ws) = one_module("dead-locks");
    let entry = ws.join("crates/base/src/lib.rs");
    std::fs::create_dir_all(&entry).unwrap();
    let candidate = rust_candidate(&scratch, "base", "base", BASE_LIB);
    assert_ne!(
        common::commit(&scratch, &ws, "base", "base", &candidate).exit_code,
        0
    );
    let crashed = head(&ws).expect("the pointer had already moved");
    std::fs::remove_dir(&entry).unwrap();

    let mut gone = std::process::Command::new("true").spawn().unwrap();
    gone.wait().unwrap();
    for name in [
        "pointer".to_string(),
        "HEAD".to_string(),
        "publish".to_string(),
        napl::commit::lock_key("rust", "gamma"),
    ] {
        write(
            &ws.join(format!(".napl/store/locks/{name}.lock")),
            &format!(
                "{{\"host\":\"\",\"pid\":{},\"purpose\":\"{name}\",\"startTime\":0,\"token\":\"dead\"}}\n",
                gone.id()
            ),
        );
    }
    commit_named(&scratch, &ws, "gamma");
    assert_ne!(head(&ws), Some(crashed));
    assert_eq!(
        read(&entry),
        "pub mod api;\n",
        "the marker was rolled forward"
    );
    assert_eq!(napl_json(&ws, &["fsck"])["healthy"], json!(true));
}

#[test]
fn a_dead_janitor_lock_does_not_wedge_the_next_commit() {
    let (scratch, ws) = one_module("dead-janitor");
    let mut gone = std::process::Command::new(env!("CARGO_BIN_EXE_napl"))
        .arg("--help")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = u64::from(gone.id());
    gone.wait().unwrap();
    for name in ["publish", "janitor"] {
        let record = napl_store::store_txn_core::LockFile {
            host: String::new(),
            pid,
            purpose: name.to_string(),
            start_time: 0,
            token: format!("{name}-{pid}"),
        };
        let path = ws.join(format!(".napl/store/locks/{name}.lock"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, napl_store::store_txn_core::canonical_lock(&record)).unwrap();
    }
    commit_named(&scratch, &ws, "other");
    assert!(!ws.join(".napl/store/locks/janitor.lock").exists());
}
