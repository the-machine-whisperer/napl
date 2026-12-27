//! A move, a merge and a retry lose nothing: `napl mv` discards no edit and
//! overwrites no file, a merge and `status` say which paths have two owners, and
//! a retried commit replaces no newer recording.

mod common;

use std::path::{Path, PathBuf};

use common::{head, napl, napl_json, read, scratch, write, Scratch};
use serde_json::{json, Value};

fn prompt(ws: &Path, root: &str, module: &str, deps: &str) {
    write(
        &ws.join(root).join(format!("{module}.napl")),
        &format!(
            "---\nmodule: {module}\ndeps: [{deps}]\ntargets: [rust]\n---\nThe {module} module.\n"
        ),
    );
}

fn workspace(label: &str, modules: &[&str]) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    for module in modules {
        prompt(&ws, "c", module, "");
    }
    (scratch, ws)
}

fn record(ws: &Path, module: &str, paths: &[&str]) -> Value {
    let mut args = vec!["add"];
    args.extend_from_slice(paths);
    args.extend_from_slice(&["--module", module]);
    napl_json(ws, &args);
    napl_json(ws, &["commit"])
}

fn answer(ws: &Path, args: &[&str]) -> (i32, Value) {
    let result = napl(ws, args);
    let value = serde_json::from_slice(&result.stdout).expect("napl answers JSON");
    (result.exit_code, value)
}

fn moving(label: &str) -> (Scratch, PathBuf) {
    let (scratch, ws) = workspace(label, &["m"]);
    write(&ws.join("c/src/m.rs"), "pub fn m() {}\n");
    write(&ws.join("c/src/n.rs"), "pub fn n() {}\n");
    record(&ws, "m", &["c/src/m.rs", "c/src/n.rs"]);
    std::fs::create_dir_all(ws.join("d")).unwrap();
    std::fs::rename(ws.join("c/m.napl"), ws.join("d/m.napl")).unwrap();
    (scratch, ws)
}

fn refused_move(ws: &Path, outcome: &str, paths: &[&str]) -> String {
    let before = head(ws);
    let (code, refused) = answer(ws, &["mv", "m", "d"]);
    assert_ne!(code, 0, "{refused}");
    assert_eq!(refused["outcome"], json!(outcome), "{refused}");
    assert_eq!(refused["paths"], json!(paths), "{refused}");
    assert_eq!(head(ws), before, "a refusal publishes nothing");
    let detail = refused["detail"].as_str().unwrap().to_string();
    for path in paths {
        assert!(detail.contains(path), "{detail}");
    }
    detail
}

#[test]
fn a_move_discards_no_edit_and_takes_a_file_moved_by_hand() {
    let (_scratch, ws) = moving("mv-edit");
    let edit = "pub fn m() { /* unseen */ }\n";

    write(&ws.join("c/src/m.rs"), edit);
    let detail = refused_move(&ws, "base-output-changed", &["c/src/m.rs"]);
    assert!(detail.contains("napl restore rust --apply"), "{detail}");
    assert_eq!(read(&ws.join("c/src/m.rs")), edit);
    assert!(!ws.join("d/src").exists());

    napl_json(&ws, &["restore", "rust", "--apply"]);
    std::fs::remove_file(ws.join("c/src/n.rs")).unwrap();
    refused_move(&ws, "base-output-changed", &["c/src/n.rs"]);
    assert!(!ws.join("d/src").exists());

    write(&ws.join("d/src/n.rs"), "pub fn n() {}\n");
    napl_json(&ws, &["mv", "m", "d"]);
    assert_eq!(read(&ws.join("d/src/m.rs")), "pub fn m() {}\n");
    assert_eq!(read(&ws.join("d/src/n.rs")), "pub fn n() {}\n");
    assert!(!ws.join("c/src/m.rs").exists());
}

