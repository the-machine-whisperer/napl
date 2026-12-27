//! Recording without busywork, end to end against the real binary: one claim map
//! that keeps, replaces, drops and adds, blank lines that move no claim, and the
//! printed lines claims count by.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use common::{read, scratch, write, Scratch};

const BIN: &str = env!("CARGO_BIN_EXE_napl");

const API: &str = "crates/alpha/src/api.rs";

const PROMPT: &str = "---\nmodule: alpha\ndeps: []\ntargets: [rust]\n---\n# alpha\n\nOne is one.\n\nTwo is two.\n\nThree is three.\n\nFour is four.\n";

const CODE: &str = "pub fn one() -> u32 { 1 }\npub fn two() -> u32 { 2 }\npub fn three() -> u32 { 3 }\npub fn four() -> u32 { 4 }\n";

const EDITED: &str = "pub fn one() -> u32 { 10 }\npub fn two() -> u32 { 20 }\npub fn three() -> u32 { 30 }\npub fn four() -> u32 { 4 }\npub fn five() -> u32 { 5 }\n";

fn run(cwd: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(BIN)
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("the napl binary runs");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn json_of(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("expected JSON, got {text:?}: {e}"))
}

fn ok(ws: &Path, args: &[&str]) -> Value {
    let (code, out, err) = run(ws, args);
    assert_eq!(code, 0, "{args:?} failed: {err}{out}");
    json_of(&out)
}

fn refused(ws: &Path, args: &[&str]) -> Value {
    let (code, out, err) = run(ws, args);
    assert_ne!(code, 0, "{args:?} passed: {out}");
    let refusal = json_of(if err.trim().is_empty() { &out } else { &err });
    assert_eq!(refusal["outcome"], json!("invalid-candidate"), "{refusal}");
    refusal
}

type Claim<'a> = (u32, u32, &'a str, u32, u32, &'a str);

fn entry((from, to, file, first, last, note): Claim) -> String {
    format!(
        "  - promptLines: [{from}, {to}]\n    file: \"{file}\"\n    lines: [{first}, {last}]\n    note: \"{note}\"\n"
    )
}

fn map_of(module: &str, items: &[String]) -> String {
    format!(
        "module: {module}\ntarget: rust\nstale: false\nentries:\n{}",
        items.concat()
    )
}

fn named(index: usize, claim: Claim) -> String {
    entry(claim).replacen("  - ", &format!("  - claim: {index}\n    "), 1)
}

fn dropped(index: usize) -> String {
    format!("  - claim: {index}\n    drop: true\n")
}

fn manifest(ws: &Path, name: &str) {
    write(
        &ws.join(format!("crates/{name}/Cargo.toml")),
        &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    );
}

fn saved(scratch: &Scratch, name: &str, text: &str) -> String {
    let path = scratch.root.join(name);
    write(&path, text);
    path.to_string_lossy().into_owned()
}

fn commit_first(scratch: &Scratch, ws: &Path, module: &str, path: &str, code: &str, map: &str) {
    let candidate = scratch.root.join(format!("candidate-{module}"));
    write(&candidate.join(path), code);
    let map = saved(scratch, &format!("first-{module}.yaml"), map);
    let staged = ok(
        ws,
        &[
            "add",
            candidate.to_str().unwrap(),
            "--module",
            module,
            "--attribution",
            &map,
        ],
    );
    ok(
        ws,
        &["commit", "--staged", staged["record"].as_str().unwrap()],
    );
}

fn workspace(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    ok(&ws, &["init"]);
    (scratch, ws)
}

fn recorded(label: &str, prompt: &str, code: &str, claims: &[Claim]) -> (Scratch, PathBuf) {
    let (scratch, ws) = workspace(label);
    write(&ws.join("crates/alpha/alpha.napl"), prompt);
    manifest(&ws, "alpha");
    let entries: Vec<String> = claims.iter().copied().map(entry).collect();
    commit_first(
        &scratch,
        &ws,
        "alpha",
        API,
        code,
        &map_of("alpha", &entries),
    );
    (scratch, ws)
}

fn four_claims(label: &str) -> (Scratch, PathBuf) {
    recorded(
        label,
        PROMPT,
        CODE,
        &[
            (3, 3, API, 1, 1, "one"),
            (5, 5, API, 2, 2, "two"),
            (7, 7, API, 3, 3, "three"),
            (9, 9, API, 4, 4, "four"),
        ],
    )
}

fn view(ws: &Path) -> String {
    read(&ws.join(".napl/attribution/alpha.yaml"))
}

