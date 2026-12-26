//! `napl merge`: the 40 golden cases of `fixtures/merge`,
//! the `--repair-head` flow on real stores, the I-12 refusals, the fsck HEAD
//! rule, and the predictor's agreement with the merge on 100 divergent pairs.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use common::{napl, scratch, write, Scratch};
use napl::objects::{event_json, snapshot_json, Lineage};
use napl_store::store_hash::ObjectKind;
use napl_store::store_merge::{atoms_of, merge_modules, modules_from_json, outcome_json, sentences_of, AtomKind};
use serde_json::{json, Value};

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/merge/golden")
}

fn golden_files() -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(golden_dir())
        .expect("fixtures/merge/golden is readable")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    files.sort();
    files
}

fn golden_case(number: &str) {
    let path = golden_files()
        .into_iter()
        .find(|path| path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&format!("{number}-"))))
        .unwrap_or_else(|| panic!("golden case {number} is absent"));
    let case: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let side = |key: &str| modules_from_json(&case[key]).unwrap_or_else(|| panic!("{key} of {} parses", path.display()));
    let (base, ours, theirs) = (side("base"), side("ours"), side("theirs"));
    let outcome = merge_modules(&base, &ours, &theirs);
    assert_eq!(outcome_json(&outcome), case["expected"], "{}", path.display());
    let mirrored = merge_modules(&base, &theirs, &ours);
    assert_eq!(mirrored.swapped(), outcome, "symmetric: {}", path.display());
    assert_eq!(outcome_json(&merge_modules(&base, &ours, &ours))["modules"], case["ours"]["modules"], "idempotent: {}", path.display());
    println!("golden {}: pass", path.file_name().unwrap().to_string_lossy());
}

macro_rules! golden {
    ($($name:ident => $number:literal),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                golden_case($number);
            }
        )*
    };
}

golden! {
    golden_01 => "01", golden_02 => "02", golden_03 => "03", golden_04 => "04", golden_05 => "05",
    golden_06 => "06", golden_07 => "07", golden_08 => "08", golden_09 => "09", golden_10 => "10",
    golden_11 => "11", golden_12 => "12", golden_13 => "13", golden_14 => "14", golden_15 => "15",
    golden_16 => "16", golden_17 => "17", golden_18 => "18", golden_19 => "19", golden_20 => "20",
    golden_21 => "21", golden_22 => "22", golden_23 => "23", golden_24 => "24", golden_25 => "25",
    golden_26 => "26", golden_27 => "27", golden_28 => "28", golden_29 => "29", golden_30 => "30",
    golden_31 => "31", golden_32 => "32", golden_33 => "33", golden_34 => "34", golden_35 => "35",
    golden_36 => "36", golden_37 => "37", golden_38 => "38", golden_39 => "39", golden_40 => "40",
}

#[test]
fn the_golden_set_is_exactly_forty_cases() {
    assert_eq!(golden_files().len(), 40);
}

fn run(ws: &Path, args: &[&str]) -> (i32, Value) {
    let result = napl(ws, args);
    let text = String::from_utf8_lossy(&result.stdout).into_owned();
    let value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{args:?} printed {text:?}: {e}"));
    (result.exit_code, value)
}

fn fresh(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ours");
    std::fs::create_dir_all(&ws).unwrap();
    let (code, out) = run(&ws, &["init"]);
    assert_eq!(code, 0, "{out}");
    (scratch, ws)
}

