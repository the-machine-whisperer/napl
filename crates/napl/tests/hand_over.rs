//! A file changes owner in one act, and a refusal says what to do: `add --take`
//! moves a file between modules in one head move, `mv` names what still points at
//! the old place, a stale staged record comes with the command that drops it, and
//! a claim map can only add.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{head, napl, napl_json, read, scratch, write, Scratch};
use napl::compile::base_output_files;
use napl::objects::{read_module_state, snapshot_states};
use serde_json::{json, Value};

const ENTRY: &str = "c/src/lib.rs";
const SHARED: &str = "c/src/shared.rs";
const A_FILE: &str = "c/src/a.rs";
const B_FILE: &str = "c/src/b.rs";

fn prompt(ws: &Path, root: &str, module: &str, deps: &str) {
    write(
        &ws.join(root).join(format!("{module}.napl")),
        &format!(
            "---\nmodule: {module}\ndeps: [{deps}]\ntargets: [rust]\n---\nThe {module} module.\n\nIt has a second paragraph.\n"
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
    let value = serde_json::from_slice(&result.stdout)
        .unwrap_or_else(|_| json!(String::from_utf8_lossy(&result.stdout)));
    (result.exit_code, value)
}

fn staged(ws: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(ws.join(".napl/staging"))
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

fn claim(file: &str, lines: (u32, u32), note: &str) -> String {
    format!(
        "  - promptLines: [1, 1]\n    file: \"{file}\"\n    lines: [{}, {}]\n    note: \"{note}\"\n",
        lines.0, lines.1
    )
}

fn map(ws: &Path, module: &str, head_lines: &str, entries: &[String]) -> String {
    let path = ws
        .parent()
        .unwrap()
        .join(format!("{module}-{}.yaml", entries.len()));
    write(
        &path,
        &format!(
            "module: {module}\ntarget: rust\nstale: false\n{head_lines}entries:\n{}",
            entries.concat()
        ),
    );
    path.to_string_lossy().into_owned()
}

fn view(ws: &Path, module: &str) -> String {
    read(&ws.join(format!(".napl/attribution/{module}.yaml")))
}

/// The files each module holds at one snapshot.
fn held(ws: &Path, snapshot: &str) -> BTreeMap<String, Vec<String>> {
    let store = napl::disk::open(ws);
    snapshot_states(&store, snapshot)
        .unwrap()
        .into_iter()
        .map(|((_, module), state)| {
            let state = read_module_state(&store, &state).unwrap();
            let files = base_output_files(&store, &state)
                .unwrap()
                .into_iter()
                .map(|(path, _)| path)
                .collect();
            (module, files)
        })
        .collect()
}

fn holders(ws: &Path, snapshot: &str, path: &str) -> Vec<String> {
    held(ws, snapshot)
        .into_iter()
        .filter(|(_, files)| files.iter().any(|file| file == path))
        .map(|(module, _)| module)
        .collect()
}

fn healthy(ws: &Path) {
    let report = napl_json(ws, &["fsck"]);
    assert_eq!(report["healthy"], json!(true), "{report}");
}

fn nothing_pending(ws: &Path) {
    let status = napl_json(ws, &["status"]);
    assert_eq!(status["pending"], json!([]), "{status}");
    assert!(status.get("heldTwice").is_none(), "{status}");
    assert!(status.get("unownedFiles").is_none(), "{status}");
    assert!(staged(ws).is_empty(), "{:?}", staged(ws));
}

/// `a` holds `a.rs` and `shared.rs`, `b` holds `b.rs`, each with a claim on
/// every file it holds.
fn two_modules(label: &str) -> (Scratch, PathBuf) {
    let (scratch, ws) = workspace(label, &["a", "b"]);
    write(&ws.join(A_FILE), "pub fn a() {}\n");
    write(&ws.join(SHARED), "pub fn shared() {}\n");
    write(&ws.join(B_FILE), "pub fn b() {}\n");
    let claims = map(
        &ws,
        "a",
        "",
        &[claim(A_FILE, (1, 1), "a"), claim(SHARED, (1, 1), "shared")],
    );
    napl_json(
        &ws,
        &[
            "add",
            A_FILE,
            SHARED,
            "--module",
            "a",
            "--attribution",
            &claims,
        ],
    );
    napl_json(&ws, &["commit"]);
    let claims = map(&ws, "b", "", &[claim(B_FILE, (1, 1), "b")]);
    napl_json(
        &ws,
        &["add", B_FILE, "--module", "b", "--attribution", &claims],
    );
    napl_json(&ws, &["commit"]);
    (scratch, ws)
}

#[test]
fn a_file_among_several_changes_owner_in_one_head_move() {
    let (_scratch, ws) = two_modules("take-one-of-several");
    let before = head(&ws).unwrap();
    let entry = read(&ws.join(ENTRY));
    let bytes = read(&ws.join(SHARED));
    let written = std::fs::metadata(ws.join(SHARED))
        .unwrap()
        .modified()
        .unwrap();
    let claims = map(
        &ws,
        "b",
        "edits: true\n",
        &[claim(SHARED, (1, 1), "shared, now b's")],
    );
    let args = [
        "add",
        SHARED,
        "--module",
        "b",
        "--take",
        "--attribution",
        &claims,
    ];
    let gone = json!([{
        "droppedClaims": [{
            "file": SHARED,
            "index": 1,
            "lines": [1, 1],
            "note": "shared",
            "promptLines": [1, 1],
        }],
        "module": "a",
        "path": SHARED,
        "target": "rust",
    }]);

    let mut checked = args.to_vec();
    checked.push("--check");
    let dry = napl_json(&ws, &checked);
    assert_eq!(dry["records"][0]["handedOver"], gone, "{dry}");
    assert!(staged(&ws).is_empty(), "a check stages nothing");

    let added = napl_json(&ws, &args);
    assert_eq!(added["handedOver"], gone, "{added}");
    assert_eq!(head(&ws).unwrap(), before, "add publishes nothing");

    let committed = napl_json(&ws, &["commit"]);
    let report = &committed["outcomes"][0]["report"];
    assert_eq!(report["handedOver"], gone, "{committed}");
    let after = head(&ws).unwrap();

    let snapshot = napl_json(&ws, &["show", &after]);
    assert_eq!(snapshot["body"]["parents"], json!([before]), "{snapshot}");
    assert_eq!(holders(&ws, &before, SHARED), ["a"]);
    assert_eq!(holders(&ws, &after, SHARED), ["b"]);
    assert_eq!(held(&ws, &after)["a"], [A_FILE]);
    assert_eq!(held(&ws, &after)["b"], [B_FILE, SHARED]);

    assert_eq!(read(&ws.join(SHARED)), bytes);
    assert_eq!(
        std::fs::metadata(ws.join(SHARED))
            .unwrap()
            .modified()
            .unwrap(),
        written,
        "the file is not written again"
    );
    assert_eq!(read(&ws.join(ENTRY)), entry);
    assert!(view(&ws, "a").contains(A_FILE), "{}", view(&ws, "a"));
    assert!(!view(&ws, "a").contains(SHARED), "{}", view(&ws, "a"));
    assert!(view(&ws, "b").contains("shared, now b's"));
    assert!(view(&ws, "b").contains(B_FILE));
    assert!(!view(&ws, "b").contains("edits"));

    healthy(&ws);
    nothing_pending(&ws);

    let log = napl_json(&ws, &["log", "--module", "a"]);
    assert_eq!(log["entries"].as_array().unwrap().len(), 2, "{log}");
    let release = log["entries"][1]["transition"].as_str().unwrap();
    let shown = napl_json(&ws, &["show", release]);
    assert_eq!(shown["body"]["kind"], json!("handed-over"), "{shown}");

    for (path, other) in [(A_FILE, SHARED), (SHARED, A_FILE)] {
        let kept = std::fs::metadata(ws.join(other))
            .unwrap()
            .modified()
            .unwrap();
        let wanted = read(&ws.join(path));
        std::fs::remove_file(ws.join(path)).unwrap();
        let restored = napl_json(&ws, &["restore", "rust", "--apply"]);
        assert_eq!(restored["steps"].as_array().unwrap().len(), 1, "{restored}");
        assert_eq!(read(&ws.join(path)), wanted);
        assert_eq!(
            std::fs::metadata(ws.join(other))
                .unwrap()
                .modified()
                .unwrap(),
            kept
        );
    }

    napl_json(&ws, &["gc", "--apply"]);
    healthy(&ws);
    let log = napl_json(&ws, &["log", "--module", "a"]);
    assert_eq!(log["entries"].as_array().unwrap().len(), 2, "{log}");

    napl_json(&ws, &["remove", "a"]);
    assert_eq!(read(&ws.join(SHARED)), bytes, "b keeps the file");
    healthy(&ws);
}

#[test]
fn the_only_file_leaves_and_the_module_stays_holding_none() {
    let (_scratch, ws) = workspace("take-the-only-file", &["a", "b"]);
    prompt(&ws, "c", "d", "a");
    write(&ws.join(SHARED), "fn private() {}\n");
    record(&ws, "a", &[SHARED]);
    write(&ws.join("c/src/d.rs"), "pub fn d() {}\n");
    record(&ws, "d", &["c/src/d.rs"]);
    let (code, refused) = answer(&ws, &["remove", "a"]);
    assert_eq!(code, 20, "{refused}");

    napl_json(&ws, &["add", SHARED, "--module", "b", "--take"]);
    napl_json(&ws, &["commit"]);
    let after = head(&ws).unwrap();
    assert_eq!(holders(&ws, &after, SHARED), ["b"]);
    assert_eq!(held(&ws, &after)["a"], Vec::<String>::new());
    assert!(!ws.join(".napl/attribution/a.yaml").exists());
    assert!(read(&ws.join(ENTRY)).contains("pub mod shared;"));
    healthy(&ws);
    nothing_pending(&ws);

    napl_json(&ws, &["add", SHARED, "--module", "a", "--take"]);
    napl_json(&ws, &["commit"]);
    assert_eq!(holders(&ws, &head(&ws).unwrap(), SHARED), ["a"]);
    healthy(&ws);
    nothing_pending(&ws);
}

#[test]
fn a_dependent_is_told_that_the_surface_it_depends_on_left() {
    let (_scratch, ws) = workspace("take-a-surface", &["a", "b"]);
    prompt(&ws, "c", "d", "a");
    write(&ws.join(SHARED), "pub fn shared() {}\n");
    record(&ws, "a", &[SHARED]);
    write(&ws.join("c/src/d.rs"), "pub fn d() {}\n");
    record(&ws, "d", &["c/src/d.rs"]);

    napl_json(&ws, &["add", SHARED, "--module", "b", "--take"]);
    napl_json(&ws, &["commit"]);
    healthy(&ws);
    let status = napl_json(&ws, &["status"]);
    assert_eq!(status["pending"], json!(["d"]), "{status}");
    let surface = napl_json(&ws, &["surface", "rust", "--module", "a"]);
    assert!(
        !surface.to_string().contains("shared"),
        "a holds nothing now: {surface}"
    );
}

#[test]
fn a_module_holding_no_file_is_removed_without_touching_an_entry_file() {
    let (_scratch, ws) = workspace("remove-none", &["a", "b"]);
    write(&ws.join(SHARED), "pub fn shared() {}\n");
    record(&ws, "a", &[SHARED]);
    napl_json(&ws, &["add", SHARED, "--module", "b", "--take"]);
    napl_json(&ws, &["commit"]);
    let by_hand = "pub mod nowhere;\n";
    write(&ws.join("src/lib.rs"), by_hand);
    let entry = read(&ws.join(ENTRY));

    let gone = napl_json(&ws, &["remove", "a"]);
    assert_eq!(gone["derivedProjections"], json!([]), "{gone}");
    assert_eq!(read(&ws.join("src/lib.rs")), by_hand);
    assert_eq!(read(&ws.join(ENTRY)), entry);
    assert!(ws.join(SHARED).exists());
    healthy(&ws);
}

#[test]
fn an_edited_file_is_neither_discarded_nor_recorded_unasked() {
    let (scratch, ws) = two_modules("take-edited");
    let edit = "pub fn shared() { /* mine */ }\n";
    write(&ws.join(SHARED), edit);
    let before = head(&ws);

    let (code, refused) = answer(&ws, &["add", SHARED, "--module", "b", "--take"]);
    assert_eq!(code, 11, "{refused}");
    assert_eq!(refused["outcome"], json!("base-output-changed"));
    assert_eq!(refused["paths"], json!([SHARED]));
    let detail = refused["detail"].as_str().unwrap();
    assert!(
        detail.contains("`napl add c/src/shared.rs --module a` and `napl commit`"),
        "{detail}"
    );
    assert!(detail.contains("`napl restore rust --apply`"), "{detail}");
    assert_eq!(head(&ws), before);
    assert!(staged(&ws).is_empty());
    assert_eq!(read(&ws.join(SHARED)), edit);

    std::fs::remove_file(ws.join(SHARED)).unwrap();
    let (code, refused) = answer(&ws, &["add", SHARED, "--module", "b", "--take"]);
    assert_eq!(code, 11, "a missing file is not handed over: {refused}");
    assert_eq!(head(&ws), before);

    write(&ws.join(SHARED), edit);
    let candidate = scratch.root.join("supplied");
    write(&candidate.join(B_FILE), "pub fn b() {}\n");
    write(&candidate.join(SHARED), "pub fn shared() { /* other */ }\n");
    let dir = candidate.to_string_lossy().into_owned();
    let args = ["add", &dir, "--module", "b", "--take", "--no-verify"];
    let (code, refused) = answer(&ws, &args);
    assert_eq!(code, 11, "other bytes than the file: {refused}");
    assert_eq!(read(&ws.join(SHARED)), edit);

    write(&candidate.join(SHARED), edit);
    napl_json(&ws, &args);
    napl_json(&ws, &["commit"]);
    let after = head(&ws).unwrap();
    assert_eq!(holders(&ws, &after, SHARED), ["b"]);
    assert_eq!(read(&ws.join(SHARED)), edit);
    let status = napl_json(&ws, &["status"]);
    assert!(
        status["modules"]
            .as_array()
            .unwrap()
            .iter()
            .all(|module| module["drift"] == json!(false)),
        "{status}"
    );
    healthy(&ws);
}

#[test]
fn an_edit_between_add_and_commit_keeps_both_the_edit_and_the_owner() {
    let (_scratch, ws) = two_modules("take-late-edit");
    let added = napl_json(
        &ws,
        &["add", SHARED, "--module", "b", "--take", "--no-verify"],
    );
    let record_path = added["record"].as_str().unwrap().to_string();
    let edit = "pub fn shared() { /* late */ }\n";
    write(&ws.join(SHARED), edit);
    let before = head(&ws);

    let (code, refused) = answer(&ws, &["commit", "--staged", &record_path]);
    assert_eq!(code, 11, "{refused}");
    assert_eq!(head(&ws), before);
    assert_eq!(read(&ws.join(SHARED)), edit);
    assert_eq!(staged(&ws).len(), 1);

    napl_json(&ws, &["add", "--module", "a", "--no-verify"]);
    let recorded: Vec<String> = staged(&ws)
        .into_iter()
        .filter(|name| name.starts_with("a-"))
        .collect();
    napl_json(
        &ws,
        &[
            "commit",
            "--staged",
            &format!(".napl/staging/{}", recorded[0]),
        ],
    );
    let (code, refused) = answer(&ws, &["commit", "--staged", &record_path]);
    assert_eq!(code, 11, "a's newer recording stands: {refused}");
    assert_eq!(holders(&ws, &head(&ws).unwrap(), SHARED), ["a"]);
    assert_eq!(read(&ws.join(SHARED)), edit);
}

#[test]
fn a_hand_over_retried_after_another_record_landed_still_takes_the_file() {
    let (_scratch, ws) = workspace("take-retried", &["a", "j", "z"]);
    write(&ws.join(A_FILE), "pub fn a() {}\n");
    write(&ws.join(SHARED), "pub fn shared() {}\n");
    record(&ws, "a", &[A_FILE, SHARED]);
    write(&ws.join("c/src/j.rs"), "pub fn j() {}\n");
    napl_json(&ws, &["add", "c/src/j.rs", "--module", "j"]);
    napl_json(&ws, &["add", SHARED, "--module", "z", "--take"]);

    let committed = napl_json(&ws, &["commit"]);
    let outcome = &committed["outcomes"][1];
    assert_eq!(outcome["module"], json!("z"), "{committed}");
    assert_eq!(outcome["retried"], json!(true), "{committed}");
    assert_eq!(outcome["report"]["handedOver"][0]["module"], json!("a"));
    assert_eq!(holders(&ws, &head(&ws).unwrap(), SHARED), ["z"]);
    healthy(&ws);
    nothing_pending(&ws);
}

#[test]
fn without_the_request_the_refusal_stands_and_names_it() {
    let (_scratch, ws) = two_modules("take-unasked");
    let before = head(&ws);

    let (code, refused) = answer(&ws, &["add", SHARED, "--module", "b"]);
    assert_eq!(code, 20, "{refused}");
    assert_eq!(refused["outcome"], json!("invalid-candidate"));
    let detail = refused["detail"].as_str().unwrap();
    let command = "napl add c/src/shared.rs --module b --take";
    assert!(detail.contains(&format!("`{command}`")), "{detail}");
    assert!(detail.contains("then `napl commit`"), "{detail}");
    assert_eq!(head(&ws), before);
    assert!(staged(&ws).is_empty());

    for wrong in [
        &["add", SHARED, "--take"][..],
        &["add", "--module", "b", "--take"],
        &["add", "c/b.napl", "--take"],
    ] {
        let (code, _) = answer(&ws, wrong);
        assert_eq!(code, 2, "{wrong:?}");
    }
    assert_eq!(head(&ws), before);
    assert!(staged(&ws).is_empty());

    let words: Vec<&str> = command.split(' ').skip(1).collect();
    napl_json(&ws, &words);
    napl_json(&ws, &["commit"]);
    assert_eq!(holders(&ws, &head(&ws).unwrap(), SHARED), ["b"]);
}

#[test]
fn a_move_names_the_lines_that_still_point_at_the_old_place() {
    let (_scratch, ws) = workspace("mv-left", &["m", "mm"]);
    let by_hand = "//! Mine.\n\npub mod mm;\npub(crate) mod m;\npub use m::moved;\npub use crate::{mm::kept, m::moved as again};\n// mod m; is only a comment, as is crate::m::moved\npub const NAME: &str = \"mod m; m::moved\";\npub use std::m::unrelated;\nitems! {\n    pub mod m;\n}\nbridge!(crate::m::moved);\npub fn run() -> u32 {\n    crate::m::moved() + mm::kept()\n}\n#[path = \"m.rs\"]\nmod by_path;\n#[derive(m::Marker)]\npub struct Tagged;\nmod inner {\n    use super::m::moved;\n}\n";
    write(&ws.join(ENTRY), by_hand);
    write(&ws.join("c/src/m.rs"), "pub fn moved() -> u32 { 1 }\n");
    write(&ws.join("c/src/mm.rs"), "pub fn kept() -> u32 { 2 }\n");
    record(&ws, "m", &["c/src/m.rs"]);
    record(&ws, "mm", &["c/src/mm.rs"]);
    let before = read(&ws.join(ENTRY));
    std::fs::create_dir_all(ws.join("d")).unwrap();
    std::fs::rename(ws.join("c/m.napl"), ws.join("d/m.napl")).unwrap();

    let moved = napl_json(&ws, &["mv", "m", "d"]);
    let expected: Vec<Value> = [
        (4, "pub(crate) mod m;"),
        (5, "pub use m::moved;"),
        (6, "pub use crate::{mm::kept, m::moved as again};"),
        (11, "    pub mod m;"),
        (13, "bridge!(crate::m::moved);"),
        (15, "    crate::m::moved() + mm::kept()"),
        (17, "#[path = \"m.rs\"]"),
        (19, "#[derive(m::Marker)]"),
        (22, "    use super::m::moved;"),
    ]
    .into_iter()
    .map(|(line, text)| json!({ "line": line, "path": ENTRY, "text": text }))
    .collect();
    assert_eq!(moved["leftReferences"], json!(expected), "{moved}");
    assert_eq!(read(&ws.join(ENTRY)), before, "mv edits none of them");

    std::fs::create_dir_all(ws.join("e")).unwrap();
    std::fs::rename(ws.join("c/mm.napl"), ws.join("e/mm.napl")).unwrap();
    write(&ws.join(ENTRY), "pub mod mm;\n");
    let moved = napl_json(&ws, &["mv", "mm", "e"]);
    assert!(moved.get("leftReferences").is_none(), "{moved}");
}

fn bare_commit(cwd: &Path, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_napl"))
        .current_dir(cwd)
        .args(args)
        .env("XDG_DATA_HOME", common::data_home())
        .output()
        .expect("the napl binary runs");
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|err| panic!("no JSON ({err}): {}", String::from_utf8_lossy(&out.stderr)))
}

fn run_printed(cwd: &Path, command: &str) -> Value {
    let binaries = Path::new(env!("CARGO_BIN_EXE_napl")).parent().unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    let out = Command::new("sh")
        .args(["-c", command])
        .current_dir(cwd)
        .env("PATH", format!("{}:{path}", binaries.display()))
        .env("XDG_DATA_HOME", common::data_home())
        .output()
        .expect("sh runs");
    assert!(
        out.status.success(),
        "{command}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("the command answers JSON")
}

/// Stages `m` twice and lands only the newer, so the older record is stale, then
/// runs a bare commit from `cwd`.
#[cfg(unix)]
fn a_stale_record(ws: &Path, cwd: &Path, commit: &[&str]) -> (Value, String) {
    write(&ws.join("c/src/m.rs"), "pub fn m() {}\n");
    record(ws, "m", &["c/src/m.rs"]);
    write(&ws.join("c/src/m.rs"), "pub fn m() { /* older */ }\n");
    let older = napl_json(ws, &["add", "--module", "m", "--no-verify"]);
    let older = older["record"].as_str().unwrap().to_string();
    write(&ws.join("c/src/m.rs"), "pub fn m() { /* newer */ }\n");
    let newer = napl_json(ws, &["add", "--module", "m", "--no-verify"]);
    let newer = newer["record"].as_str().unwrap().to_string();
    napl_json(ws, &["commit", "--staged", &newer]);
    let report = bare_commit(cwd, commit);
    (report, older)
}

#[cfg(unix)]
#[test]
fn a_stale_record_comes_with_the_command_that_drops_it_alone() {
    let (_scratch, ws) = workspace("drop-stale", &["m", "k"]);
    let (report, older) = a_stale_record(&ws, &ws, &["commit"]);
    let outcome = &report["outcomes"][0];
    assert_eq!(outcome["record"], json!(older), "{report}");
    assert_eq!(outcome["outcome"], json!("base-output-changed"), "{report}");
    let command = outcome["dropCommand"].as_str().unwrap().to_string();
    assert_eq!(command, format!("napl commit --staged {older} --drop"));

    write(&ws.join("c/src/k.rs"), "pub fn k() {}\n");
    let other = napl_json(&ws, &["add", "c/src/k.rs", "--module", "k"]);
    let other = other["record"].as_str().unwrap().to_string();
    let head_before = head(&ws);

    let dropped = run_printed(&ws, &command);
    assert_eq!(dropped["dropped"], json!(older), "{dropped}");
    assert_eq!(dropped["module"], json!("m"));
    assert!(!ws.join(&older).exists());
    assert!(ws.join(&other).join("record.json").is_file());
    assert_eq!(head(&ws), head_before);
    assert_eq!(read(&ws.join("c/src/m.rs")), "pub fn m() { /* newer */ }\n");

    let committed = napl_json(&ws, &["commit"]);
    assert_eq!(
        committed["outcomes"][0]["module"],
        json!("k"),
        "{committed}"
    );
    assert!(committed["outcomes"][0].get("dropCommand").is_none());
    let empty = napl_json(&ws, &["commit"]);
    assert_eq!(empty["stagedRecords"], json!(0), "{empty}");

    let (code, refused) = answer(&ws, &["commit", "--drop"]);
    assert_eq!(code, 2, "{refused}");
    let (code, refused) = answer(&ws, &["commit", "--staged", &older, "--drop"]);
    assert_eq!(code, 21, "{refused}");
    let (code, refused) = answer(&ws, &["commit", "--staged", ".napl/staging/..", "--drop"]);
    assert_eq!(code, 21, "{refused}");
    assert!(ws.join(".napl/store").exists());

    write(&ws.join("c/src/k.rs"), "pub fn k() { /* again */ }\n");
    let again = napl_json(&ws, &["add", "--module", "k", "--no-verify"]);
    let again = ws.join(again["record"].as_str().unwrap());
    let spelled = again.to_string_lossy().into_owned();
    let dropped = bare_commit(
        &ws,
        &["commit", "--workspace", ".", "--staged", &spelled, "--drop"],
    );
    assert_eq!(dropped["outcome"], json!("success"), "{dropped}");
    assert!(!again.exists(), "an answered drop has dropped the record");
}

#[cfg(unix)]
#[test]
fn the_printed_drop_command_keeps_the_workspace_the_caller_named() {
    let scratch = scratch("drop quoted");
    let ws = scratch.root.join("a ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    prompt(&ws, "c", "m", "");
    let elsewhere = scratch.root.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let named = ws.to_string_lossy().into_owned();

    let (report, older) = a_stale_record(&ws, &elsewhere, &["commit", "--workspace", &named]);
    let command = report["outcomes"][0]["dropCommand"].as_str().unwrap();
    assert!(
        command.ends_with(&format!(" --workspace '{named}'")),
        "{command}"
    );
    run_printed(&elsewhere, command);
    assert!(!ws.join(&older).exists());
}

#[test]
fn a_map_that_says_edits_only_adds() {
    let (_scratch, ws) = two_modules("edits-true");
    let added = claim(A_FILE, (1, 1), "a second sentence");

    let only = map(&ws, "a", "edits: true\n", std::slice::from_ref(&added));
    let staged_answer = napl_json(&ws, &["add", "--module", "a", "--attribution", &only]);
    assert!(
        staged_answer.get("droppedClaims").is_none(),
        "{staged_answer}"
    );
    napl_json(&ws, &["commit"]);
    let recorded = view(&ws, "a");
    for note in ["\"a\"", "\"shared\"", "\"a second sentence\""] {
        assert!(recorded.contains(note), "{note}: {recorded}");
    }
    assert!(!recorded.contains("edits"), "{recorded}");

    write(&ws.join(SHARED), "pub fn shared() { 2; }\n");
    let (code, refused) = answer(&ws, &["add", "--module", "a", "--attribution", &only]);
    assert_eq!(code, 20, "a listed claim has to be named: {refused}");
    assert_eq!(refused["claimsLeftOut"], json!([1]), "{refused}");
    write(&ws.join(SHARED), "pub fn shared() {}\n");

    let whole = map(&ws, "a", "edits: false\n", std::slice::from_ref(&added));
    napl_json(&ws, &["add", "--module", "a", "--attribution", &whole]);
    napl_json(&ws, &["commit"]);
    let recorded = view(&ws, "a");
    assert!(
        !recorded.contains("\"shared\""),
        "read as today: {recorded}"
    );

    let help = napl_json(&ws, &["help", "add"]);
    let fields = help["attributionMap"]["fields"].as_array().unwrap();
    assert!(
        fields.iter().any(|field| field["name"] == json!("edits")),
        "{help}"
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
fn two_histories_that_each_gave_the_file_away_still_merge() {
    let (scratch, ours) = workspace("take-merged", &["a", "y", "z"]);
    write(&ours.join(A_FILE), "pub fn a() {}\n");
    write(&ours.join(SHARED), "pub fn shared() {}\n");
    record(&ours, "a", &[A_FILE, SHARED]);
    let theirs = scratch.root.join("theirs");
    copy_tree(&ours, &theirs);
    for (ws, module) in [(&ours, "y"), (&theirs, "z")] {
        napl_json(ws, &["add", SHARED, "--module", module, "--take"]);
        napl_json(ws, &["commit"]);
    }
    copy_tree(
        &theirs.join(".napl/store/objects"),
        &ours.join(".napl/store/objects"),
    );
    let other = head(&theirs).unwrap();
    let merged = napl_json(&ours, &["merge", "--repair-head", "--theirs", &other]);
    assert_eq!(
        merged["heldTwice"],
        json!([{
            "heldBy": [{ "module": "y", "target": "rust" }, { "module": "z", "target": "rust" }],
            "path": SHARED,
        }]),
        "{merged}"
    );
    healthy(&ours);
    assert_eq!(holders(&ours, &head(&ours).unwrap(), SHARED), ["y", "z"]);

    napl_json(&ours, &["add", SHARED, "--module", "y", "--take"]);
    napl_json(&ours, &["commit"]);
    assert_eq!(holders(&ours, &head(&ours).unwrap(), SHARED), ["y"]);
    healthy(&ours);
    nothing_pending(&ours);
}