fn recorded_view(claims: &[Claim]) -> String {
    let mut out = String::from("module: \"alpha\"\ntarget: \"rust\"\nstale: false\nentries:\n");
    for (from, to, file, first, last, note) in claims {
        out.push_str(&format!(
            "  - promptLines:\n      - {from}\n      - {to}\n    file: \"{file}\"\n    lines:\n      - {first}\n      - {last}\n    note: \"{note}\"\n"
        ));
    }
    out
}

fn staged(ws: &Path, map: &str) -> Value {
    ok(ws, &["add", "--module", "alpha", "--attribution", map])
}

fn install(ws: &Path, answer: &Value) {
    ok(
        ws,
        &["commit", "--staged", answer["record"].as_str().unwrap()],
    );
}

#[test]
fn one_map_affirms_replaces_drops_and_adds() {
    let (scratch, ws) = four_claims("claim-one-map");
    write(&ws.join(API), EDITED);
    let map = saved(
        &scratch,
        "claims.yaml",
        &map_of(
            "alpha",
            &[
                entry((3, 3, API, 5, 5, "five")),
                named(2, (7, 7, API, 3, 3, "three, reworded")),
                dropped(1),
                named(0, (3, 3, API, 1, 1, "one")),
            ],
        ),
    );
    let gone =
        json!([{"file": API, "index": 1, "lines": [2, 2], "note": "two", "promptLines": [5, 5]}]);

    let check = ok(
        &ws,
        &["add", "--module", "alpha", "--attribution", &map, "--check"],
    );
    assert_eq!(check["droppedClaims"], gone, "{check}");

    let answer = staged(&ws, &map);
    assert_eq!(answer["droppedClaims"], gone, "{answer}");
    install(&ws, &answer);
    assert_eq!(
        view(&ws),
        recorded_view(&[
            (3, 3, API, 1, 1, "one"),
            (7, 7, API, 3, 3, "three, reworded"),
            (9, 9, API, 4, 4, "four"),
            (3, 3, API, 5, 5, "five"),
        ])
    );
}

#[test]
fn an_unlisted_claim_may_be_dropped_and_nothing_dropped_adds_no_member() {
    let (scratch, ws) = four_claims("claim-unlisted");
    write(
        &ws.join(API),
        &format!("{CODE}pub fn five() -> u32 {{ 5 }}\n"),
    );
    let adding = saved(
        &scratch,
        "add.yaml",
        &map_of("alpha", &[named(3, (9, 9, API, 4, 5, "four and five"))]),
    );
    let answer = staged(&ws, &adding);
    assert_eq!(answer.get("droppedClaims"), None, "{answer}");

    let dropping = saved(&scratch, "drop.yaml", &map_of("alpha", &[dropped(3)]));
    let answer = staged(&ws, &dropping);
    assert_eq!(answer["droppedClaims"][0]["index"], json!(3), "{answer}");
    install(&ws, &answer);
    assert_eq!(
        view(&ws),
        recorded_view(&[
            (3, 3, API, 1, 1, "one"),
            (5, 5, API, 2, 2, "two"),
            (7, 7, API, 3, 3, "three"),
        ])
    );
}

#[test]
fn a_claim_map_that_names_claims_wrongly_is_refused_with_the_indexes() {
    let (scratch, ws) = four_claims("claim-refusals");
    write(&ws.join(API), EDITED);
    let refusal_of = |items: &[String]| {
        let map = saved(&scratch, "bad.yaml", &map_of("alpha", items));
        refused(&ws, &["add", "--module", "alpha", "--attribution", &map])
    };
    let indexes = |refusal: &Value| {
        (
            refusal["claimsNamedTwice"].clone(),
            refusal["claimsOutOfRange"].clone(),
            refusal["claimsLeftOut"].clone(),
        )
    };

    let twice = refusal_of(&[dropped(0), dropped(0), dropped(1), dropped(2)]);
    assert_eq!(
        indexes(&twice),
        (json!([0]), json!([]), json!([])),
        "{twice}"
    );

    let beyond = refusal_of(&[dropped(0), dropped(1), dropped(2), dropped(4)]);
    assert_eq!(
        indexes(&beyond),
        (json!([]), json!([4]), json!([])),
        "{beyond}"
    );

    let left_out = refusal_of(&[dropped(1)]);
    assert_eq!(
        indexes(&left_out),
        (json!([]), json!([]), json!([0, 2])),
        "{left_out}"
    );
    assert!(
        left_out["detail"].as_str().unwrap().contains("[0, 2]"),
        "{left_out}"
    );

    let extra = refusal_of(&[
        "  - claim: 0\n    drop: true\n    note: \"x\"\n".to_string(),
        dropped(1),
        dropped(2),
    ]);
    assert_eq!(extra["stoppedAt"]["line"], json!(5), "{extra}");

    let unnamed = refusal_of(&["  - drop: true\n    law: true\n".to_string(), dropped(0)]);
    assert_eq!(
        unnamed["stoppedAt"]["construct"],
        json!("claim entry"),
        "{unnamed}"
    );

    let word = refusal_of(&["  - claim: one\n    drop: true\n".to_string()]);
    assert_eq!(
        word["stoppedAt"]["construct"],
        json!("claim entry"),
        "{word}"
    );

    assert!(
        !ws.join(".napl/staging").is_dir()
            || std::fs::read_dir(ws.join(".napl/staging"))
                .unwrap()
                .next()
                .is_none()
    );
}

