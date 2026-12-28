//! An unexplained change of a generated module stays reported over later
//! landings, until a landing explains it, takes it back, gives the file up or
//! claims it anew. Every step goes through the shipped binary.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

use common::{data_home, read, scratch, write, Scratch};
use napl::store_view::ObjectSource as _;

const BIN: &str = env!("CARGO_BIN_EXE_napl");

const PROMPT: &str = "crates/alpha/alpha.napl";
const API: &str = "crates/alpha/src/api.rs";
const EXTRA: &str = "crates/alpha/src/extra.rs";

const BODY: &str =
    "# alpha\n\nAlpha exposes one function.\n\n## details\n\nMore prose about alpha.\n";
const API_ONE: &str = "pub fn one() -> u32 {\n    1\n}\n\npub fn tail() {}\n";
const API_TWO: &str = "pub fn one() -> u32 {\n    1\n}\n\npub fn tail() -> u32 {\n    2\n}\n";
const API_THREE: &str = "pub fn one() -> u32 {\n    1\n}\n\npub fn tail() -> u32 {\n    3\n}\n";
const EXTRA_ONE: &str = "pub fn two() -> u32 {\n    2\n}\n\npub fn spare() {}\n";
const EXTRA_TWO: &str = "pub fn two() -> u32 {\n    2\n}\n\npub fn spare() -> u32 {\n    5\n}\n";

struct Claimed {
    prompt: (u32, u32),
    file: &'static str,
    lines: (u32, u32),
    note: &'static str,
}

const ON_API: Claimed = Claimed {
    prompt: (1, 3),
    file: API,
    lines: (1, 3),
    note: "one function",
};

const ON_EXTRA: Claimed = Claimed {
    prompt: (5, 7),
    file: EXTRA,
    lines: (1, 3),
    note: "the second function",
};

const TAIL: Claimed = Claimed {
    prompt: (5, 7),
    file: API,
    lines: (5, 7),
    note: "the tail is described by the details",
};

fn map(claims: &[&Claimed]) -> String {
    let mut out = "module: \"alpha\"\ntarget: \"rust\"\nstale: false\nentries:\n".to_string();
    for claim in claims {
        out.push_str(&format!(
            "  - promptLines:\n      - {}\n      - {}\n    file: \"{}\"\n    lines:\n      - {}\n      - {}\n    note: \"{}\"\n",
            claim.prompt.0, claim.prompt.1, claim.file, claim.lines.0, claim.lines.1, claim.note
        ));
    }
    out
}

fn run(ws: &Path, args: &[&str]) -> (i32, Value) {
    let out = Command::new(BIN)
        .args(args)
        .current_dir(ws)
        .env("XDG_DATA_HOME", data_home())
        .stdin(Stdio::null())
        .output()
        .expect("the napl binary runs");
    let value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        Value::String(format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
    });
    (out.status.code().unwrap_or(-1), value)
}

fn ok(ws: &Path, args: &[&str]) -> Value {
    let (code, out) = run(ws, args);
    assert_eq!(code, 0, "{args:?}: {out}");
    out
}

fn prompt(body: &str) -> String {
    format!("---\nmodule: alpha\ndeps: []\ntargets: [rust]\n---\n{body}")
}

fn commit_record(ws: &Path, staged: Value) {
    let record = staged["record"]
        .as_str()
        .expect("add names its record")
        .to_string();
    ok(ws, &["commit", "--staged", &record]);
}

fn land(ws: &Path) {
    let staged = ok(ws, &["add", "--module", "alpha"]);
    commit_record(ws, staged);
}

fn land_claiming(ws: &Path, claims: &[&Claimed]) {
    let at = ws.parent().unwrap().join("claims.yaml");
    write(&at, &map(claims));
    let staged = ok(
        ws,
        &[
            "add",
            "--module",
            "alpha",
            "--attribution",
            at.to_str().unwrap(),
        ],
    );
    commit_record(ws, staged);
}

/// Stage exactly these files, so one can leave the module.
fn land_candidate(ws: &Path, files: &[(&str, &str)], claims: &[&Claimed]) {
    let base = ws.parent().unwrap();
    let candidate = base.join("candidate");
    let _ = std::fs::remove_dir_all(&candidate);
    for (path, text) in files {
        write(&candidate.join(path), text);
    }
    let at = base.join("claims.yaml");
    write(&at, &map(claims));
    let staged = ok(
        ws,
        &[
            "add",
            candidate.to_str().unwrap(),
            "--module",
            "alpha",
            "--attribution",
            at.to_str().unwrap(),
        ],
    );
    commit_record(ws, staged);
}

fn workspace(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    ok(&ws, &["init"]);
    write(&ws.join(PROMPT), &prompt(BODY));
    write(
        &ws.join("crates/alpha/Cargo.toml"),
        "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    land_candidate(
        &ws,
        &[(API, API_ONE), (EXTRA, EXTRA_ONE)],
        &[&ON_API, &ON_EXTRA],
    );
    (scratch, ws)
}

