//! Recording loses and hides nothing: a file has one owner and can be handed
//! over, no command deletes another module's file, a move leaves no line behind,
//! only a target with an entry file writes one, hidden and ignored files are
//! nobody's source, and a module declared in a macro call gets no second line.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{head, napl, napl_json, read, scratch, write, Scratch};
use napl::target::{builtin_target, target_def_hash};
use serde_json::{json, Value};

const ENTRY: &str = "c/src/lib.rs";
const SHARED: &str = "c/src/shared.rs";
const RUST_TARGET_DEF: &str = "261beca36280b22086e272bfb390db3df6f75f2000285b3acc820adbe2cd3835";

fn prompt(ws: &Path, root: &str, module: &str, target: &str) {
    write(
        &ws.join(root).join(format!("{module}.napl")),
        &format!(
            "---\nmodule: {module}\ndeps: []\ntargets: [{target}]\n---\nThe {module} module.\n"
        ),
    );
}

fn workspace(label: &str, modules: &[&str]) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    for module in modules {
        prompt(&ws, "c", module, "rust");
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

fn move_file(ws: &Path, from: &str, to: &str) {
    let target = ws.join(to);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::rename(ws.join(from), target).unwrap();
}

fn staged(ws: &Path) -> usize {
    std::fs::read_dir(ws.join(".napl/staging")).map_or(0, |entries| entries.count())
}

fn compiles(scratch: &Scratch, entry: &Path) {
    let out = scratch.root.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let built = Command::new("rustc")
        .args([
            "--edition",
            "2021",
            "--crate-type",
            "lib",
            "--crate-name",
            "c",
        ])
        .arg("--out-dir")
        .arg(&out)
        .arg(entry)
        .output()
        .expect("rustc runs");
    assert!(
        built.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&built.stderr),
        read(entry)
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

#[test]
fn a_file_has_one_owner_and_the_named_hand_over_keeps_its_bytes() {
    let (_scratch, ws) = workspace("one-owner", &["a", "b", "x", "y"]);
    write(&ws.join("c/src/a.rs"), "pub fn a() {}\n");
    write(&ws.join(SHARED), "pub fn shared() {}\n");
    record(&ws, "a", &["c/src/a.rs", SHARED]);
    write(&ws.join("c/src/b.rs"), "pub fn b() {}\n");
    record(&ws, "b", &["c/src/b.rs"]);
    let before = head(&ws);
    let bytes = read(&ws.join(SHARED));

    let (code, refused) = answer(&ws, &["add", SHARED, "--module", "b"]);
    assert_eq!(code, 20, "{refused}");
    assert_eq!(refused["outcome"], json!("invalid-candidate"));
    assert_eq!(
        refused["heldPaths"],
        json!([{ "heldBy": [{ "module": "a", "target": "rust" }], "path": SHARED }])
    );
    let detail = refused["detail"].as_str().unwrap();
    assert!(
        detail.contains("\"c/src/shared.rs\" is held by module \"a\""),
        "{detail}"
    );
    assert!(
        detail.contains("`napl add c/src/shared.rs --module b --take`, then `napl commit`"),
        "{detail}"
    );
    assert_eq!(head(&ws), before, "a refusal publishes nothing");
    assert_eq!(staged(&ws), 0, "a refusal stages nothing");

    move_file(&ws, SHARED, "c/shared.keep");
    let (code, claimed) = answer(&ws, &["add", SHARED, "--module", "a"]);
    assert_eq!(code, 20, "{claimed}");
    assert_eq!(claimed["listedClaims"][0]["file"], json!(SHARED));
    napl_json(&ws, &["add", SHARED, "--module", "a", "--no-verify"]);
    napl_json(&ws, &["commit"]);
    move_file(&ws, "c/shared.keep", SHARED);
    record(&ws, "b", &[SHARED]);
    assert_eq!(read(&ws.join(SHARED)), bytes);
    napl_json(&ws, &["remove", "a"]);
    assert_eq!(read(&ws.join(SHARED)), bytes, "the new owner keeps it");
    assert!(read(&ws.join(ENTRY)).contains("pub mod shared;"));

    write(&ws.join("c/src/late.rs"), "pub fn late() {}\n");
    napl_json(&ws, &["add", "c/src/late.rs", "--module", "x"]);
    napl_json(&ws, &["add", "c/src/late.rs", "--module", "y"]);
    let (code, report) = answer(&ws, &["commit"]);
    assert_eq!(code, 20, "{report}");
    assert_eq!(report["outcomes"][0]["outcome"], json!("success"));
    assert_eq!(report["outcomes"][1]["outcome"], json!("invalid-candidate"));
    let detail = report["outcomes"][1]["report"]["detail"].as_str().unwrap();
    assert!(
        detail.contains("`napl add c/src/late.rs --module y --take`"),
        "{detail}"
    );
    assert_eq!(
        report["outcomes"][1]["report"]["blobsPublished"],
        json!(false)
    );

    let late = read(&ws.join("c/src/late.rs"));
    move_file(&ws, "c/src/late.rs", "c/late.keep");
    napl_json(&ws, &["remove", "x"]);
    move_file(&ws, "c/late.keep", "c/src/late.rs");
    record(&ws, "y", &["c/src/late.rs"]);
    assert_eq!(read(&ws.join("c/src/late.rs")), late);
    let status = napl_json(&ws, &["status"]);
    assert!(status.get("unownedFiles").is_none(), "{status}");
}

#[test]
fn a_move_onto_a_file_another_module_holds_is_refused_and_the_way_on_keeps_both() {
    let (_scratch, ws) = workspace("one-owner-mv", &["m", "k"]);
    write(&ws.join("c/src/m.rs"), "pub fn moved() {}\n");
    record(&ws, "m", &["c/src/m.rs"]);
    move_file(&ws, "c/m.napl", "d/m.napl");
    move_file(&ws, "c/k.napl", "d/k.napl");
    write(&ws.join("d/src/m.rs"), "pub fn kept() {}\n");
    record(&ws, "k", &["d/src/m.rs"]);
    let before = head(&ws);

    let (code, refused) = answer(&ws, &["mv", "m", "d"]);
    assert_eq!(code, 20, "{refused}");
    assert_eq!(refused["outcome"], json!("invalid-candidate"));
    let detail = refused["detail"].as_str().unwrap();
    assert!(
        detail.contains("\"d/src/m.rs\" is held by module \"k\""),
        "{detail}"
    );
    assert!(
        detail.contains("`napl add d/src/m.rs <new name> --module k`"),
        "{detail}"
    );
    assert_eq!(head(&ws), before);
    assert_eq!(read(&ws.join("d/src/m.rs")), "pub fn kept() {}\n");
    assert_eq!(read(&ws.join("c/src/m.rs")), "pub fn moved() {}\n");

    move_file(&ws, "d/src/m.rs", "d/src/k.rs");
    napl_json(
        &ws,
        &[
            "add",
            "d/src/m.rs",
            "d/src/k.rs",
            "--module",
            "k",
            "--no-verify",
        ],
    );
    napl_json(&ws, &["commit"]);
    napl_json(&ws, &["mv", "m", "d"]);
    assert_eq!(read(&ws.join("d/src/k.rs")), "pub fn kept() {}\n");
    assert_eq!(read(&ws.join("d/src/m.rs")), "pub fn moved() {}\n");
}

/// Two modules holding `c/src/shared.rs`, as a merge of two histories that each
/// gave it to a module of their own leaves them. `a` recorded `first` there and
/// `b` recorded `second` with a file of its own; `first` is on disk.
fn doubled(label: &str, first: &str, second: &str) -> (Scratch, PathBuf) {
    let (scratch, ours) = workspace(label, &["k", "a", "b"]);
    write(&ours.join("c/src/k.rs"), "pub fn k() {}\n");
    record(&ours, "k", &["c/src/k.rs"]);
    let theirs = scratch.root.join("theirs");
    copy_tree(&ours, &theirs);
    write(&ours.join(SHARED), first);
    record(&ours, "a", &[SHARED]);
    write(&theirs.join("c/src/b.rs"), "pub fn b() {}\n");
    write(&theirs.join(SHARED), second);
    record(&theirs, "b", &["c/src/b.rs", SHARED]);
    copy_tree(
        &theirs.join(".napl/store/objects"),
        &ours.join(".napl/store/objects"),
    );
    let other = head(&theirs).unwrap();
    napl_json(&ours, &["merge", "--repair-head", "--theirs", &other]);
    write(&ours.join("c/src/b.rs"), "pub fn b() {}\n");
    (scratch, ours)
}

#[test]
fn no_command_deletes_a_file_another_module_holds() {
    let same = "pub fn shared() {}\n";

    let (_removed, ws) = doubled("held-remove", same, same);
    let gone = napl_json(&ws, &["remove", "b"]);
    assert_eq!(read(&ws.join(SHARED)), same);
    assert!(!ws.join("c/src/b.rs").exists());
    assert!(
        !gone["deleted"].as_array().unwrap().contains(&json!(SHARED)),
        "{gone}"
    );
    let entry = read(&ws.join(ENTRY));
    assert!(entry.contains("pub mod shared;"), "{entry}");
    assert!(!entry.contains("pub mod b;"), "{entry}");

    let (scratch, ws) = doubled("held-commit", same, same);
    let candidate = scratch.root.join("without-shared");
    write(&candidate.join("c/src/b.rs"), "pub fn b() {}\n");
    napl_json(
        &ws,
        &[
            "add",
            &candidate.to_string_lossy(),
            "--module",
            "b",
            "--no-verify",
        ],
    );
    napl_json(&ws, &["commit"]);
    assert_eq!(read(&ws.join(SHARED)), same);
    assert!(read(&ws.join(ENTRY)).contains("pub mod shared;"));

    let (_restored, ws) = doubled("held-restore", same, "pub fn theirs() {}\n");
    let restored = napl_json(&ws, &["restore", "rust", "--apply"]);
    assert_eq!(read(&ws.join(SHARED)), same, "{restored}");
}

#[test]
fn a_move_leaves_no_line_for_the_module_in_the_crate_it_left() {
    let (scratch, ws) = workspace("moved-line", &["cli", "m"]);
    write(
        &ws.join("c/src/cli.rs"),
        "#[derive(Clone)]\npub struct CommandSpec;\n",
    );
    record(&ws, "cli", &["c/src/cli.rs"]);
    write(
        &ws.join("c/src/m.rs"),
        "pub fn commands() -> &'static [crate::cli::CommandSpec] { &[] }\n",
    );
    record(&ws, "m", &["c/src/m.rs"]);
    let by_hand = format!(
        "//! Mine.\n\n{}\npub fn mine() {{}}\n",
        read(&ws.join(ENTRY))
    );
    assert!(by_hand.contains("pub fn registry()"), "{by_hand}");
    write(&ws.join(ENTRY), &by_hand);

    move_file(&ws, "c/m.napl", "d/m.napl");
    let moved = napl_json(&ws, &["mv", "m", "d"]);
    assert_eq!(
        read(&ws.join(ENTRY)),
        "//! Mine.\n\npub mod cli;\n\npub fn mine() {}\n"
    );
    compiles(&scratch, &ws.join(ENTRY));
    assert!(read(&ws.join("d/src/lib.rs")).contains("pub mod m;"));
    assert_eq!(
        moved["derivedProjections"],
        json!(["d/src/lib.rs", "c/src/lib.rs"])
    );
    assert!(moved.get("readyToDelete").is_none(), "{moved}");

    let (_emptied, ws) = workspace("moved-last", &["m"]);
    write(&ws.join("c/src/m.rs"), "pub fn m() {}\n");
    record(&ws, "m", &["c/src/m.rs"]);
    move_file(&ws, "c/m.napl", "d/m.napl");
    let moved = napl_json(&ws, &["mv", "m", "d"]);
    assert!(!ws.join(ENTRY).exists());
    assert!(!ws.join("c/src/m.rs").exists());
    assert_eq!(moved["readyToDelete"]["crate"], json!("c"));
}

#[test]
fn only_a_target_with_an_entry_file_writes_one() {
    assert_eq!(
        target_def_hash(&builtin_target("rust").unwrap()),
        RUST_TARGET_DEF
    );
    let (_scratch, ws) = workspace("no-entry", &[]);
    prompt(&ws, "c", "t", "typescript");
    write(
        &ws.join("c/src/t.ts"),
        "export function t(): number { return 1 }\n",
    );
    let none = |answer: &Value, step: &str| {
        assert_eq!(answer["derivedProjections"], json!([]), "{step}: {answer}");
        for root in ["c", "d"] {
            let entry = ws.join(root).join("src/lib.rs");
            assert!(!entry.exists(), "{step} wrote {}", entry.display());
        }
    };
    napl_json(
        &ws,
        &[
            "add",
            "--module",
            "t",
            "c/src/t.ts",
            "--target",
            "typescript",
        ],
    );
    let committed = napl_json(&ws, &["commit"]);
    none(&committed["outcomes"][0]["report"], "commit");
    let plan = napl_json(&ws, &["status", "typescript", "--module", "t"]);
    assert!(plan["plan"].get("projection").is_none(), "{plan}");
    std::fs::remove_file(ws.join("c/src/t.ts")).unwrap();
    let restored = napl_json(&ws, &["restore", "typescript", "--apply"]);
    assert_eq!(restored["steps"].as_array().unwrap().len(), 1, "{restored}");
    assert!(!ws.join(ENTRY).exists(), "{restored}");
    move_file(&ws, "c/t.napl", "d/t.napl");
    let moved = napl_json(&ws, &["mv", "t", "d", "--target", "typescript"]);
    none(&moved, "mv");
    assert_eq!(moved["readyToDelete"]["crate"], json!("c"));
    let removed = napl_json(&ws, &["remove", "t", "--target", "typescript"]);
    none(&removed, "remove");
    assert_eq!(removed["readyToDelete"]["crate"], json!("d"));

    let (_mixed, ws) = workspace("mixed-entry", &["r"]);
    prompt(&ws, "c", "t", "typescript");
    write(&ws.join("c/src/r.rs"), "pub fn r() {}\n");
    record(&ws, "r", &["c/src/r.rs"]);
    let entry = read(&ws.join(ENTRY));
    write(
        &ws.join("c/src/t.ts"),
        "export function t(): number { return 1 }\n",
    );
    napl_json(&ws, &["add", "--module", "t", "--target", "typescript"]);
    let committed = napl_json(&ws, &["commit"]);
    assert_eq!(
        committed["outcomes"][0]["report"]["installed"],
        json!(["c/src/t.ts"]),
        "{committed}"
    );
    assert_eq!(read(&ws.join(ENTRY)), entry);
    napl_json(&ws, &["remove", "t", "--target", "typescript"]);
    assert_eq!(read(&ws.join(ENTRY)), entry);
    assert!(ws.join("c/src/r.rs").exists());
}

#[test]
fn hidden_and_ignored_files_are_nobodys_source() {
    let (scratch, ws) = workspace("hidden", &["h"]);
    write(&ws.join(".gitignore"), "scratch/\n*.orig\n");
    write(&ws.join("c/src/h.rs"), "pub fn h() {}\n");
    write(&ws.join("c/src/.DS_Store"), "mac\n");
    write(&ws.join("c/src/.cache/seen.rs"), "pub fn cached() {}\n");
    write(&ws.join("c/src/h.rs.orig"), "pub fn old() {}\n");
    write(&ws.join("c/src/scratch/try.rs"), "pub fn tried() {}\n");
    write(&ws.join("c/src/node_modules/x.rs"), "pub fn x() {}\n");
    let added = napl_json(&ws, &["add", "--module", "h"]);
    assert!(added.get("unownedFiles").is_none(), "{added}");
    let committed = napl_json(&ws, &["commit"]);
    assert_eq!(
        committed["outcomes"][0]["report"]["installed"],
        json!(["c/src/h.rs"]),
        "{committed}"
    );

    #[cfg(unix)]
    {
        let (_linked, linked) = workspace("linked-src", &["s"]);
        write(&linked.join("shared/s.rs"), "pub fn s() {}\n");
        write(&linked.join("shared/.DS_Store"), "mac\n");
        std::os::unix::fs::symlink("../shared", linked.join("c/src")).unwrap();
        napl_json(&linked, &["add", "--module", "s"]);
    }

    let candidate = scratch.root.join("explicit");
    write(&candidate.join("c/src/h.rs"), "pub fn h() {}\n");
    write(&candidate.join("c/src/.DS_Store"), "mac\n");
    let (code, refused) = answer(&ws, &["add", &candidate.to_string_lossy(), "--module", "h"]);
    assert_eq!(code, 20, "{refused}");
    assert!(
        refused["detail"].as_str().unwrap().contains(".DS_Store"),
        "{refused}"
    );
}

#[test]
fn a_module_declared_inside_a_macro_call_gets_no_second_line() {
    let (scratch, ws) = workspace("macro-mod", &["p", "q"]);
    let by_hand = "macro_rules! items {\n    ($($item:item)*) => {\n        $($item)*\n    };\n}\n\nitems! {\n    pub mod p;\n}\n";
    write(&ws.join(ENTRY), by_hand);
    write(&ws.join("c/src/p.rs"), "pub fn p() {}\n");
    record(&ws, "p", &["c/src/p.rs"]);
    assert_eq!(read(&ws.join(ENTRY)), by_hand);
    compiles(&scratch, &ws.join(ENTRY));

    let conditional = format!(
        "{by_hand}\ncfg_if::cfg_if! {{\n    if #[cfg(unix)] {{\n        pub mod q;\n    }}\n}}\n"
    );
    write(&ws.join(ENTRY), &conditional);
    write(&ws.join("c/src/q.rs"), "pub fn q() {}\n");
    record(&ws, "q", &["c/src/q.rs"]);
    assert_eq!(read(&ws.join(ENTRY)), conditional);
}
