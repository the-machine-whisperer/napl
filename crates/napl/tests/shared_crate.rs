//! Recording modules that share one crate: the entry file keeps what napl did
//! not derive, names no missing file, a new module can be added from the
//! working tree, and files no module owns are said.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{head, napl, napl_json, read, scratch, write, Scratch};
use serde_json::{json, Value};

const APP: &str = "crates/app";
const ENTRY: &str = "crates/app/src/lib.rs";

fn prompt(ws: &Path, module: &str) {
    write(
        &ws.join(APP).join(format!("{module}.napl")),
        &format!("---\nmodule: {module}\ndeps: []\ntargets: [rust]\n---\nThe {module} module.\n"),
    );
}

fn workspace(label: &str, modules: &[&str]) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    for module in modules {
        prompt(&ws, module);
    }
    (scratch, ws)
}

fn land(scratch: &Scratch, ws: &Path, module: &str, files: &[(&str, &str)]) {
    let dir = scratch.root.join(format!("candidate-{module}"));
    let _ = std::fs::remove_dir_all(&dir);
    for (name, body) in files {
        let path = format!("{APP}/src/{name}");
        write(&ws.join(&path), body);
        write(&dir.join(&path), body);
    }
    let staged = napl_json(ws, &["add", &dir.to_string_lossy(), "--module", module]);
    let record = staged["record"].as_str().unwrap();
    napl_json(ws, &["commit", "--staged", record]);
}

fn compiles(scratch: &Scratch, ws: &Path) {
    let out = scratch.root.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let built = Command::new("rustc")
        .args([
            "--edition",
            "2021",
            "--crate-type",
            "lib",
            "--crate-name",
            "app",
        ])
        .arg("--out-dir")
        .arg(&out)
        .arg(ws.join(ENTRY))
        .output()
        .expect("rustc runs");
    assert!(
        built.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&built.stderr),
        read(&ws.join(ENTRY))
    );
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

fn refusal(ws: &Path, args: &[&str]) -> (i32, Value) {
    let result = napl(ws, args);
    let value = serde_json::from_slice(&result.stdout).expect("a refusal is JSON");
    (result.exit_code, value)
}

#[test]
fn every_command_that_writes_the_entry_file_keeps_the_lines_napl_did_not_derive() {
    let (scratch, ws) = workspace("shared-p1", &["cli", "alpha", "beta", "gamma"]);
    let entry = ws.join(ENTRY);
    land(
        &scratch,
        &ws,
        "cli",
        &[("cli.rs", "#[derive(Clone)]\npub struct CommandSpec;\n")],
    );
    land(
        &scratch,
        &ws,
        "alpha",
        &[(
            "alpha.rs",
            "pub fn one() {}\npub fn commands() -> &'static [crate::cli::CommandSpec] { &[] }\n",
        )],
    );
    let derived = read(&entry);
    let by_hand = format!(
        "//! The app.\n#![allow(dead_code)]\n\n{}",
        derived.replace(
            "pub mod cli;\n",
            "pub mod cli;\n\n// what callers use\n#[allow(unused_imports)]\npub use alpha::one;\n",
        )
    );
    write(&entry, &by_hand);
    compiles(&scratch, &ws);

    land(
        &scratch,
        &ws,
        "alpha",
        &[(
            "alpha.rs",
            "pub fn one() {}\npub fn two() {}\npub fn commands() -> &'static [crate::cli::CommandSpec] { &[] }\n",
        )],
    );
    assert_eq!(
        read(&entry),
        by_hand,
        "a commit that derives the same changes no byte"
    );

    land(&scratch, &ws, "beta", &[("beta.rs", "pub fn three() {}\n")]);
    let with_beta = by_hand.replace("pub mod alpha;\n", "pub mod alpha;\npub mod beta;\n");
    assert_eq!(
        read(&entry),
        with_beta,
        "a commit adds its line and keeps the rest"
    );
    compiles(&scratch, &ws);

    let idle = napl_json(&ws, &["restore", "rust", "--apply"]);
    assert_eq!(idle["steps"], json!([]), "{idle}");
    std::fs::remove_file(ws.join(APP).join("src/beta.rs")).unwrap();
    napl_json(&ws, &["restore", "rust", "--apply"]);
    assert_eq!(read(&entry), with_beta, "restore keeps the lines");

    napl_json(&ws, &["remove", "beta"]);
    assert_eq!(
        read(&entry),
        by_hand,
        "remove takes its own line and nothing else"
    );

    write(&ws.join("py/shop.py"), "shop = 1\n");
    write(
        &ws.join("shop/shop.napl"),
        "---\nmodule: shop\nkind: anchored\ncovers: [\"py/**\"]\n---\n# Shop\n\nThe shop.\n",
    );
    napl_json(&ws, &["add", "--module", "shop"]);
    napl_json(&ws, &["commit"]);
    assert_eq!(read(&entry), by_hand, "a landing writes no entry file");

    let theirs = scratch.root.join("theirs");
    copy_tree(&ws, &theirs);
    land(
        &scratch,
        &theirs,
        "gamma",
        &[("gamma.rs", "pub fn four() {}\n")],
    );
    land(&scratch, &ws, "beta", &[("beta.rs", "pub fn three() {}\n")]);
    let before = read(&entry);
    let objects = Path::new(".napl/store/objects");
    copy_tree(&theirs.join(objects), &ws.join(objects));
    let merged = napl_json(
        &ws,
        &[
            "merge",
            "--repair-head",
            "--theirs",
            &head(&theirs).unwrap(),
        ],
    );
    assert_eq!(merged["result"], json!("merged"), "{merged}");
    assert_eq!(read(&entry), before, "a merge writes no entry file");
    napl_json(&ws, &["restore", "rust", "--apply"]);
    assert_eq!(
        read(&entry),
        before.replace("pub mod cli;\n", "pub mod cli;\npub mod gamma;\n"),
        "restore after the merge names the new module and keeps the rest"
    );
    compiles(&scratch, &ws);
}

