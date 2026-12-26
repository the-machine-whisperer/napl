//! The porcelain additions: `napl init`, `napl watch`, and `napl q`.

mod common;

use common::{commit_ok, napl, napl_source, rust_candidate, scratch, write};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const BASE_LIB: &str = "pub fn greet() -> &'static str { \"hi\" }\n";

fn two_modules(label: &str) -> (common::Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    napl_source(&ws, "leaf", &[], "The leaf.");
    napl_source(&ws, "consumer", &["leaf"], "The consumer.");
    (scratch, ws)
}

/// A byte snapshot of every file under the store.
fn store_snapshot(ws: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    collect(
        &ws.join(".napl").join("store"),
        &ws.join(".napl").join("store"),
        &mut out,
    );
    out
}

fn collect(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(root, &path, out);
        } else if let Ok(bytes) = std::fs::read(&path) {
            let key = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            out.insert(key, bytes);
        }
    }
}

#[test]
fn init_in_an_empty_directory_creates_the_store_skeleton_with_no_head() {
    let scratch = scratch("init-empty");
    let dir = scratch.root.join("fresh");
    std::fs::create_dir_all(&dir).unwrap();

    let result = napl(&dir, &["init"]);
    assert_eq!(result.exit_code, 0);
    let payload: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(payload["outcome"], json!("initialized"));
    assert_eq!(
        payload["created"],
        json!([".napl/store", ".napl/requires.json"])
    );
    assert!(
        dir.join(".napl/store/objects").is_dir(),
        "store skeleton exists"
    );
    assert!(!dir.join(".napl/store/HEAD").exists(), "no head is written");
}

#[test]
fn init_in_an_existing_workspace_changes_nothing_and_says_so() {
    let scratch = scratch("init-existing");
    let dir = scratch.root.join("ws");
    std::fs::create_dir_all(&dir).unwrap();
    napl(&dir, &["init"]);
    let before = store_snapshot(&dir);

    let again = napl(&dir, &["init"]);
    assert_eq!(again.exit_code, 0);
    let payload: serde_json::Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(payload["outcome"], json!("already_initialized"));
    assert_eq!(payload["changed"], json!([]));
    assert_eq!(store_snapshot(&dir), before, "store bytes are untouched");
}

#[test]
fn init_never_overwrites_an_existing_store_with_commits() {
    let (scratch, ws) = two_modules("init-commits");
    let candidate = rust_candidate(&scratch, "leaf", "leaf", BASE_LIB);
    commit_ok(&scratch, &ws, "leaf", "leaf", &candidate);
    let before = store_snapshot(&ws);

    let again = napl(&ws, &["init"]);
    assert_eq!(again.exit_code, 0);
    let payload: serde_json::Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(payload["outcome"], json!("already_initialized"));
    assert_eq!(
        store_snapshot(&ws),
        before,
        "committed store bytes are unchanged"
    );
}

/// A bare `napl q`: the verb with nothing where its expression belongs, either
/// the end of the line or a switch taking the operand's place.
fn spells_a_bare_napl_q(line: &str) -> bool {
    const VERB: &str = "napl q";
    let mut rest = line;
    while let Some(at) = rest.find(VERB) {
        rest = &rest[at + VERB.len()..];
        let bare = match rest.chars().next() {
            None => true,
            Some(c) if c.is_whitespace() => match rest.trim_start().chars().next() {
                None => true,
                Some(first) => first == '-',
            },
            Some(_) => false,
        };
        if bare {
            return true;
        }
    }
    false
}

/// Every command the scaffolded teaching spells is a valid invocation under the
/// live command line contract: the query example carries its expression, and a
/// bare `napl q`, which is a usage error, is spelled nowhere.
#[test]
fn scaffolded_teaching_never_spells_a_bare_napl_q() {
    let scratch = scratch("init-teaching-query");
    let dir = scratch.root.join("fresh");
    std::fs::create_dir_all(&dir).unwrap();

    let result = napl(&dir, &["init"]);
    assert_eq!(result.exit_code, 0);
    let payload: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    let next_steps = serde_json::to_string_pretty(&payload["nextSteps"]).unwrap();
    let doctrine = std::fs::read_to_string(dir.join("napl-agents.md")).unwrap();
    let claude = std::fs::read_to_string(dir.join("CLAUDE.md")).unwrap();
    let agents = std::fs::read_to_string(dir.join("AGENTS.md")).unwrap();

    for (label, text) in [
        ("napl-agents.md", doctrine.as_str()),
        ("CLAUDE.md", claude.as_str()),
        ("AGENTS.md", agents.as_str()),
        ("nextSteps", next_steps.as_str()),
    ] {
        for line in text.lines() {
            assert!(
                !spells_a_bare_napl_q(line),
                "{label} spells a bare napl q, which is a usage error: {line:?}"
            );
        }
    }

    assert!(
        doctrine.contains("napl q '.' --working-tree"),
        "the working-tree query example carries an expression: {doctrine}"
    );
}

