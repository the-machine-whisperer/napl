//! The wave-7 amendment, end to end against the real binary.
//!
//! Every contract here is about honesty in what a caller reads back: a target
//! lint whose exit code carries the syntax verdict, an empty bare commit that
//! teaches instead of trapping, capture verbs that spell the sequence which
//! advances the baseline, blame that admits it read committed bytes, and a
//! transport refusal that names each claim by index and by its own prose.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{scratch, write, Scratch};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_napl");

fn run(cwd: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(BIN)
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("the napl binary runs");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The same driver with content on stdin, which is where `napl write` reads the
/// bytes it applies.
fn run_stdin(cwd: &Path, args: &[&str], stdin: &str) -> (i32, String, String) {
    use std::io::Write;
    let mut child = Command::new(BIN)
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the napl binary runs");
    let written = child
        .stdin
        .as_mut()
        .expect("stdin is piped")
        .write_all(stdin.as_bytes());
    let refused_unread = |err: &std::io::Error| err.kind() == std::io::ErrorKind::BrokenPipe;
    assert!(
        written.as_ref().err().is_none_or(refused_unread),
        "{written:?}"
    );
    let out = child.wait_with_output().expect("the binary exits");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn json(text: &str) -> Value {
    serde_json::from_str(text)
        .unwrap_or_else(|e| panic!("expected canonical JSON, got {text:?}: {e}"))
}

fn fresh(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let (code, _, err) = run(&ws, &["init"]);
    assert_eq!(code, 0, "{err}");
    (scratch, ws)
}

fn add_and_commit(ws: &Path, module: &str) {
    let (code, out, err) = run(ws, &["add", "--module", module]);
    assert_eq!(code, 0, "add of {module} failed: {err}{out}");
    let record = json(&out)["record"].as_str().unwrap().to_string();
    let (code, out, err) = run(ws, &["commit", "--staged", &record]);
    assert_eq!(code, 0, "commit of {module} failed: {err}{out}");
}

/// A committed one-module workspace whose prompt declares its own root, so the
/// graph scope has its prerequisite and the source scope can be judged alone.
fn committed_base_with(label: &str, map: Option<&str>) -> (Scratch, PathBuf) {
    let (scratch, ws) = fresh(label);
    write(
        &ws.join("crates/base/base.napl"),
        "---\nmodule: base\ndeps: []\nroots: [base]\ntargets: [rust]\n---\n# base\n\nBase exposes one function.\n\n## details\n\nMore prose about base.\n",
    );
    write(
        &ws.join("crates/base/src/api.rs"),
        "pub fn one() -> u32 {\n    1\n}\n\n// tail\n",
    );
    match map {
        None => add_and_commit(&ws, "base"),
        Some(text) => {
            let path = scratch.root.join(format!("{label}-map.yaml"));
            write(&path, text);
            let (code, out, err) = run(
                &ws,
                &[
                    "add",
                    "--module",
                    "base",
                    "--attribution",
                    path.to_str().unwrap(),
                ],
            );
            assert_eq!(code, 0, "the fixture stages: {err}{out}");
            let record = json(&out)["record"].as_str().unwrap().to_string();
            let (code, out, err) = run(&ws, &["commit", "--staged", &record]);
            assert_eq!(code, 0, "the fixture commits: {err}{out}");
        }
    }
    (scratch, ws)
}

fn committed_base(label: &str) -> (Scratch, PathBuf) {
    committed_base_with(label, None)
}

/// The prompt beside `.napl`, whose placement root is the EMPTY workspace
/// relative path. Every seat that resolves a working-tree path back to its
/// owning module has to join through the path grammar there.
fn committed_root_workspace(label: &str) -> (Scratch, PathBuf) {
    let (scratch, ws) = fresh(label);
    write(
        &ws.join("tiny.napl"),
        "---\nmodule: tiny\ndeps: []\nroots: [tiny]\ntargets: [rust]\n---\nImplement pub fn add_one.\n",
    );
    write(
        &ws.join("src/tiny.rs"),
        "pub fn add_one(n: u32) -> u32 {\n    n + 1\n}\n",
    );
    add_and_commit(&ws, "tiny");
    (scratch, ws)
}

/// Source syntax findings are facts, not proposals. A target scan carrying any
/// finding exits 1 so automation can never read broken source as success, and a
/// clean scan exits 0.
#[test]
fn lint_of_a_target_exits_nonzero_on_source_findings_and_zero_when_clean() {
    let (_scratch, ws) = committed_base("lint-exit");

    let (code, out, err) = run(&ws, &["lint", "rust"]);
    assert_eq!(code, 0, "a clean scan exits zero: {err}{out}");
    assert_eq!(
        json(&out)["sourceSyntax"]["findings"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    write(
        &ws.join("crates/base/src/api.rs"),
        "pub fn one() -> u32 {\n    1\n}\n\npub fn ( broken {{{\n",
    );
    let (code, out, err) = run(&ws, &["lint", "rust"]);
    assert_eq!(code, 1, "a finding is a fact, so the scan exits one: {err}{out}");
    let payload = json(&out);
    assert_eq!(
        payload["sourceSyntax"]["findings"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "{out}"
    );
    assert_eq!(payload["sourceSyntax"]["scope"], "source syntax");
    assert_eq!(
        payload["scope"], "graph",
        "the graph scope still names itself and stays advisory: {out}"
    );
}

/// The same verdict at the empty placement root, where the scan has to resolve
/// its files through the path grammar rather than an interpolated separator.
#[test]
fn the_target_lint_exit_code_holds_at_the_empty_placement_root() {
    let (_scratch, ws) = committed_root_workspace("lint-exit-root");

    let (code, out, err) = run(&ws, &["lint", "rust"]);
    assert_eq!(code, 0, "{err}{out}");
    assert!(
        json(&out)["sourceSyntax"]["filesScanned"]
            .as_u64()
            .unwrap()
            >= 1,
        "the scan actually read a root-level file: {out}"
    );

    write(&ws.join("src/tiny.rs"), "pub fn ( broken {{{\n");
    let (code, out, err) = run(&ws, &["lint", "rust"]);
    assert_eq!(code, 1, "{err}{out}");
    let findings = json(&out)["sourceSyntax"]["findings"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(findings.len(), 1, "{out}");
    assert_eq!(findings[0]["file"], "src/tiny.rs");
}

/// A bare commit that finds nothing staged names that zero records were staged,
/// and names every drifted module beside the exact `napl add` that stages it.
#[test]
fn a_bare_commit_with_nothing_staged_names_the_drifted_modules_and_their_add_commands() {
    let (_scratch, ws) = committed_base("empty-commit");

    write(
        &ws.join("crates/base/src/api.rs"),
        "pub fn one() -> u32 {\n    2\n}\n\n// tail\n",
    );

    let (code, out, err) = run(&ws, &["commit"]);
    assert_eq!(code, 0, "an empty commit is not a failure: {err}{out}");
    let payload = json(&out);
    assert_eq!(payload["installed"], 0);
    assert_eq!(
        payload["stagedRecords"], 0,
        "the payload names that zero records were staged: {out}"
    );
    let drifted = payload["driftedModules"].as_array().unwrap();
    assert_eq!(drifted.len(), 1, "one module drifted: {out}");
    assert_eq!(drifted[0]["module"], "base");
    assert_eq!(drifted[0]["addCommand"], "napl add --module base");
    assert_eq!(
        drifted[0]["driftedPaths"][0], "crates/base/src/api.rs",
        "{out}"
    );
    assert!(
        payload["detail"].as_str().unwrap().contains("zero records"),
        "the detail says it plainly: {out}"
    );

    let (code, out, err) = run(&ws, &["add", "--module", "base"]);
    assert_eq!(code, 0, "{err}{out}");
    let (code, out, err) = run(&ws, &["commit"]);
    assert_eq!(code, 0, "{err}{out}");
    assert_eq!(json(&out)["installed"], 1, "{out}");

    let (code, out, err) = run(&ws, &["commit"]);
    assert_eq!(code, 0, "{err}{out}");
    let payload = json(&out);
    assert_eq!(payload["stagedRecords"], 0);
    assert!(
        payload["driftedModules"].as_array().unwrap().is_empty(),
        "nothing drifts once the named command ran: {out}"
    );
}

/// Applying a file and advancing the committed baseline are different acts, so
/// both verbs name both commands in order, referenced apply and plain alike.
#[test]
fn verb_success_payloads_spell_the_add_then_commit_sequence() {
    let (_scratch, ws) = committed_base("verb-sequence");

    let (code, out, err) = run_stdin(
        &ws,
        &["write", "crates/base/src/api.rs"],
        "pub fn one() -> u32 {\n    1\n}\n\npub fn two() -> u32 {\n    2\n}\n",
    );
    assert_eq!(code, 0, "{err}{out}");
    let payload = json(&out);
    assert_eq!(payload["applied"], true);
    assert_names_add_then_commit(&payload, &out);

    let (code, out, err) = run(
        &ws,
        &[
            "edit",
            "crates/base/src/api.rs",
            "--old-string",
            "    2\n",
            "--new-string",
            "    3\n",
            "--ref",
            "{\"module\": \"base\", \"file\": \"crates/base/src/api.rs\", \"lines\": [5, 7], \"promptLines\": [1, 3], \"direction\": \"prompt_to_code\", \"note\": \"the second function\"}",
        ],
    );
    assert_eq!(code, 0, "{err}{out}");
    let payload = json(&out);
    assert_eq!(payload["recorded"], true);
    assert_names_add_then_commit(&payload, &out);
}

/// The plain apply names the sequence at the empty placement root too, where the
/// touched path resolves to its owning module through the path grammar.
#[test]
fn the_plain_apply_sequence_names_the_module_at_the_empty_placement_root() {
    let (_scratch, ws) = committed_root_workspace("verb-sequence-root");

    let (code, out, err) = run_stdin(
        &ws,
        &["write", "src/tiny.rs"],
        "pub fn add_one(n: u32) -> u32 {\n    n + 2\n}\n",
    );
    assert_eq!(code, 0, "{err}{out}");
    let payload = json(&out);
    assert_names_add_then_commit(&payload, &out);
    assert_eq!(
        payload["nextSteps"][0], "napl add --module tiny",
        "the owning module is named, not guessed at from a prefix join: {out}"
    );
}

fn assert_names_add_then_commit(payload: &Value, raw: &str) {
    let steps: Vec<String> = payload["nextSteps"]
        .as_array()
        .unwrap_or_else(|| panic!("the payload spells the sequence: {raw}"))
        .iter()
        .map(|step| step.as_str().unwrap().to_string())
        .collect();
    assert_eq!(steps.len(), 2, "two acts in order: {raw}");
    assert!(steps[0].starts_with("napl add"), "{raw}");
    assert_eq!(steps[1], "napl commit", "{raw}");
    let detail = payload["sequence"].as_str().unwrap();
    assert!(detail.contains("napl add"), "{raw}");
    assert!(detail.contains("napl commit"), "{raw}");
}

/// Blame reads committed bytes only, and a drifted path says so, naming
/// `napl diff` as where the uncommitted change lives.
#[test]
fn blame_over_a_drifted_path_names_the_drift_and_points_at_diff() {
    let (_scratch, ws) = committed_base("blame-drift");

    let (code, out, err) = run(&ws, &["blame", "crates/base/src/api.rs"]);
    assert_eq!(code, 0, "{err}{out}");
    let payload = json(&out);
    assert_eq!(payload["tracked"], true);
    assert_eq!(
        payload["drift"], false,
        "an undrifted path carries no notice: {out}"
    );
    assert!(payload.get("driftNotice").is_none(), "{out}");

    write(
        &ws.join("crates/base/src/api.rs"),
        "pub fn one() -> u32 {\n    9\n}\n\n// tail\n",
    );
    let (code, out, err) = run(&ws, &["blame", "crates/base/src/api.rs"]);
    assert_eq!(code, 0, "{err}{out}");
    let payload = json(&out);
    assert_eq!(payload["drift"], true, "{out}");
    assert_eq!(payload["driftInspect"], "napl diff", "{out}");
    assert!(
        payload["driftNotice"].as_str().unwrap().contains("napl diff"),
        "the notice names where the uncommitted change lives: {out}"
    );
    let lines = payload["lines"].as_array().unwrap();
    assert!(
        !lines.is_empty(),
        "the ancestry is still served, over the committed bytes: {out}"
    );
    assert_eq!(
        lines[1]["text"], "    1",
        "the ancestry is the committed content, not the working tree: {out}"
    );
}

/// Each listed claim carries its index in the recorded map and its note
/// verbatim, so an affirmation is written against named prose rather than
/// positional trust or a separate query join.
#[test]
fn a_transport_refusal_lists_each_claim_with_its_map_index_and_note() {
    let (_scratch, ws) = committed_base_with(
        "refusal-index",
        Some(
            "module: \"base\"\ntarget: \"rust\"\nstale: false\nentries:\n  - promptLines:\n      - 1\n      - 3\n    file: \"crates/base/src/api.rs\"\n    lines:\n      - 1\n      - 3\n    note: \"the first block describes the one function\"\n",
        ),
    );

    write(
        &ws.join("crates/base/src/api.rs"),
        "pub fn renamed(input: u32) -> u32 {\n    input + 41\n}\n\n// tail\n",
    );

    let (code, out, err) = run(&ws, &["add", "--module", "base"]);
    assert_ne!(code, 0, "an unproven claim refuses: {err}{out}");
    let payload = json(&out);
    assert_eq!(payload["outcome"], "invalid-candidate");
    let listed = payload["listedClaims"].as_array().unwrap();
    assert_eq!(listed.len(), 1, "{out}");
    assert_eq!(listed[0]["index"], 0, "the claim names its map index: {out}");
    assert_eq!(
        listed[0]["note"], "the first block describes the one function",
        "the note is carried verbatim: {out}"
    );
    assert!(
        payload["detail"].as_str().unwrap().contains("note"),
        "the sentence beside the listing says the note is there: {out}"
    );
}