#[test]
fn no_entry_line_names_a_file_that_is_gone() {
    let (scratch, ws) = workspace("shared-p2", &["mcp", "review", "keep"]);
    let entry = ws.join(ENTRY);
    land(&scratch, &ws, "mcp", &[("mcp.rs", "pub fn serve() {}\n")]);
    land(
        &scratch,
        &ws,
        "review",
        &[("review.rs", "pub fn review() {}\n")],
    );
    land(&scratch, &ws, "keep", &[("keep.rs", "pub fn keep() {}\n")]);
    std::fs::remove_file(ws.join(APP).join("src/mcp.rs")).unwrap();

    napl_json(&ws, &["remove", "review"]);
    assert_eq!(
        read(&entry),
        "pub mod keep;\n",
        "a removal names no missing file"
    );
    compiles(&scratch, &ws);

    land(&scratch, &ws, "keep", &[("keep.rs", "pub fn kept() {}\n")]);
    assert_eq!(read(&entry), "pub mod keep;\n", "nor does a commit");

    let plan = napl_json(&ws, &["status", "rust", "--module", "keep"]);
    assert_eq!(
        plan["plan"]["projection"]["content"],
        json!("pub mod keep;\n"),
        "nor does the plan"
    );

    napl_json(&ws, &["restore", "rust", "--apply"]);
    assert_eq!(
        read(&entry),
        "pub mod keep;\npub mod mcp;\n",
        "restore writes the file back and names it again"
    );
    compiles(&scratch, &ws);

    let src = ws.join(APP).join("src");
    std::fs::rename(src.join("keep.rs"), src.join("held.rs")).unwrap();
    write(&entry, "pub mod held;\npub mod mcp;\n");
    napl_json(&ws, &["restore", "rust", "--apply"]);
    assert_eq!(
        read(&entry),
        "pub mod keep;\npub mod mcp;\n",
        "a file restore moves back is gone under its old name"
    );
}