#[test]
fn an_unproven_claim_map_still_edits_the_record() {
    let (scratch, ws) = four_claims("claim-unproven");
    write(&ws.join(API), EDITED);
    let map = saved(
        &scratch,
        "claims.yaml",
        &map_of("alpha", &[dropped(0), dropped(1), dropped(2)]),
    );
    let answer = ok(
        &ws,
        &[
            "add",
            "--module",
            "alpha",
            "--attribution",
            &map,
            "--no-verify",
        ],
    );
    assert_eq!(answer["droppedClaims"].as_array().unwrap().len(), 3);
    install(&ws, &answer);
    assert_eq!(
        view(&ws),
        recorded_view(&[(9, 9, API, 4, 4, "four")]).replace("stale: false", "stale: true")
    );
}

#[test]
fn a_claim_index_on_a_module_with_nothing_recorded_is_out_of_range() {
    let (scratch, ws) = workspace("claim-first-add");
    write(&ws.join("crates/alpha/alpha.napl"), PROMPT);
    manifest(&ws, "alpha");
    write(&ws.join(API), CODE);
    let map = saved(&scratch, "claims.yaml", &map_of("alpha", &[dropped(0)]));
    let refusal = refused(&ws, &["add", "--module", "alpha", "--attribution", &map]);
    assert_eq!(refusal["claimsOutOfRange"], json!([0]), "{refusal}");
    assert_eq!(refusal["recordedClaimCount"], json!(0), "{refusal}");
}

#[test]
fn a_map_in_either_shape_of_today_records_the_same_bytes() {
    let (scratch, ws) = four_claims("claim-today");
    write(&ws.join(API), EDITED);
    let positional = saved(
        &scratch,
        "positional.yaml",
        &map_of(
            "alpha",
            &[
                entry((3, 3, API, 1, 1, "one, again")),
                entry((5, 5, API, 2, 2, "two, again")),
                entry((7, 7, API, 3, 3, "three, again")),
            ],
        ),
    );
    install(&ws, &staged(&ws, &positional));
    assert_eq!(
        view(&ws),
        recorded_view(&[
            (3, 3, API, 1, 1, "one, again"),
            (5, 5, API, 2, 2, "two, again"),
            (7, 7, API, 3, 3, "three, again"),
            (9, 9, API, 4, 4, "four"),
        ])
    );

    write(&ws.join(API), CODE);
    let complete = saved(
        &scratch,
        "complete.yaml",
        &map_of(
            "alpha",
            &[
                entry((3, 3, API, 1, 1, "a")),
                entry((5, 5, API, 2, 2, "b")),
                entry((7, 7, API, 3, 3, "c")),
                entry((9, 9, API, 4, 4, "d")),
            ],
        ),
    );
    install(&ws, &staged(&ws, &complete));
    assert_eq!(
        view(&ws),
        recorded_view(&[
            (3, 3, API, 1, 1, "a"),
            (5, 5, API, 2, 2, "b"),
            (7, 7, API, 3, 3, "c"),
            (9, 9, API, 4, 4, "d"),
        ])
    );
}

#[test]
fn blank_lines_added_and_removed_inside_a_range_carry_the_claim() {
    let code = "#[must_use]\npub fn one() -> u32 {\n\n    let x = 1;\n    x\n}\n";
    let prompt = "---\nmodule: alpha\ndeps: []\ntargets: [rust]\n---\n# alpha\n\nOne is one.\nAnd stays one.\n";
    let (_scratch, ws) = recorded("claim-blank", prompt, code, &[(3, 4, API, 1, 6, "one")]);

    write(
        &ws.join(API),
        "#[must_use]\n\npub fn one() -> u32 {\n    let x = 1;\n\n\n    x\n}\n",
    );
    write(
        &ws.join("crates/alpha/alpha.napl"),
        "---\nmodule: alpha\ndeps: []\ntargets: [rust]\n---\n# alpha\n\nOne is one.\n\nAnd stays one.\n",
    );
    install(&ws, &ok(&ws, &["add", "--module", "alpha"]));
    assert_eq!(view(&ws), recorded_view(&[(3, 5, API, 1, 8, "one")]));

    write(
        &ws.join(API),
        "pub fn one() -> u32 {\n    let x = 1;\n    x\n}\n",
    );
    let refusal = refused(&ws, &["add", "--module", "alpha"]);
    assert_eq!(
        refusal["listedClaims"][0]["affirmationNeeded"],
        json!(["code"]),
        "{refusal}"
    );
}