/// A fresh git repository of this test's own, never this checkout: every case
/// below reads and writes repository files, so nothing may depend on the
/// repository the suite happens to run inside.
///
/// It is laid out by hand rather than by a library, for the same reason the
/// toolchain reads it by hand: what makes a directory a repository, as far as
/// anything here is concerned, is the `.git` entry and the refs beneath it.
fn git_repo(scratch: &common::Scratch, label: &str) -> PathBuf {
    let dir = scratch.root.join(label);
    std::fs::create_dir_all(dir.join(".git/refs/heads")).unwrap();
    std::fs::create_dir_all(dir.join(".git/objects")).unwrap();
    std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    dir
}

/// What git itself resolves for a path under the written attributes.
///
/// The assertion that matters is not the text of a line but the behaviour it
/// buys, so this asks git rather than a regex: an object's name is the hash of
/// its exact bytes, and a path that resolves as text would be eol-converted on
/// checkout and corrupted against its own name.
fn check_attr(dir: &Path, attribute: &str, path: &str) -> String {
    let out = std::process::Command::new("git")
        .args(["check-attr", attribute, "--", path])
        .current_dir(dir)
        .output()
        .expect("git check-attr runs");
    assert!(out.status.success(), "git check-attr failed for {path}");
    String::from_utf8(out.stdout)
        .expect("check-attr speaks utf8")
        .rsplit(':')
        .next()
        .expect("check-attr prints a value")
        .trim()
        .to_string()
}

#[test]
fn init_inside_a_git_repository_writes_the_gitattributes_store_lines_where_none_exists() {
    let scratch = scratch("init-gitattributes-absent");
    let dir = git_repo(&scratch, "repo");

    let result = napl(&dir, &["init"]);
    assert_eq!(result.exit_code, 0);
    let payload: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();

    let attributes = dir.join(".gitattributes");
    assert!(
        attributes.exists(),
        "the file is written where none existed"
    );
    assert_eq!(payload["gitattributes"]["written"], json!(true));

    let body = std::fs::read_to_string(&attributes).unwrap();
    let lines: Vec<&str> = body.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(lines.len(), 5, "five lines, no more: {body}");
    assert!(
        lines[0].starts_with(".napl/store/objects/**"),
        "one glob covers the objects and the packs beneath them: {body}"
    );
    assert!(
        lines[1].starts_with(".napl/store/HEAD"),
        "the pointer is named beside them: {body}"
    );
    assert_eq!(
        lines[2], ".napl/store/notes/** -text",
        "the notes take never-text and nothing else: {body}"
    );
    assert_eq!(
        lines[3], ".napl/attribution/*.yaml -text",
        "and so do the attribution records: {body}"
    );
    assert_eq!(
        lines[4], ".napl/store/proposals/** -text",
        "and the approved proposal refs: {body}"
    );
}

#[test]
fn the_written_attributes_make_every_store_path_resolve_as_never_text() {
    let scratch = scratch("init-gitattributes-effect");
    let dir = git_repo(&scratch, "repo");
    assert_eq!(napl(&dir, &["init"]).exit_code, 0);

    for path in [
        ".napl/store/objects/aa/bbccddeeff",
        ".napl/store/objects/pack/pack-aabbcc.naplpack",
        ".napl/store/objects/pack/pack-aabbcc.idx",
        ".napl/store/HEAD",
        ".napl/store/notes/abcdef.json",
        ".napl/attribution/leaf.yaml",
        ".napl/store/proposals/p-0123",
    ] {
        assert_eq!(
            check_attr(&dir, "text", path),
            "unset",
            "an eol-converting checkout of {path} would rewrite bytes a name depends on"
        );
    }
    for path in [
        ".napl/store/objects/aa/bbccddeeff",
        ".napl/store/objects/pack/pack-aabbcc.naplpack",
        ".napl/store/HEAD",
    ] {
        assert_eq!(
            check_attr(&dir, "diff", path),
            "unset",
            "and {path} stays out of the diff"
        );
    }
    for path in [
        ".napl/store/notes/abcdef.json",
        ".napl/attribution/leaf.yaml",
    ] {
        assert_ne!(
            check_attr(&dir, "diff", path),
            "unset",
            "but {path} keeps its diff, because reading it is what it is for"
        );
    }
    assert_eq!(
        check_attr(
            &dir,
            "linguist-generated",
            ".napl/store/objects/aa/bbccddeeff"
        ),
        "set",
        "the objects are marked generated"
    );
}