#[test]
fn a_new_module_of_a_shared_crate_is_added_from_the_working_tree() {
    let (scratch, ws) = workspace("shared-p3", &["alpha", "drift", "extra", "ghost"]);
    let src = ws.join(APP).join("src");
    land(&scratch, &ws, "alpha", &[("alpha.rs", "pub fn one() {}\n")]);
    write(&src.join("drift.rs"), "pub mod util;\n");
    write(&src.join("drift/util.rs"), "pub fn help() {}\n");
    write(&src.join("loose.rs"), "pub fn loose() {}\n");
    write(&src.join("extra.rs"), "pub fn extra() {}\n");

    let staged = napl_json(&ws, &["add", "--module", "drift"]);
    let candidate = ws
        .join(staged["record"].as_str().unwrap())
        .join("candidate");
    assert!(candidate.join("crates/app/src/drift.rs").is_file());
    assert!(candidate.join("crates/app/src/drift/util.rs").is_file());
    assert!(!candidate.join("crates/app/src/loose.rs").exists());
    assert!(!candidate.join("crates/app/src/extra.rs").exists());
    napl_json(&ws, &["commit"]);
    assert!(read(&ws.join(ENTRY)).contains("pub mod drift;\n"));

    let named = napl_json(
        &ws,
        &["add", "crates/app/src/loose.rs", "--module", "extra"],
    );
    let candidate = ws.join(named["record"].as_str().unwrap()).join("candidate");
    assert!(candidate.join("crates/app/src/extra.rs").is_file());
    assert!(candidate.join("crates/app/src/loose.rs").is_file());
    napl_json(&ws, &["commit"]);
    compiles(&scratch, &ws);

    write(&src.join("stray.rs"), "pub fn stray() {}\n");
    let (code, said) = refusal(&ws, &["add", "--module", "ghost"]);
    assert_eq!(code, 20, "{said}");
    let detail = said["detail"].as_str().unwrap();
    assert!(detail.contains("crates/app/src/stray.rs"), "{detail}");
    assert!(
        detail.contains("napl add <path> --module ghost"),
        "{detail}"
    );
    let (code, said) = refusal(
        &ws,
        &["add", "crates/app/src/alpha.rs", "--module", "ghost"],
    );
    assert_eq!(code, 20, "a file another module owns is not taken: {said}");
}

#[test]
fn files_no_module_owns_are_said_by_add_and_status() {
    let (scratch, ws) = workspace("shared-p4", &["alpha", "beta"]);
    let src = ws.join(APP).join("src");
    land(&scratch, &ws, "alpha", &[("alpha.rs", "pub fn one() {}\n")]);
    write(
        &ws.join(APP).join("Cargo.toml"),
        "[package]\nname = \"app\"\n",
    );
    write(&src.join("main.rs"), "fn main() {}\n");
    write(&ws.join(".gitignore"), "*.bak\n");
    write(&src.join("old.bak"), "");
    write(&ws.join("crates/other/src/free.rs"), "pub fn free() {}\n");

    let clean = napl_json(&ws, &["status"]);
    assert_eq!(
        clean.get("unownedFiles"),
        None,
        "absent when empty: {clean}"
    );

    write(&src.join("zed.rs"), "pub fn zed() {}\n");
    write(&src.join("loose.rs"), "pub fn loose() {}\n");
    let listed = json!(["crates/app/src/loose.rs", "crates/app/src/zed.rs"]);
    assert_eq!(napl_json(&ws, &["status"])["unownedFiles"], listed);
    assert_eq!(
        napl_json(&ws, &["status", "--module", "alpha"])["unownedFiles"],
        listed
    );
    let checked = napl_json(&ws, &["add", "--module", "alpha", "--check"]);
    assert_eq!(checked["unownedFiles"], listed, "{checked}");

    let staged = napl_json(&ws, &["add", "crates/app/src/zed.rs", "--module", "alpha"]);
    assert_eq!(
        staged["unownedFiles"],
        json!(["crates/app/src/loose.rs"]),
        "{staged}"
    );
    assert_eq!(
        napl_json(&ws, &["status"])["unownedFiles"],
        json!(["crates/app/src/loose.rs"]),
        "a staged file waits for commit"
    );
    napl_json(&ws, &["commit"]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let locked = src.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = std::fs::read_dir(&locked).is_err();
        let blocked = napl(&ws, &["status"]);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            blocked.exit_code != 0,
            unreadable,
            "a directory that cannot be read ends status"
        );
    }
}