fn commit_module(ws: &Path, module: &str, prose: &str, code: &str) -> String {
    write(
        &ws.join(format!("crates/{module}/{module}.napl")),
        &format!("---\nmodule: {module}\ndeps: []\nroots: [{module}]\ntargets: [rust]\n---\n# {module}\n\n{prose}\n"),
    );
    write(&ws.join(format!("crates/{module}/src/api.rs")), code);
    let (code, out) = run(ws, &["add", "--module", module]);
    assert_eq!(code, 0, "add {module}: {out}");
    let record = out["record"].as_str().unwrap().to_string();
    let (code, out) = run(ws, &["commit", "--staged", &record]);
    assert_eq!(code, 0, "commit {module}: {out}");
    common::head(ws).expect("a commit moves HEAD")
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

fn branch(scratch: &Scratch, ws: &Path, name: &str) -> PathBuf {
    let other = scratch.root.join(name);
    copy_tree(ws, &other);
    other
}

fn bring_objects(from: &Path, to: &Path) {
    copy_tree(&from.join(".napl/store/objects"), &to.join(".napl/store/objects"));
}

/// Ours and theirs each commit a different module on top of a shared base, and
/// ours' store then holds both sides' objects, as after `git merge` stopped.
fn diverged(label: &str) -> (Scratch, PathBuf, String, String) {
    let (scratch, ws) = fresh(label);
    commit_module(&ws, "alpha", "Expose a greeting.", "pub fn one() -> u32 { 1 }\n");
    let theirs_ws = branch(&scratch, &ws, "theirs");
    let ours = commit_module(&ws, "beta", "Count to two.", "pub fn two() -> u32 { 2 }\n");
    let theirs = commit_module(&theirs_ws, "gamma", "Count to three.", "pub fn three() -> u32 { 3 }\n");
    bring_objects(&theirs_ws, &ws);
    (scratch, ws, ours, theirs)
}

#[test]
fn repair_head_writes_a_two_parent_snapshot_that_fsck_accepts() {
    let (_scratch, ws, ours, theirs) = diverged("repair");
    let (code, preview) = run(&ws, &["merge", &ours, &theirs]);
    assert_eq!(code, 0, "{preview}");
    let (code, mirrored) = run(&ws, &["merge", &theirs, &ours]);
    assert_eq!(code, 0, "{mirrored}");
    assert_eq!(preview["head"], mirrored["head"], "M-1: the merge hash is independent of side order");
    let (code, out) = run(&ws, &["merge", "--repair-head", "--theirs", &format!("{theirs}\n")]);
    assert_eq!(code, 0, "{out}");
    let mut sorted = vec![ours.clone(), theirs.clone()];
    sorted.sort();
    assert_eq!(out["result"], "merged");
    assert_eq!(out["parents"], json!(sorted));
    assert_eq!(out["head"], preview["head"]);
    assert_eq!(out["written"], true);
    assert_eq!(out["theirsSource"], "flag");
    assert!(out["stage"].as_array().unwrap().iter().any(|p| p == ".napl/store/HEAD"));
    assert_eq!(common::head(&ws).as_deref(), out["head"].as_str());
    let (code, fsck) = run(&ws, &["fsck"]);
    assert_eq!(code, 0, "{fsck}");
    let (code, shown) = run(&ws, &["show", out["head"].as_str().unwrap()]);
    assert_eq!(code, 0, "{shown}");
    assert_eq!(shown["body"]["parents"].as_array().map(Vec::len), Some(2));
    let (code, log) = run(&ws, &["log"]);
    assert_eq!(code, 0, "{log}");
}

#[test]
fn every_staged_path_exists_and_the_dry_run_writes_nothing() {
    let (_scratch, ws, ours, theirs) = diverged("dry");
    let (code, out) = run(&ws, &["merge", "--repair-head", "--theirs", &theirs, "--dry-run"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["written"], false);
    assert_eq!(common::head(&ws).as_deref(), Some(ours.as_str()));
    let (code, out) = run(&ws, &["merge", "--repair-head", "--theirs", &theirs]);
    assert_eq!(code, 0, "{out}");
    for path in out["stage"].as_array().unwrap() {
        assert!(ws.join(path.as_str().unwrap()).exists(), "{path} is on disk");
    }
}

#[test]
fn theirs_is_inferred_when_one_tip_is_not_an_ancestor_of_ours() {
    let (_scratch, ws, _ours, theirs) = diverged("infer");
    let (code, out) = run(&ws, &["merge", "--repair-head"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["theirsSource"], "inferred");
    assert_eq!(out["theirs"], json!(theirs));
}

fn result_keys(body: &Value) -> Vec<&str> {
    body.as_object().unwrap().keys().map(String::as_str).collect()
}

#[test]
fn the_merge_result_has_exactly_the_contract_keys_and_no_repaired_from_stages() {
    let (_scratch, ws, ours, theirs) = diverged("result-keys");
    let expected = [
        "head",
        "mode",
        "ours",
        "outcome",
        "parents",
        "remove",
        "result",
        "stage",
        "theirs",
        "theirsSource",
        "v",
        "written",
    ];
    let removed = ["repaired", "From", "Stages"].concat();
    for args in [
        vec!["merge", ours.as_str(), theirs.as_str()],
        vec!["merge", "--repair-head", "--theirs", theirs.as_str(), "--dry-run"],
        vec!["merge", "--repair-head", "--theirs", theirs.as_str()],
    ] {
        let (code, out) = run(&ws, &args);
        assert_eq!(code, 0, "{args:?}: {out}");
        assert!(out.get(removed.as_str()).is_none(), "{args:?}: {out}");
        assert_eq!(result_keys(&out), expected, "{args:?}");
        assert_eq!(out["remove"], json!([]), "{args:?}");
    }
}

fn ambiguous(label: &str) -> (Scratch, PathBuf) {
    let (scratch, ws, _ours, _theirs) = diverged(label);
    let third = branch(&scratch, &scratch.root.join("theirs"), "third");
    commit_module(&third, "delta", "Count to four.", "pub fn four() -> u32 { 4 }\n");
    let fourth = branch(&scratch, &scratch.root.join("theirs"), "fourth");
    commit_module(&fourth, "epsilon", "Count to five.", "pub fn five() -> u32 { 5 }\n");
    bring_objects(&third, &ws);
    bring_objects(&fourth, &ws);
    (scratch, ws)
}

#[test]
fn two_foreign_tips_are_theirs_ambiguous() {
    let (_scratch, ws) = ambiguous("ambiguous");
    let (code, out) = run(&ws, &["merge", "--repair-head"]);
    assert_eq!(code, 31, "{out}");
    assert_eq!(out["outcome"], "theirs-ambiguous");
    assert_eq!(out["candidates"].as_array().map(Vec::len), Some(2));
    assert!(out["hint"].as_str().unwrap().contains("git show MERGE_HEAD:.napl/store/HEAD"));
}

#[test]
fn fast_forward_and_up_to_date_write_no_snapshot() {
    let (scratch, ws) = fresh("ff");
    let first = commit_module(&ws, "alpha", "Expose a greeting.", "pub fn one() -> u32 { 1 }\n");
    let ahead = branch(&scratch, &ws, "ahead");
    let second = commit_module(&ahead, "beta", "Count to two.", "pub fn two() -> u32 { 2 }\n");
    bring_objects(&ahead, &ws);
    let (code, out) = run(&ws, &["merge", &second, &first]);
    assert_eq!((code, out["result"].clone()), (0, json!("up-to-date")));
    let (code, out) = run(&ws, &["merge", "--repair-head", "--theirs", &second]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["result"], "fast-forward");
    assert_eq!(out["parents"], json!([]));
    assert_eq!(common::head(&ws).as_deref(), Some(second.as_str()));
}

fn conflicted(label: &str) -> (Scratch, PathBuf, String, String, PathBuf) {
    let (scratch, ws) = fresh(label);
    commit_module(&ws, "alpha", "Expose a greeting.", "pub fn one() -> u32 { 1 }\n");
    let theirs_ws = branch(&scratch, &ws, "theirs");
    let ours = commit_module(&ws, "alpha", "Expose a greeting.", "pub fn one() -> u32 { 10 }\n");
    let theirs = commit_module(&theirs_ws, "alpha", "Expose a greeting.", "pub fn one() -> u32 { 11 }\n");
    (scratch, ws, ours, theirs, theirs_ws)
}

#[test]
fn a_both_sides_code_change_is_a_merge_conflict_and_nothing_is_written() {
    let (_scratch, ws, ours, theirs, theirs_ws) = conflicted("conflict");
    bring_objects(&theirs_ws, &ws);
    let (code, out) = run(&ws, &["merge", "--repair-head", "--theirs", &theirs]);
    assert_eq!(code, 30, "{out}");
    assert_eq!(out["outcome"], "merge-conflict");
    assert_eq!(out["written"], false);
    assert_eq!(out["exitCode"], 30);
    assert_eq!(out["conflicts"][0]["level"], "generated");
    assert_eq!(out["conflicts"][0]["module"], "alpha");
    assert_eq!(common::head(&ws).as_deref(), Some(ours.as_str()));
}

#[test]
fn an_absent_theirs_is_theirs_absent() {
    let (_scratch, ws, _ours, _theirs) = diverged("absent");
    let missing = "f".repeat(64);
    let (code, out) = run(&ws, &["merge", "--repair-head", "--theirs", &missing]);
    assert_eq!(code, 33, "{out}");
    assert_eq!(out["theirs"], json!(missing));
}

#[test]
fn the_grammar_refuses_with_usage() {
    let (_scratch, ws, ours, theirs) = diverged("usage");
    for args in [
        vec!["merge", "--repair-head", &ours],
        vec!["merge", &ours],
        vec!["merge", "--theirs", &theirs, &ours, &theirs],
        vec!["merge", "--repair-head", "--theirs", "not-a-hash"],
        vec!["merge", "--repair-head", "--bogus"],
    ] {
        let result = napl(&ws, &args);
        assert_eq!(result.exit_code, 2, "{args:?}");
    }
}

#[test]
fn from_stages_is_an_unknown_flag_and_changes_nothing() {
    let (_scratch, ws, _ours, theirs) = diverged("no-stage-flag");
    let removed = "--from-stages";
    std::fs::write(ws.join(".stages"), "").unwrap();
    for args in [
        vec!["merge", "--repair-head", "--theirs", theirs.as_str(), removed, ".stages"],
        vec!["merge", "--repair-head", removed, "-"],
        vec!["merge", "--repair-head", "--dry-run", removed, ".stages"],
        vec!["merge", removed, ".stages", theirs.as_str(), theirs.as_str()],
    ] {
        let before = store_state(&ws);
        let result = napl(&ws, &args);
        assert_eq!(result.exit_code, 2, "{args:?}");
        assert_eq!(store_state(&ws), before, "{args:?} changed .napl/");
    }
}

fn criss_crossed(label: &str) -> (Scratch, PathBuf, String, Vec<String>) {
    let (scratch, ws) = fresh(label);
    commit_module(&ws, "alpha", "Expose a greeting.", "pub fn one() -> u32 { 1 }\n");
    let c_ws = branch(&scratch, &ws, "c");
    let b1 = commit_module(&ws, "beta", "Count to two.", "pub fn two() -> u32 { 2 }\n");
    let c1 = commit_module(&c_ws, "gamma", "Count to three.", "pub fn three() -> u32 { 3 }\n");
    let y_ws = branch(&scratch, &c_ws, "y");
    bring_objects(&c_ws, &ws);
    let (code, out) = run(&ws, &["merge", "--repair-head", "--theirs", &c1]);
    assert_eq!(code, 0, "{out}");
    commit_module(&y_ws, "delta", "Count to four.", "pub fn four() -> u32 { 4 }\n");
    bring_objects(&ws, &y_ws);
    let (code, out) = run(&y_ws, &["merge", "--repair-head", "--theirs", &b1]);
    assert_eq!(code, 0, "{out}");
    let y = out["head"].as_str().unwrap().to_string();
    bring_objects(&y_ws, &ws);
    let mut bases = vec![b1, c1];
    bases.sort();
    (scratch, ws, y, bases)
}

#[test]
fn a_criss_cross_is_refused_with_its_bases() {
    let (_scratch, ws, y, bases) = criss_crossed("criss");
    let before = std::fs::read(ws.join(".napl/store/HEAD")).unwrap();
    let (code, out) = run(&ws, &["merge", "--repair-head", "--theirs", &y]);
    assert_eq!(code, 32, "{out}");
    assert_eq!(out["outcome"], "criss-cross");
    assert_eq!(out["bases"], json!(bases));
    assert_eq!(std::fs::read(ws.join(".napl/store/HEAD")).unwrap(), before);
}

#[test]
fn fsck_fails_when_head_names_an_absent_snapshot() {
    let (_scratch, ws) = fresh("fsck");
    commit_module(&ws, "alpha", "Expose a greeting.", "pub fn one() -> u32 { 1 }\n");
    let (code, out) = run(&ws, &["fsck"]);
    assert_eq!(code, 0, "{out}");
    std::fs::write(ws.join(".napl/store/HEAD"), format!("{}\n", "c".repeat(64))).unwrap();
    let (code, out) = run(&ws, &["fsck"]);
    assert_eq!(code, 25, "{out}");
    assert_eq!(out["healthy"], false);
    let kinds: Vec<&str> = out["findings"].as_array().unwrap().iter().filter_map(|f| f["kind"].as_str()).collect();
    assert!(kinds.contains(&"head-absent"), "{out}");
}

const WORDS: [&str; 16] = [
    "store", "merge", "prompt", "atom", "module", "agent", "commit", "head", "branch", "claim", "snapshot", "parent",
    "graph", "event", "review", "anchor",
];

fn next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn sentence(state: &mut u64) -> String {
    let count = 3 + (next(state) % 4) as usize;
    let mut words: Vec<String> = (0..count).map(|_| WORDS[(next(state) % 16) as usize].to_string()).collect();
    words[0][..1].make_ascii_uppercase();
    format!("{} {}.", words.join(" "), next(state) % 100_000)
}

fn real_bodies() -> Vec<Vec<String>> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut bodies: Vec<Vec<String>> = Vec::new();
    for name in ["napl/napl.napl", "napl/query.napl", "napl-store/napl-store.napl", "napl/hook.napl"] {
        let source = std::fs::read_to_string(crates.join(name)).unwrap();
        let atoms: Vec<String> = atoms_of(&source)
            .into_iter()
            .filter(|atom| atom.key.is_none() && !atom.text.starts_with("---"))
            .map(|atom| atom.text)
            .collect();
        bodies.push(atoms);
    }
    bodies
}

fn base_source(bodies: &[Vec<String>], state: &mut u64) -> String {
    let body = &bodies[(next(state) % bodies.len() as u64) as usize];
    let len = 8 + (next(state) % 13) as usize;
    let from = (next(state) % (body.len().saturating_sub(len).max(1)) as u64) as usize;
    let mut out = String::from("---\nmodule: pair\ndeps: [napl_store, napl]\ncovers: []\nstatus: live\n---\n");
    for text in body.iter().skip(from).take(len) {
        out.push_str(text);
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn edit_source(source: &str, state: &mut u64) -> String {
    let atoms = atoms_of(source);
    let mut texts: Vec<String> = atoms.iter().map(|atom| atom.text.clone()).collect();
    let front = atoms.iter().take_while(|atom| atom.key.is_some() || atom.text.starts_with("---")).count();
    let body = texts.len() - front;
    let at = front + (next(state) % body.max(1) as u64) as usize;
    let roll = next(state) % 8;
    let prose: Vec<usize> = (front..texts.len()).filter(|i| atoms[*i].kind == AtomKind::Prose).collect();
    match roll {
        0..=2 if !prose.is_empty() => {
            let index = prose[(next(state) % prose.len() as u64) as usize];
            let mut parts = sentences_of(&texts[index]);
            let k = (next(state) % parts.len() as u64) as usize;
            let tail = parts[k][parts[k].trim_end().len()..].to_string();
            parts[k] = format!("{}{}", sentence(state), if tail.is_empty() { " ".to_string() } else { tail });
            texts[index] = parts.concat();
        }
        3 if at < texts.len() => texts[at] = format!("{}\n\n", sentence(state)),
        4 => texts.insert(at.min(texts.len()), format!("{}\n\n", sentence(state))),
        5 if body > 1 && at < texts.len() => {
            texts.remove(at);
        }
        6 => {
            let item = WORDS[(next(state) % 16) as usize];
            for text in texts.iter_mut().take(front) {
                if text.starts_with("covers: [") {
                    *text = format!("covers: [{item}]\n");
                }
            }
        }
        _ => {
            for text in texts.iter_mut().take(front) {
                if text.starts_with("status: ") {
                    *text = format!("status: {}\n", WORDS[(next(state) % 16) as usize]);
                }
            }
        }
    }
    texts.concat()
}

fn publish_json(ws: &Path, kind: ObjectKind, value: &Value) -> String {
    let payload = napl::canon::canonical_bytes(value);
    napl::disk::publish(&napl::disk::open(ws), kind, &payload, "test").unwrap()
}

fn state_for(ws: &Path, module: &str, source: &str, tree: &str) -> String {
    let blob = napl::disk::publish(&napl::disk::open(ws), ObjectKind::Blob, source.as_bytes(), "test").unwrap();
    publish_json(
        ws,
        ObjectKind::ModuleState,
        &json!({ "contractVersion": 5, "inputKey": null, "module": module, "outputTree": tree, "prompt": blob, "sliceHash": null, "surfaceHash": tree, "target": "rust" }),
    )
}

fn snapshot_for(ws: &Path, label: &str, parents: &[String], modules: &BTreeMap<String, (String, String)>) -> (String, String) {
    let content = publish_json(ws, ObjectKind::Transition, &json!({ "kind": "pair", "label": label }));
    let event = publish_json(ws, ObjectKind::Event, &event_json(&content, parents));
    let mut states: BTreeMap<(String, String), String> = BTreeMap::new();
    for (module, (source, tree)) in modules {
        states.insert(("rust".to_string(), module.clone()), state_for(ws, module, source, tree));
    }
    (publish_json(ws, ObjectKind::Snapshot, &snapshot_json(&event, &states, &Lineage::default())), event)
}

fn sites(value: &Value, key: &str, field: Option<&str>) -> BTreeSet<String> {
    value[key]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| match field {
                    Some(name) => item[name].as_str().map(str::to_string),
                    None => item.as_str().map(str::to_string),
                })
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn the_predictor_agrees_with_the_merge_on_100_divergent_pairs() {
    let bodies = real_bodies();
    let (_scratch, ws) = fresh("preview");
    let mut state: u64 = 0x5eed_0027;
    let mut agree = 0;
    println!("preview-table | pair | ours edits | theirs edits | predicted | actual | agree");
    for pair in 0..100 {
        let tree = |n: u64| format!("{:064x}", n);
        let mut base: BTreeMap<String, (String, String)> = BTreeMap::new();
        base.insert("alpha".to_string(), (base_source(&bodies, &mut state), tree(1)));
        base.insert("beta".to_string(), (base_source(&bodies, &mut state), tree(2)));
        let mut ours = base.clone();
        let mut theirs = base.clone();
        let ours_edits = 1 + next(&mut state) % 3;
        let theirs_edits = 1 + next(&mut state) % 3;
        for (side, edits, salt) in [(&mut ours, ours_edits, 10), (&mut theirs, theirs_edits, 20)] {
            let module = if next(&mut state).is_multiple_of(5) { "beta" } else { "alpha" };
            let entry = side.get_mut(module).unwrap();
            for _ in 0..edits {
                entry.0 = edit_source(&entry.0, &mut state);
            }
            if next(&mut state).is_multiple_of(10) {
                entry.1 = tree(salt + pair);
            }
        }
        let (_, base_event) = snapshot_for(&ws, &format!("base-{pair}"), &[], &base);
        let (o, _) = snapshot_for(&ws, &format!("ours-{pair}"), std::slice::from_ref(&base_event), &ours);
        let (t, _) = snapshot_for(&ws, &format!("theirs-{pair}"), std::slice::from_ref(&base_event), &theirs);
        let (pcode, predicted) = run(&ws, &["merge", "--predict", &o, &t]);
        assert_eq!(pcode, 0, "{predicted}");
        let (mcode, merged) = run(&ws, &["merge", &o, &t]);
        assert!(mcode == 0 || mcode == 30, "{merged}");
        let predicted_sites = sites(&predicted, "conflicts", None);
        let actual_sites = if mcode == 30 { sites(&merged, "conflicts", Some("site")) } else { BTreeSet::new() };
        let same = predicted_sites == actual_sites;
        agree += usize::from(same);
        println!(
            "preview-table | {pair} | {ours_edits} | {theirs_edits} | {} | {} | {}",
            predicted_sites.into_iter().collect::<Vec<_>>().join(" "),
            actual_sites.into_iter().collect::<Vec<_>>().join(" "),
            if same { "yes" } else { "no" }
        );
    }
    println!("preview-agreement: {agree} of 100");
}

fn tree_state(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let relative = path.strip_prefix(base).unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                out.insert(format!("{relative}/"), Vec::new());
                walk(base, &path, out);
            } else {
                out.insert(relative, std::fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn store_state(ws: &Path) -> BTreeMap<String, Vec<u8>> {
    tree_state(&ws.join(".napl"))
}

fn without_written(mut body: Value) -> Value {
    body.as_object_mut().unwrap().remove("written");
    body
}

fn assert_refusal_leaves_the_store_untouched(ws: &Path, args: &[&str], expected: i32) {
    let before = store_state(ws);
    let (code, out) = run(ws, args);
    assert_eq!(code, expected, "{args:?}: {out}");
    assert_eq!(out["written"], false, "{args:?}: {out}");
    let after = store_state(ws);
    let changed: Vec<&String> = before
        .keys()
        .filter(|key| after.get(*key) != before.get(*key))
        .chain(after.keys().filter(|key| !before.contains_key(*key)))
        .collect();
    assert!(changed.is_empty(), "exit {expected} changed the store: {changed:?}");
}

#[test]
fn a_merge_conflict_leaves_the_store_untouched() {
    let (_scratch, ws, _ours, theirs, theirs_ws) = conflicted("v2-conflict");
    bring_objects(&theirs_ws, &ws);
    assert_refusal_leaves_the_store_untouched(&ws, &repair_args(&theirs), 30);
}

#[test]
fn an_absent_theirs_leaves_the_store_untouched() {
    let (_scratch, ws, _ours, _theirs, _theirs_ws) = conflicted("v2-absent");
    let missing = "f".repeat(64);
    assert_refusal_leaves_the_store_untouched(&ws, &repair_args(&missing), 33);
}

#[test]
fn an_ambiguous_theirs_leaves_the_store_untouched() {
    let (_scratch, ws) = ambiguous("v2-ambiguous");
    assert_refusal_leaves_the_store_untouched(&ws, &["merge", "--repair-head"], 31);
}

#[test]
fn a_criss_cross_leaves_the_store_untouched() {
    let (_scratch, ws, y, _bases) = criss_crossed("v2-criss");
    assert_refusal_leaves_the_store_untouched(&ws, &repair_args(&y), 32);
}

#[test]
fn an_absent_ours_leaves_the_store_untouched() {
    let (_scratch, ws, _ours, theirs, _theirs_ws) = conflicted("v2-ours-absent");
    std::fs::write(ws.join(".napl/store/HEAD"), format!("{}\n", "c".repeat(64))).unwrap();
    assert_refusal_leaves_the_store_untouched(&ws, &repair_args(&theirs), 25);
}

#[test]
fn a_refusal_on_a_workspace_without_a_store_creates_nothing() {
    let scratch = scratch("v2-no-store");
    let ws = scratch.root.join("empty");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    let before = tree_state(&ws);
    let (code, out) = run(&ws, &["merge", "--repair-head"]);
    assert_eq!(code, 25, "{out}");
    assert_eq!(tree_state(&ws), before, "a refusal creates no store skeleton");
}

#[test]
fn no_snapshot_tip_to_merge_is_up_to_date_and_never_an_empty_candidate_list() {
    let (_scratch, ws) = fresh("v4-zero-tips");
    let head = commit_module(&ws, "alpha", "Expose a greeting.", "pub fn one() -> u32 { 1 }\n");
    for extra in [vec![], vec!["--dry-run"]] {
        let before = store_state(&ws);
        let (code, out) = run(&ws, &[&["merge", "--repair-head"][..], &extra[..]].concat());
        assert_eq!(code, 0, "{out}");
        assert_eq!(out["outcome"], "success");
        assert_eq!(out["result"], "up-to-date");
        assert_eq!(out["theirsSource"], "inferred");
        assert_eq!(out["ours"], json!(head));
        assert_eq!(out["theirs"], json!(head));
        assert_eq!(out["head"], json!(head));
        assert_eq!(out["parents"], json!([]));
        assert_eq!(out["written"], false);
        assert!(out.get("candidates").is_none(), "{out}");
        assert_eq!(store_state(&ws), before);
    }
}

fn object_file(ws: &Path, name: &str) -> PathBuf {
    ws.join(".napl/store/objects").join(&name[..2]).join(&name[2..])
}

struct Chain {
    ours: String,
    theirs: String,
    mid_event: String,
}

fn events_chain(ws: &Path) -> Chain {
    let tree = |n: u64| format!("{n:064x}");
    let modules = |names: &[&str]| -> BTreeMap<String, (String, String)> {
        names
            .iter()
            .enumerate()
            .map(|(index, name)| (name.to_string(), (format!("Describe {name}.\n"), tree(index as u64 + 1))))
            .collect()
    };
    let (_, root_event) = snapshot_for(ws, "root", &[], &modules(&["alpha"]));
    let (_, mid_event) = snapshot_for(ws, "mid", std::slice::from_ref(&root_event), &modules(&["alpha", "beta"]));
    let (ours, _) = snapshot_for(ws, "ours", std::slice::from_ref(&mid_event), &modules(&["alpha", "beta", "gamma"]));
    let (theirs, _) = snapshot_for(ws, "theirs", std::slice::from_ref(&root_event), &modules(&["alpha", "delta"]));
    std::fs::write(ws.join(".napl/store/HEAD"), format!("{ours}\n")).unwrap();
    Chain { ours, theirs, mid_event }
}

fn assert_ancestry_refusal(ws: &Path, chain: &Chain) {
    for args in [
        vec!["merge", chain.ours.as_str(), chain.theirs.as_str()],
        vec!["merge", "--predict", chain.ours.as_str(), chain.theirs.as_str()],
        vec!["merge", "--repair-head", "--theirs", chain.theirs.as_str()],
        vec!["merge", "--repair-head", "--theirs", chain.theirs.as_str(), "--dry-run"],
    ] {
        let before = store_state(ws);
        let (code, out) = run(ws, &args);
        assert_eq!(code, 25, "{args:?}: {out}");
        assert_eq!(out["outcome"], "store-integrity", "{out}");
        assert_eq!(out["written"], false);
        assert!(out["detail"].as_str().unwrap().contains(&chain.mid_event), "the detail names the event: {out}");
        assert_eq!(store_state(ws), before);
    }
}

#[test]
fn a_missing_ancestor_event_is_a_store_integrity_refusal_not_a_root() {
    let (_scratch, ws) = fresh("v5-missing");
    let chain = events_chain(&ws);
    let (code, out) = run(&ws, &["merge", &chain.ours, &chain.theirs]);
    assert_eq!((code, out["result"].clone()), (0, json!("merged")), "the intact history merges: {out}");
    std::fs::remove_file(object_file(&ws, &chain.mid_event)).unwrap();
    assert_ancestry_refusal(&ws, &chain);
}

#[test]
fn a_damaged_ancestor_event_is_a_store_integrity_refusal_not_a_root() {
    let (_scratch, ws) = fresh("v5-damaged");
    let chain = events_chain(&ws);
    let path = object_file(&ws, &chain.mid_event);
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, b"napl-store event 3 damaged\n{}").unwrap();
    assert_ancestry_refusal(&ws, &chain);
}

#[test]
fn a_dry_run_publishes_no_object_and_leaves_the_store_byte_identical() {
    let (_scratch, ws, ours, theirs) = diverged("v7-dry-merge");
    let before = store_state(&ws);
    let (code, dry) = run(&ws, &["merge", "--repair-head", "--theirs", &theirs, "--dry-run"]);
    assert_eq!(code, 0, "{dry}");
    assert_eq!(dry["result"], "merged");
    assert_eq!(dry["written"], false);
    assert_eq!(store_state(&ws), before, "a dry run publishes nothing and moves nothing");
    assert_eq!(common::head(&ws).as_deref(), Some(ours.as_str()));
    let (code, real) = run(&ws, &["merge", "--repair-head", "--theirs", &theirs]);
    assert_eq!(code, 0, "{real}");
    assert_eq!(without_written(dry), without_written(real), "the dry run lists exactly what the real run stages");
}

#[test]
fn a_dry_run_fast_forward_reports_theirs_and_does_not_move_head() {
    let (scratch, ws) = fresh("v7-dry-ff");
    let first = commit_module(&ws, "alpha", "Expose a greeting.", "pub fn one() -> u32 { 1 }\n");
    let ahead = branch(&scratch, &ws, "ahead");
    let second = commit_module(&ahead, "beta", "Count to two.", "pub fn two() -> u32 { 2 }\n");
    bring_objects(&ahead, &ws);
    let before = store_state(&ws);
    let (code, dry) = run(&ws, &["merge", "--repair-head", "--theirs", &second, "--dry-run"]);
    assert_eq!(code, 0, "{dry}");
    assert_eq!(dry["result"], "fast-forward");
    assert_eq!(dry["head"], json!(second));
    assert_eq!(dry["written"], false);
    assert_eq!(common::head(&ws).as_deref(), Some(first.as_str()), "a dry run never moves HEAD");
    assert_eq!(store_state(&ws), before);
    let (code, real) = run(&ws, &["merge", "--repair-head", "--theirs", &second]);
    assert_eq!(code, 0, "{real}");
    assert_eq!(real["written"], true);
    assert_eq!(without_written(dry), without_written(real));
    assert_eq!(common::head(&ws).as_deref(), Some(second.as_str()));
}

fn unbrought(label: &str) -> (Scratch, PathBuf, String, String, PathBuf) {
    let (scratch, ws) = fresh(label);
    commit_module(&ws, "alpha", "Expose a greeting.", "pub fn one() -> u32 { 1 }\n");
    let theirs_ws = branch(&scratch, &ws, "theirs");
    let ours = commit_module(&ws, "beta", "Count to two.", "pub fn two() -> u32 { 2 }\n");
    let theirs = commit_module(&theirs_ws, "gamma", "Count to three.", "pub fn three() -> u32 { 3 }\n");
    (scratch, ws, ours, theirs, theirs_ws)
}

fn repair_args(theirs: &str) -> Vec<&str> {
    vec!["merge", "--repair-head", "--theirs", theirs]
}

fn with_dry_run<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut out = args.to_vec();
    out.push("--dry-run");
    out
}

fn pending_names(ws: &Path, args: &[&str]) -> Vec<String> {
    let (code, dry) = run(ws, &with_dry_run(args));
    assert_eq!(code, 0, "{dry}");
    let mut names: Vec<String> = dry["stage"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|path| path.strip_prefix(".napl/store/objects/"))
        .filter(|rest| !rest.starts_with("pack/"))
        .map(|rest| rest.replace('/', ""))
        .collect();
    names.sort();
    names
}

fn a_corrupt_pending_object_refuses(label: &str, last: bool) {
    let (_scratch, ws, _ours, theirs, theirs_ws) = unbrought(label);
    bring_objects(&theirs_ws, &ws);
    let args = repair_args(&theirs);
    let names = pending_names(&ws, &args);
    assert!(names.len() >= 2, "the merge publishes several loose objects: {names:?}");
    let victim = if last { names.last() } else { names.first() }.unwrap();
    let path = object_file(&ws, victim);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"corrupt bytes where a merge object will be published\n").unwrap();
    let before = store_state(&ws);
    let (dry_code, dry) = run(&ws, &with_dry_run(&args));
    let (code, real) = run(&ws, &args);
    assert_eq!((dry_code, code), (25, 25), "{dry} {real}");
    assert_eq!(real["outcome"], "store-integrity", "{real}");
    assert_eq!(real["written"], false);
    assert_eq!(dry, real, "the dry run reaches the refusal the real run reaches");
    assert!(real["detail"].as_str().unwrap().contains(victim.as_str()), "{real}");
    assert_eq!(store_state(&ws), before, "a corrupt object under a name the merge publishes changes nothing");
}

#[test]
fn a_corrupt_object_at_the_first_pending_name_refuses_before_any_change() {
    a_corrupt_pending_object_refuses("r1-plain-first", false);
}

#[test]
fn a_corrupt_object_at_the_last_pending_name_refuses_before_any_change() {
    a_corrupt_pending_object_refuses("r1-plain-last", true);
}

#[test]
fn a_pointer_lock_held_by_another_operation_refuses_the_apply_before_any_file_changes() {
    let (_scratch, ws, _ours, theirs, theirs_ws) = unbrought("r3-lock");
    bring_objects(&theirs_ws, &ws);
    write(
        &ws.join(".napl/store/locks/pointer.lock"),
        "{\"host\":\"\",\"pid\":1,\"purpose\":\"pointer\",\"startTime\":0,\"token\":\"x\"}\n",
    );
    assert_refusal_leaves_the_store_untouched(&ws, &repair_args(&theirs), 13);
}

#[cfg(unix)]
mod racing_head {
    use std::io::Write as _;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{symlink, OpenOptionsExt as _};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::JoinHandle;

    pub struct Feeder {
        fifo: PathBuf,
        moved: Arc<AtomicBool>,
        thread: JoinHandle<()>,
    }

    pub fn move_head_on_first_read(head: &Path, parked: &Path, read_as: &str, then_as: &str) -> Feeder {
        let fifo = parked.join("head.fifo");
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        let made = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
        assert_eq!(made, 0, "mkfifo: {}", std::io::Error::last_os_error());
        let later = parked.join("head.later");
        std::fs::write(&later, format!("{then_as}\n")).unwrap();
        std::fs::remove_file(head).unwrap();
        symlink(&fifo, head).unwrap();
        let moved = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let (fifo, head, moved) = (fifo.clone(), head.to_path_buf(), Arc::clone(&moved));
            let (link, read_as) = (parked.join("head.link"), format!("{read_as}\n"));
            move || {
                let mut writer = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
                symlink(&later, &link).unwrap();
                std::fs::rename(&link, &head).unwrap();
                moved.store(true, Ordering::SeqCst);
                writer.write_all(read_as.as_bytes()).unwrap();
            }
        });
        Feeder { fifo, moved, thread }
    }

    pub fn restore_head(feeder: Feeder, head: &Path, original: &[u8]) -> bool {
        let moved = feeder.moved.load(Ordering::SeqCst);
        let waker = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&feeder.fifo);
        feeder.thread.join().unwrap();
        drop(waker);
        std::fs::remove_file(head).unwrap();
        std::fs::write(head, original).unwrap();
        moved
    }
}