#[test]
fn check_lines_prints_the_numbers_prompt_lines_accepts() {
    let prompt = "---\nmodule: alpha\ndeps: []\ntargets: [rust]\n---\n:::docs\n# Title\n\nProse.\n:::\n\n# alpha\n\nOne is one.\n";
    let (scratch, ws) = workspace("claim-check-lines");
    write(&ws.join("crates/alpha/alpha.napl"), prompt);
    manifest(&ws, "alpha");
    write(&ws.join(API), CODE);

    let plain = ok(&ws, &["check", "crates/alpha/alpha.napl"]);
    assert_eq!(plain.get("lines"), None, "{plain}");
    let report = ok(&ws, &["check", "crates/alpha/alpha.napl", "--lines"]);
    assert_eq!(
        report["lines"],
        json!([
            {"fileLine": 12, "line": 1, "text": "# alpha"},
            {"fileLine": 13, "line": 2, "text": ""},
            {"fileLine": 14, "line": 3, "text": "One is one."},
        ]),
        "{report}"
    );

    let past = saved(
        &scratch,
        "past.yaml",
        &map_of("alpha", &[entry((4, 4, API, 1, 1, "x"))]),
    );
    refused(&ws, &["add", "--module", "alpha", "--attribution", &past]);
    let last = saved(
        &scratch,
        "last.yaml",
        &map_of("alpha", &[entry((3, 3, API, 1, 1, "x"))]),
    );
    staged(&ws, &last);
}

#[test]
fn add_help_states_the_claim_map() {
    let (_scratch, ws) = workspace("claim-help");
    let (code, out, err) = run(&ws, &["add", "--help"]);
    assert_eq!(code, 0, "{err}");
    let help = format!("{out}{err}");
    for member in ["entries[].claim", "entries[].drop", "claimsExample"] {
        assert!(help.contains(member), "{member} is not stated: {help}");
    }
}

#[test]
fn a_commit_retried_on_a_moved_head_keeps_the_claim_map_it_staged() {
    let (scratch, ws) = workspace("claim-rederive");
    let leaf = "crates/leaf/src/api.rs";
    let user = "crates/user/src/api.rs";
    write(
        &ws.join("crates/leaf/leaf.napl"),
        "---\nmodule: leaf\ndeps: []\ntargets: [rust]\n---\n# leaf\n\nLeaf answers.\n",
    );
    write(
        &ws.join("crates/user/user.napl"),
        "---\nmodule: user\ndeps: [leaf]\ntargets: [rust]\n---\n# user\n\nUser asks.\n\nUser asks again.\n",
    );
    manifest(&ws, "leaf");
    manifest(&ws, "user");
    commit_first(
        &scratch,
        &ws,
        "leaf",
        leaf,
        "pub fn answer() -> u32 { 1 }\n",
        &map_of("leaf", &[entry((3, 3, leaf, 1, 1, "answer"))]),
    );
    commit_first(
        &scratch,
        &ws,
        "user",
        user,
        "pub fn ask() -> u32 { 1 }\npub fn again() -> u32 { 2 }\n",
        &map_of(
            "user",
            &[
                entry((3, 3, user, 1, 1, "ask")),
                entry((5, 5, user, 2, 2, "again")),
            ],
        ),
    );

    write(&ws.join(user), "pub fn ask() -> u32 { 3 }\n");
    let map = saved(
        &scratch,
        "user.yaml",
        &map_of("user", &[named(0, (3, 3, user, 1, 1, "ask")), dropped(1)]),
    );
    ok(&ws, &["add", "--module", "user", "--attribution", &map]);
    write(
        &ws.join(leaf),
        "pub fn answer() -> u32 { 1 }\npub fn more() -> u64 { 2 }\n",
    );
    ok(&ws, &["add", "--module", "leaf"]);

    let report = ok(&ws, &["commit"]);
    assert_eq!(report["outcomes"][1]["retried"], json!(true), "{report}");
    assert_eq!(
        report["outcomes"][1]["outcome"],
        json!("success"),
        "{report}"
    );
}