#[test]
fn init_leaves_an_existing_gitattributes_alone_and_prints_the_lines_to_add() {
    let scratch = scratch("init-gitattributes-present");
    let dir = git_repo(&scratch, "repo");
    let attributes = dir.join(".gitattributes");
    let mine = "*.md text\n";
    std::fs::write(&attributes, mine).unwrap();

    let result = napl(&dir, &["init"]);
    assert_eq!(result.exit_code, 0);
    let payload: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();

    assert_eq!(
        std::fs::read_to_string(&attributes).unwrap(),
        mine,
        "the user's bytes are unchanged"
    );
    assert_eq!(payload["gitattributes"]["written"], json!(false));
    let lines = payload["gitattributes"]["lines"]
        .as_array()
        .expect("the payload prints the lines to add");
    assert_eq!(lines.len(), 5, "every line is printed: {lines:?}");
    let printed: Vec<&str> = lines.iter().map(|line| line.as_str().unwrap()).collect();
    assert!(
        printed[0].contains("-text") && printed[0].contains("linguist-generated"),
        "the objects line marks them never-text and generated: {printed:?}"
    );
    assert!(
        printed[1].contains(".napl/store/HEAD") && printed[1].contains("binary"),
        "the pointer line marks HEAD binary: {printed:?}"
    );
    for line in &printed[2..] {
        assert!(
            line.ends_with(" -text"),
            "and the record lines take never-text alone, keeping their diffs: {printed:?}"
        );
    }
}

#[test]
fn init_outside_a_git_repository_scaffolds_no_hook_and_teaches_no_git_rules() {
    let scratch = scratch("init-no-repo");
    let dir = scratch.root.join("fresh");
    std::fs::create_dir_all(&dir).unwrap();

    let result = napl(&dir, &["init"]);
    assert_eq!(result.exit_code, 0);
    let payload: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();

    assert!(
        !dir.join(".git/hooks/pre-push").exists(),
        "no hook is written where there is no repository"
    );
    assert!(
        !dir.join(".gitattributes").exists(),
        "and no gitattributes either"
    );
    assert!(
        payload.get("gitattributes").is_none(),
        "the payload carries no git teaching at all"
    );
    let rendered = String::from_utf8(result.stdout.clone()).unwrap();
    assert!(
        !rendered.contains("napl-store"),
        "nothing in the payload mentions the retired store branch: {rendered}"
    );
}

#[test]
fn watch_recompiles_when_a_prompt_changes_and_publishes_nothing_semantic() {
    let (_scratch, ws) = two_modules("watch-recompile");
    let before = store_snapshot(&ws);

    let (digest, output) = napl::watch::poll(&ws, "");
    assert!(output.is_some(), "the first observation recompiles");
    let value = output.unwrap();
    assert!(
        value.get("waves").is_some(),
        "the emitted value is a compile artifact"
    );
    assert!(value.get("diagnostic").is_none());

    let (same_digest, again) = napl::watch::poll(&ws, &digest);
    assert_eq!(same_digest, digest);
    assert!(again.is_none(), "identical bytes produce no recompile");

    napl_source(&ws, "leaf", &[], "The leaf, reworded.");
    let (moved, changed) = napl::watch::poll(&ws, &digest);
    assert_ne!(moved, digest, "the content digest moved");
    assert!(changed.is_some(), "the change recompiles");

    assert_eq!(
        store_snapshot(&ws),
        before,
        "watch publishes no semantic state"
    );
}

#[test]
fn watch_survives_a_malformed_prompt_and_reports_it_instead_of_dying() {
    let (_scratch, ws) = two_modules("watch-malformed");
    write(
        &ws.join("crates/leaf/leaf.napl"),
        "---\nmodule: leaf\ndeps: [\ntargets: [rust]\n---\nbroken.\n",
    );

    let (_digest, output) = napl::watch::poll(&ws, "");
    let value = output.expect("a malformed workspace still produces output");
    assert_eq!(
        value["watch"],
        json!("diagnostic"),
        "the failure is a diagnostic"
    );
    assert!(
        value["diagnostic"].is_string(),
        "the diagnostic carries detail"
    );
}