#[test]
fn a_move_overwrites_no_file_and_leaves_the_entry_file_to_the_user() {
    let (_scratch, ws) = moving("mv-destination");
    let theirs = "pub fn theirs() {}\n";
    write(&ws.join("d/src/m.rs"), theirs);
    write(&ws.join("d/src/lib.rs"), "pub fn mine() {}\n");

    refused_move(&ws, "invalid-candidate", &["d/src/m.rs"]);
    assert_eq!(read(&ws.join("d/src/m.rs")), theirs);
    assert_eq!(read(&ws.join("c/src/m.rs")), "pub fn m() {}\n");

    std::fs::remove_file(ws.join("d/src/m.rs")).unwrap();
    napl_json(&ws, &["mv", "m", "d"]);
    assert_eq!(read(&ws.join("d/src/m.rs")), "pub fn m() {}\n");
    let entry = read(&ws.join("d/src/lib.rs"));
    assert!(entry.contains("pub fn mine() {}"), "{entry}");
    assert!(entry.contains("pub mod m;"), "{entry}");
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else if !target.exists() {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn diverge(
    scratch: &Scratch,
    ws: &Path,
    label: &str,
    ours: (&str, &str),
    theirs: (&str, &str),
) -> (String, String) {
    let other = scratch.root.join(label);
    copy_tree(ws, &other);
    for (side, (module, path)) in [(ws, ours), (other.as_path(), theirs)] {
        write(&side.join(path), "pub fn s() {}\n");
        record(side, module, &[path]);
    }
    copy_tree(
        &other.join(".napl/store/objects"),
        &ws.join(".napl/store/objects"),
    );
    (head(ws).unwrap(), head(&other).unwrap())
}

#[test]
fn a_merge_and_status_say_which_paths_two_modules_hold() {
    let (scratch, ws) = workspace("merge-held", &["k", "a", "b", "e", "f"]);
    write(&ws.join("c/src/k.rs"), "pub fn k() {}\n");
    record(&ws, "k", &["c/src/k.rs"]);
    let (ours, theirs) = diverge(
        &scratch,
        &ws,
        "first",
        ("a", "c/src/s.rs"),
        ("b", "c/src/s.rs"),
    );
    let twice = json!([{
        "heldBy": [{ "module": "a", "target": "rust" }, { "module": "b", "target": "rust" }],
        "path": "c/src/s.rs",
    }]);
    assert_eq!(napl_json(&ws, &["status"]).get("heldTwice"), None);

    for args in [
        vec!["merge", &ours, &theirs],
        vec!["merge", "--predict", &ours, &theirs],
        vec!["merge", "--repair-head", "--theirs", &theirs, "--dry-run"],
        vec!["merge", "--repair-head", "--theirs", &theirs],
    ] {
        let said = napl_json(&ws, &args);
        assert_eq!(said["result"], json!("merged"), "{args:?} {said}");
        assert_eq!(said["heldTwice"], twice, "{args:?} {said}");
    }
    assert_eq!(napl_json(&ws, &["status"])["heldTwice"], twice);

    let (ours, theirs) = diverge(
        &scratch,
        &ws,
        "second",
        ("e", "c/src/e.rs"),
        ("f", "c/src/f.rs"),
    );
    for args in [
        vec!["merge", "--predict", &ours, &theirs],
        vec!["merge", "--repair-head", "--theirs", &theirs],
    ] {
        let said = napl_json(&ws, &args);
        assert_eq!(said["result"], json!("merged"), "{args:?} {said}");
        assert_eq!(
            said.get("heldTwice"),
            None,
            "one side held it twice already"
        );
    }
    assert_eq!(napl_json(&ws, &["status"])["heldTwice"], twice);
}

fn module_row(ws: &Path, module: &str) -> Value {
    napl_json(ws, &["status"])["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["module"] == json!(module))
        .unwrap()["baseStateKey"]
        .clone()
}

#[test]
fn a_retried_commit_replaces_no_newer_recording() {
    let (_scratch, ws) = workspace("retry-newer", &["leaf", "user"]);
    prompt(&ws, "c", "user", "leaf");
    write(&ws.join("c/src/leaf.rs"), "pub fn leaf() {}\n");
    record(&ws, "leaf", &["c/src/leaf.rs"]);
    write(&ws.join("c/src/user.rs"), "pub fn user() -> u32 { 0 }\n");
    record(&ws, "user", &["c/src/user.rs"]);

    write(&ws.join("c/src/user.rs"), "pub fn user() -> u32 { 1 }\n");
    let older = napl_json(&ws, &["add", "--module", "user", "--no-verify"]);
    let older = older["record"].as_str().unwrap().to_string();
    write(&ws.join("c/src/user.rs"), "pub fn user() -> u32 { 2 }\n");
    let newer = napl_json(&ws, &["add", "--module", "user", "--no-verify"]);
    napl_json(
        &ws,
        &["commit", "--staged", newer["record"].as_str().unwrap()],
    );
    let recorded = module_row(&ws, "user");
    let receipt = read(&ws.join(&older).join("receipt.json"));
    write(
        &ws.join("c/src/leaf.rs"),
        "pub fn leaf() {}\npub fn more() {}\n",
    );
    napl_json(&ws, &["add", "--module", "leaf", "--no-verify"]);

    let (code, report) = answer(&ws, &["commit"]);
    assert_ne!(code, 0, "{report}");
    assert_eq!(report["outcomes"][0]["outcome"], json!("success"));
    let refused = &report["outcomes"][1];
    assert_eq!(refused["module"], json!("user"), "{report}");
    assert_eq!(refused["outcome"], json!("stale-input"), "{report}");
    assert_eq!(refused["retried"], json!(false), "{report}");
    assert_eq!(
        read(&ws.join("c/src/user.rs")),
        "pub fn user() -> u32 { 2 }\n"
    );
    assert_eq!(module_row(&ws, "user"), recorded);
    assert_eq!(read(&ws.join(&older).join("receipt.json")), receipt);
}