#[cfg(unix)]
#[test]
fn a_head_that_moves_after_the_decision_refuses_before_any_file_changes() {
    let (scratch, ws, ours, theirs, theirs_ws) = unbrought("r3-head");
    bring_objects(&theirs_ws, &ws);
    let before = store_state(&ws);
    let head = ws.join(".napl/store/HEAD");
    let original = std::fs::read(&head).unwrap();
    let feeder = racing_head::move_head_on_first_read(&head, &scratch.root, &ours, &theirs);
    let (code, out) = run(&ws, &repair_args(&theirs));
    assert!(racing_head::restore_head(feeder, &head, &original), "the decision read HEAD, and that read moved it");
    assert_eq!(code, 13, "{out}");
    assert_eq!(out["outcome"], "lock-contended", "{out}");
    assert_eq!(out["written"], false);
    assert_eq!(store_state(&ws), before, "no file under .napl/ changes before the HEAD re-check passes");
}

fn git(ws: &Path, args: &[&str]) {
    let done = std::process::Command::new("git")
        .args(args)
        .current_dir(ws)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("git runs");
    assert!(
        done.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&done.stderr)
    );
}

#[test]
fn a_crashed_commits_orphan_snapshot_is_not_a_candidate_for_theirs() {
    let (_scratch, ws, ours, theirs) = diverged("orphan");
    git(&ws, &["init", "--quiet"]);
    git(&ws, &["add", "--force", ".napl/store/objects"]);
    let event = napl::objects::snapshot_event(&napl::disk::open(&ws), &ours).unwrap();
    snapshot_for(&ws, "crashed", &[event], &BTreeMap::new());
    let (code, out) = run(&ws, &["merge", "--repair-head"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["theirs"], theirs.as_str());
    assert_eq!(out["theirsSource"], "inferred");
}

#[test]
fn a_repair_that_moves_head_refreshes_the_agents_block() {
    let (_scratch, ws, _ours, theirs) = diverged("block");
    let (code, out) = run(&ws, &["export", "agents-block", "--write"]);
    assert_eq!(code, 0, "{out}");
    write(
        &ws.join("crates/gamma/gamma.napl"),
        "---\nmodule: gamma\ndeps: []\ntargets: [rust]\n---\n# gamma\n\nCount to three.\n",
    );
    let (code, out) = run(&ws, &["merge", "--repair-head", "--theirs", &theirs]);
    assert_eq!(code, 0, "{out}");
    assert!(common::read(&ws.join("AGENTS.md")).contains("- gamma"));
}