/// The `uncovered-change` findings as `(path, id)`.
fn unexplained(ws: &Path) -> Vec<(String, String)> {
    ok(ws, &["drift"])["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| finding["type"] == "uncovered-change")
        .map(|finding| {
            (
                finding["path"].as_str().unwrap().to_string(),
                finding["id"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn paths(ws: &Path) -> Vec<String> {
    unexplained(ws).into_iter().map(|(path, _)| path).collect()
}

/// Change a line no claim reaches and land it, which nothing explains.
fn change_tail(ws: &Path, text: &str) {
    write(&ws.join(API), text);
    land(ws);
}

fn land_docs(ws: &Path, note: &str) {
    write(
        &ws.join(PROMPT),
        &prompt(&format!("{BODY}\n:::docs\n{note}\n:::\n")),
    );
    let staged = ok(ws, &["add", PROMPT]);
    commit_record(ws, staged);
}

#[test]
fn a_re_recording_with_the_same_output_and_claims_keeps_the_finding_and_its_id() {
    let (_scratch, ws) = workspace("lasting-same");
    change_tail(&ws, API_TWO);
    let first = unexplained(&ws);
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0].0, API);

    land_docs(&ws, "Only the docs changed.");
    assert_eq!(unexplained(&ws), first, "a docs record explains nothing");

    write(
        &ws.join(PROMPT),
        &prompt(&format!("{BODY}\nAlpha is also small.\n")),
    );
    land(&ws);
    assert_eq!(unexplained(&ws), first, "a sentence that claims nothing");

    write(
        &ws.join(PROMPT),
        &prompt(&format!("# intro\n\nAn intro to the crate.\n\n{BODY}")),
    );
    land(&ws);
    assert_eq!(
        unexplained(&ws),
        first,
        "claims that only moved down the prompt are the same claims"
    );

    let status = ok(&ws, &["status"]);
    let listed: Vec<&str> = status["driftFindings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|finding| finding["id"].as_str())
        .collect();
    assert_eq!(
        listed,
        [first[0].1.as_str()],
        "status reads the same report"
    );
}

#[test]
fn affirming_a_claim_in_the_landing_that_changed_the_file_does_not_clear_it() {
    let (_scratch, ws) = workspace("lasting-affirm");
    write(&ws.join(API), &API_ONE.replace("    1\n", "    11\n"));
    land_claiming(&ws, &[&ON_API, &ON_EXTRA]);
    assert_eq!(paths(&ws), [API]);
    land_docs(&ws, "Still nothing.");
    assert_eq!(paths(&ws), [API]);
}

#[test]
fn a_changed_block_that_owns_the_file_clears_the_finding() {
    let (_scratch, ws) = workspace("lasting-owned");
    write(&ws.join(EXTRA), EXTRA_TWO);
    change_tail(&ws, API_TWO);
    write(&ws.join(API), API_THREE);
    write(
        &ws.join(PROMPT),
        &prompt(&BODY.replace("one function.", "one function and a tail.")),
    );
    land_claiming(&ws, &[&ON_API, &ON_EXTRA]);
    assert_eq!(
        paths(&ws),
        [EXTRA],
        "the file changed with its sentence, and the other one still has none"
    );

    change_tail(&ws, API_TWO);
    assert_eq!(paths(&ws), [API, EXTRA]);
    write(
        &ws.join(PROMPT),
        &prompt(&BODY.replace("one function.", "one function and a second tail.")),
    );
    land_claiming(&ws, &[&ON_API, &ON_EXTRA]);
    assert_eq!(
        paths(&ws),
        [EXTRA],
        "the sentence caught up with bytes that did not move"
    );
}

#[test]
fn putting_the_bytes_back_clears_the_finding() {
    let (_scratch, ws) = workspace("lasting-restored");
    change_tail(&ws, API_TWO);
    change_tail(&ws, API_THREE);
    land_docs(&ws, "Between.");
    assert_eq!(paths(&ws), [API]);
    change_tail(&ws, API_TWO);
    assert_eq!(
        paths(&ws),
        [API],
        "the first unexplained change still stands"
    );
    change_tail(&ws, API_ONE);
    assert_eq!(
        paths(&ws),
        Vec::<String>::new(),
        "the file is as it was before, and taking it back opens nothing"
    );
}

#[test]
fn a_file_the_module_gives_up_stops_being_reported() {
    let (_scratch, ws) = workspace("lasting-given-up");
    write(&ws.join(EXTRA), EXTRA_TWO);
    change_tail(&ws, API_TWO);
    let first = unexplained(&ws);
    assert_eq!(first.len(), 2, "{first:?}");
    land_candidate(&ws, &[(EXTRA, EXTRA_TWO)], &[&ON_EXTRA]);
    assert_eq!(
        unexplained(&ws),
        first,
        "a removal nothing explains is itself a change of the file"
    );
    land_docs(&ws, "Later.");
    assert_eq!(paths(&ws), [EXTRA]);

    let passing = "crates/alpha/src/passing.rs";
    land_candidate(
        &ws,
        &[(EXTRA, EXTRA_TWO), (passing, "pub fn passing() {}\n")],
        &[&ON_EXTRA],
    );
    assert_eq!(paths(&ws), [EXTRA, passing]);
    land_docs(&ws, "Between.");
    land_candidate(&ws, &[(EXTRA, EXTRA_TWO)], &[&ON_EXTRA]);
    assert_eq!(
        paths(&ws),
        [EXTRA],
        "a file that came and went unexplained leaves no change behind"
    );
}

#[test]
fn a_new_claim_on_unchanged_bytes_clears_the_finding() {
    let (_scratch, ws) = workspace("lasting-claimed");
    change_tail(&ws, API_TWO);
    land_claiming(&ws, &[&ON_API, &ON_EXTRA]);
    assert_eq!(paths(&ws), [API], "the same claims say nothing new");
    land_claiming(&ws, &[&ON_API, &ON_EXTRA, &TAIL]);
    assert_eq!(paths(&ws), Vec::<String>::new());
    land_docs(&ws, "Later.");
    assert_eq!(paths(&ws), Vec::<String>::new(), "it does not come back");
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

fn land_other(ws: &Path, module: &str) {
    write(
        &ws.join(format!("crates/{module}/{module}.napl")),
        &format!("---\nmodule: {module}\ndeps: []\ntargets: [rust]\n---\n# {module}\n\nCounts.\n"),
    );
    write(
        &ws.join(format!("crates/{module}/src/api.rs")),
        "pub fn count() -> u32 {\n    1\n}\n",
    );
    let staged = ok(ws, &["add", "--module", module]);
    commit_record(ws, staged);
}

/// `ours` merges the head of `theirs` as after `git merge` stopped on the head.
fn merge(ours: &Path, theirs: &Path) {
    let head = common::head(theirs).unwrap();
    let objects = ".napl/store/objects";
    copy_tree(&theirs.join(objects), &ours.join(objects));
    ok(ours, &["merge", "--repair-head", "--theirs", &head]);
}

#[test]
fn a_merge_keeps_what_either_side_holds_open_unless_the_other_closed_those_bytes() {
    let (scratch, ws) = workspace("lasting-merge");
    change_tail(&ws, API_TWO);
    let shared = unexplained(&ws);
    let theirs = scratch.root.join("theirs");
    copy_tree(&ws, &theirs);

    land_other(&ws, "beta");
    write(&theirs.join(EXTRA), EXTRA_TWO);
    land(&theirs);
    land_claiming(&theirs, &[&ON_API, &ON_EXTRA, &TAIL]);
    assert_eq!(unexplained(&ws), shared);
    assert_eq!(paths(&theirs), [EXTRA]);

    let other_way = scratch.root.join("other-way");
    copy_tree(&theirs, &other_way);
    let ours = scratch.root.join("ours-before");
    copy_tree(&ws, &ours);
    for path in [EXTRA, API] {
        write(&ws.join(path), &read(&theirs.join(path)));
    }
    merge(&ws, &theirs);
    assert_eq!(
        paths(&ws),
        [EXTRA],
        "theirs closed api.rs for the same bytes"
    );

    write(
        &other_way.join("crates/beta/beta.napl"),
        &read(&ours.join("crates/beta/beta.napl")),
    );
    write(
        &other_way.join("crates/beta/src/api.rs"),
        &read(&ours.join("crates/beta/src/api.rs")),
    );
    merge(&other_way, &ours);
    assert_eq!(
        unexplained(&other_way),
        unexplained(&ws),
        "both directions agree"
    );
}

/// Take one object out of the store: every other one is kept as a loose object,
/// since a packed object cannot be removed alone.
fn forget(ws: &Path, gone: &str) {
    let store = napl::disk::open(ws);
    let kept: Vec<_> = store
        .names()
        .unwrap()
        .into_iter()
        .filter(|name| name != gone)
        .map(|name| {
            let (kind, payload) = napl::store_view::get_object(&store, &name).unwrap();
            (name, kind, payload)
        })
        .collect();
    std::fs::remove_dir_all(ws.join(".napl/store/objects")).unwrap();
    let store = napl::disk::open(ws);
    for (name, kind, payload) in kept {
        napl::disk::publish(&store, kind, &payload, &name).unwrap();
    }
    assert!(!napl::store_view::has_object(&store, gone));
}

#[test]
fn a_landing_whose_objects_are_missing_leaves_what_stood_and_adds_nothing() {
    let (_scratch, ws) = workspace("lasting-missing");
    change_tail(&ws, API_TWO);
    let first = unexplained(&ws);
    write(&ws.join(EXTRA), EXTRA_TWO);
    land_claiming(&ws, &[&ON_API, &ON_EXTRA, &TAIL]);
    assert_eq!(
        paths(&ws),
        [EXTRA],
        "read whole, it closes one and opens one"
    );

    let history = ok(&ws, &["log", "--module", "alpha"]);
    let state = history["entries"].as_array().unwrap().last().unwrap()["newState"]
        .as_str()
        .unwrap()
        .to_string();
    let state = ok(&ws, &["cat-file", &state]);
    forget(&ws, state["attribution"]["record"].as_str().unwrap());

    assert_eq!(unexplained(&ws), first);
}
