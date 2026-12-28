mod common;

use std::io::{Cursor, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{capture_prompt, scratch, write, Scratch};
use napl::review::conduct;
use serde_json::{json, Value};

const CODE: &str = "\"\"\"Refund rules.\"\"\"\n\nLIMIT = 50\n\n\ndef refund(order, amount):\n    if amount > order.total:\n        raise ValueError(\"too much\")\n    order.balance -= amount\n    return order\n\n\ndef receipt(order):\n    return f\"refunded {order.id}\"\n";

const SPEC: &str = "---\nmodule: refunds\nkind: anchored\ncovers: [\"app/**\"]\n---\n# Refunds\n\nA refund above the order total is refused.\n\nA refund lowers the balance.\n\nA receipt names the order.\n";

const EXTRA: &str = "\n\ndef too_old(order):\n    return order.age_days > 30\n";

fn run(ws: &Path, args: &[&str], stdin: &str) -> (i32, Value) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .args(args)
        .current_dir(ws)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let answer = [&output.stdout, &output.stderr]
        .into_iter()
        .find_map(|bytes| serde_json::from_slice(bytes).ok())
        .unwrap_or(Value::Null);
    (output.status.code().unwrap(), answer)
}

fn ok(ws: &Path, args: &[&str]) -> Value {
    let (code, out) = run(ws, args, "");
    assert_eq!(code, 0, "napl {args:?} failed: {out}");
    out
}

fn land(ws: &Path, claims: &Value) {
    let file = ws.join("../claims.json");
    write(&file, &claims.to_string());
    let file = file.to_str().unwrap();
    ok(ws, &["add", "--module", "refunds", "--attribution", file]);
    ok(ws, &["commit"]);
}

fn code(ws: &Path, text: &str) {
    write(&ws.join("app/refunds.py"), text);
}

fn say(ws: &Path, sentence: &str) {
    let path = ws.join("requirements/refunds.napl");
    let text = std::fs::read_to_string(&path).unwrap();
    write(&path, &format!("{text}\n{sentence}\n"));
}

fn repository(label: &str) -> (Scratch, PathBuf) {
    repository_holding(label, &[])
}

/// The repository with these files present at its first landing, which claims
/// nothing in them.
fn repository_holding(label: &str, files: &[(&str, &str)]) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    code(&ws, CODE);
    for (path, text) in files {
        write(&ws.join(path), text);
    }
    ok(&ws, &["init"]);
    write(&ws.join("requirements/refunds.napl"), SPEC);
    land(
        &ws,
        &json!([
            {"sentence": {"promptLines": [8, 8]}, "path": "app/refunds.py", "lines": [7, 8]},
            {"sentence": {"promptLines": [10, 10]}, "path": "app/refunds.py", "lines": [9, 9]},
            {"sentence": {"promptLines": [12, 12]}, "path": "app/refunds.py", "lines": [13, 14]},
        ]),
    );
    assert_eq!(unexplained(&ws), json!([]));
    (scratch, ws)
}

fn changes(ws: &Path) -> Vec<Value> {
    ok(ws, &["drift"])["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| finding["type"] == "uncovered-change")
        .cloned()
        .collect()
}

fn unexplained(ws: &Path) -> Value {
    changes(ws)
        .iter()
        .map(|finding| json!([finding["path"], finding["lines"]]))
        .collect()
}

fn state(ws: &Path) -> Value {
    let log = ok(ws, &["log"])["entries"].clone();
    let name = log.as_array().unwrap().last().unwrap()["newState"].clone();
    ok(ws, &["show", name.as_str().unwrap()])["body"].clone()
}

fn healthy(ws: &Path) {
    assert_eq!(ok(ws, &["fsck"])["healthy"], true);
}

#[test]
fn landing_another_sentence_keeps_unexplained_code_in_drift_and_blame() {
    let (_scratch, ws) = repository("unexplained-e06");
    let first = state(&ws);
    assert!(
        first["coverage"]["app/refunds.py"]
            .as_object()
            .unwrap()
            .keys()
            .eq(["fileHash", "lineMap"]),
        "a state without marks keeps its shape: {first}"
    );
    code(&ws, &format!("{CODE}{EXTRA}"));
    let before = changes(&ws);
    assert_eq!(unexplained(&ws), json!([["app/refunds.py", [15, 18]]]));

    say(&ws, "A refund is written down.");
    land(
        &ws,
        &json!([{"sentence": {"promptLines": [14, 14]}, "path": "app/refunds.py", "lines": [9, 9]}]),
    );
    assert_eq!(changes(&ws), before);
    assert_eq!(
        state(&ws)["coverage"]["app/refunds.py"]["unexplained"],
        json!([{"lines": [15, 18]}])
    );
    assert_eq!(
        ok(&ws, &["blame", "app/refunds.py"])["unexplained"],
        json!([{"lines": [15, 18]}])
    );
    let (code, again) = run(&ws, &["add", "--module", "refunds"], "");
    assert_ne!(code, 0, "nothing is left to record: {again}");
    healthy(&ws);
}

#[test]
fn landing_with_no_spec_change_does_not_quiet_ci() {
    let (_scratch, ws) = repository("unexplained-e70");
    let base = std::fs::read_to_string(ws.join(".napl/store/HEAD")).unwrap();
    code(&ws, &format!("{CODE}{EXTRA}"));
    let diff = "diff --git a/app/refunds.py b/app/refunds.py\n--- a/app/refunds.py\n+++ b/app/refunds.py\n@@ -14,0 +15,4 @@\n+\n+\n+def too_old(order):\n+    return order.age_days > 30\n";
    let intent = ["ci", "intent-diff", "--base", base.trim(), "--hunks", "-"];
    let drift = ["ci", "drift", "--base-policy-absent", "--hunks", "-"];
    let hunks = run(&ws, &intent, diff).1["uncoveredHunks"].clone();
    assert_eq!(
        hunks,
        json!([{"module": "refunds", "path": "app/refunds.py", "lines": [15, 18]}])
    );

    ok(&ws, &["add", "--module", "refunds"]);
    ok(&ws, &["commit"]);
    assert_eq!(run(&ws, &intent, diff).1["uncoveredHunks"], hunks);
    let (code, checked) = run(&ws, &drift, diff);
    assert_eq!((code, &checked["conclusion"]), (0, &json!("warning")));
    write(&ws.join("block.json"), r#"{"v":1,"drift":{"ci":"block"}}"#);
    let blocked = ["ci", "drift", "--base-policy", "block.json", "--hunks", "-"];
    assert_eq!(run(&ws, &blocked, diff).0, 1);
}

#[test]
fn marks_move_through_later_landings_until_a_claim_takes_them() {
    let (_scratch, ws) = repository("unexplained-carry");
    code(&ws, &format!("{CODE}{EXTRA}"));
    say(&ws, "A refund is written down.");
    land(&ws, &json!([]));
    code(&ws, &format!("import os\n{CODE}{EXTRA}"));
    say(&ws, "A refund is audited.");
    land(
        &ws,
        &json!([{"sentence": {"promptLines": [16, 16]}, "path": "app/refunds.py", "lines": [1, 1]}]),
    );
    assert_eq!(unexplained(&ws), json!([["app/refunds.py", [16, 19]]]));

    say(&ws, "A refund after 30 days is refused.");
    land(
        &ws,
        &json!([{"sentence": {"promptLines": [18, 18]}, "path": "app/refunds.py", "lines": [18, 19]}]),
    );
    assert_eq!(unexplained(&ws), json!([["app/refunds.py", [16, 17]]]));
    land(
        &ws,
        &json!([{"sentence": {"promptLines": [18, 18]}, "path": "app/refunds.py", "lines": [16, 19]}]),
    );
    assert_eq!(unexplained(&ws), json!([]));
    assert!(state(&ws)["coverage"]["app/refunds.py"]
        .get("unexplained")
        .is_none());
    healthy(&ws);
}

#[test]
fn marks_go_when_their_lines_are_deleted_or_restored() {
    let (_scratch, ws) = repository("unexplained-revert");
    let raised = CODE.replace("LIMIT = 50", "LIMIT = 90");
    code(&ws, &format!("{raised}{EXTRA}"));
    land(&ws, &json!([]));
    let raised_again = CODE.replace("LIMIT = 50", "LIMIT = 95");
    code(&ws, &format!("{raised_again}{EXTRA}"));
    land(&ws, &json!([]));
    let both = json!([["app/refunds.py", [3, 3]], ["app/refunds.py", [15, 18]]]);
    assert_eq!(unexplained(&ws), both);

    code(&ws, &format!("{CODE}{EXTRA}"));
    assert_eq!(unexplained(&ws), json!([["app/refunds.py", [15, 18]]]));
    code(&ws, &raised_again);
    assert_eq!(unexplained(&ws), json!([["app/refunds.py", [3, 3]]]));
    code(&ws, &format!("{raised}{EXTRA}"));
    assert_eq!(unexplained(&ws), both, "an unexplained text is no record");
    code(&ws, CODE);
    assert_eq!(unexplained(&ws), json!([]));
    land(&ws, &json!([]));
    assert_eq!(unexplained(&ws), json!([]));
    code(&ws, &raised);
    assert_eq!(unexplained(&ws), json!([["app/refunds.py", [3, 3]]]));
}

#[test]
fn undoing_a_claimed_change_is_a_change_of_its_own() {
    let (_scratch, ws) = repository("unexplained-undo");
    let mixed = CODE
        .replace("LIMIT = 50", "LIMIT = 90")
        .replace("too much", "over the total");
    code(&ws, &mixed);
    land(
        &ws,
        &json!([{"sentence": {"promptLines": [8, 8]}, "path": "app/refunds.py", "lines": [7, 8]}]),
    );
    assert_eq!(unexplained(&ws), json!([["app/refunds.py", [3, 3]]]));
    code(&ws, CODE);
    assert_eq!(unexplained(&ws), json!([["app/refunds.py", [8, 8]]]));
}

#[test]
fn an_edit_under_a_claim_that_only_carried_over_is_unexplained() {
    let (_scratch, ws) = repository("unexplained-carried-claim");
    let whole_function =
        json!([{"sentence": {"promptLines": [8, 8]}, "path": "app/refunds.py", "lines": [6, 10]}]);
    land(&ws, &whole_function);
    code(&ws, &CODE.replace("too much", "over the total"));
    let before = changes(&ws);
    assert_eq!(unexplained(&ws), json!([["app/refunds.py", [8, 8]]]));
    let blamed = ok(&ws, &["blame", "app/refunds.py"]);
    assert_eq!(blamed["claims"][0]["lines"], json!([6, 10]), "{blamed}");
    land(&ws, &json!([]));
    assert_eq!(changes(&ws), before);
    land(&ws, &whole_function);
    assert_eq!(unexplained(&ws), json!([]));
}

#[test]
fn widened_covers_adopt_and_a_new_file_under_the_old_ones_is_a_change() {
    let (_scratch, ws) = repository("unexplained-adoption");
    write(&ws.join("lib/mail.py"), "def send():\n    pass\n");
    write(&ws.join("app/audit.py"), "def audit():\n    pass\n");
    write(
        &ws.join("requirements/refunds.napl"),
        &SPEC.replace("[\"app/**\"]", "[\"app/**\", \"lib/**\"]"),
    );
    land(&ws, &json!([]));
    assert_eq!(unexplained(&ws), json!([["app/audit.py", null]]));
    let coverage = state(&ws)["coverage"].clone();
    assert_eq!(
        coverage["app/audit.py"]["unexplained"],
        json!([{"lines": [1, 2]}])
    );
    assert!(coverage["lib/mail.py"].get("unexplained").is_none());
    land(
        &ws,
        &json!([{"sentence": {"promptLines": [12, 12]}, "path": "app/audit.py", "lines": [2, 2]}]),
    );
    assert_eq!(unexplained(&ws), json!([["app/audit.py", [1, 1]]]));
    write(&ws.join("lib/mail.py"), "def send():\n    return 1\n");
    land(&ws, &json!([]));
    assert_eq!(
        unexplained(&ws),
        json!([["app/audit.py", [1, 1]], ["lib/mail.py", [2, 2]]])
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

fn merged(ours: &Path, theirs: &Path) {
    let objects = Path::new(".napl/store/objects");
    copy_tree(&theirs.join(objects), &ours.join(objects));
    let head = common::head(theirs).unwrap();
    let out = ok(ours, &["merge", "--repair-head", "--theirs", &head]);
    assert_eq!(out["result"], "merged", "{out}");
}

#[test]
fn a_store_merge_joins_the_marks_of_both_branches() {
    let (scratch, ws) = repository("unexplained-merge");
    write(&ws.join("app/mail.py"), "SENDER = 1\nRETRY = 1\n");
    land(
        &ws,
        &json!([{"sentence": {"promptLines": [12, 12]}, "path": "app/mail.py", "lines": "file"}]),
    );
    let other = scratch.root.join("other/ws");
    copy_tree(&ws, &other);

    let extended = format!("{CODE}{EXTRA}");
    code(&ws, &extended);
    land(&ws, &json!([]));
    write(&other.join("app/mail.py"), "SENDER = 1\nRETRY = 9\n");
    land(&other, &json!([]));
    let third = scratch.root.join("third/ws");
    copy_tree(&ws, &third);

    merged(&ws, &other);
    write(&ws.join("app/mail.py"), "SENDER = 1\nRETRY = 9\n");
    let marks = json!([["app/mail.py", [2, 2]], ["app/refunds.py", [15, 18]]]);
    assert_eq!(unexplained(&ws), marks);
    healthy(&ws);
    write(&ws.join("app/mail.py"), "SENDER = 1\nRETRY = 1\n");
    assert_eq!(unexplained(&ws), json!([["app/refunds.py", [15, 18]]]));

    code(&other, &extended);
    say(&other, "A refund after 30 days is refused.");
    land(
        &other,
        &json!([{"sentence": {"promptLines": [14, 14]}, "path": "app/refunds.py", "lines": [17, 18]}]),
    );
    merged(&third, &other);
    write(&third.join("app/mail.py"), "SENDER = 1\nRETRY = 9\n");
    say(&third, "A refund after 30 days is refused.");
    assert_eq!(
        unexplained(&third),
        json!([["app/mail.py", [2, 2]], ["app/refunds.py", [15, 16]]])
    );
    healthy(&third);
}

const CHECKED: &str = "    if amount > order.total:\n        raise ValueError(\"too much\")\n";
const CLAIMED_BODY: [u32; 2] = [6, 10];

fn claims(prompt_line: u32, lines: Value) -> Value {
    json!([{"sentence": {"promptLines": [prompt_line, prompt_line]}, "path": "app/refunds.py", "lines": lines}])
}

fn removed(ws: &Path) -> Value {
    changes(ws)
        .iter()
        .map(|finding| json!([finding["lines"], finding["deleted"]]))
        .collect()
}

#[test]
fn lines_removed_inside_a_claimed_range_are_a_change_in_drift_and_ci() {
    let (_scratch, ws) = repository("deleted-ci");
    land(&ws, &claims(8, json!(CLAIMED_BODY)));
    code(&ws, &CODE.replace(CHECKED, ""));

    let found = changes(&ws);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0]["lines"], json!([6, 6]));
    assert_eq!(found[0]["deleted"], 2);
    assert_eq!(
        ok(&ws, &["blame", "app/refunds.py"])["unexplained"],
        json!([{"lines": [6, 6], "deleted": 2}])
    );

    let diff = |hunk: &str| {
        format!("diff --git a/app/refunds.py b/app/refunds.py\n--- a/app/refunds.py\n+++ b/app/refunds.py\n{hunk}")
    };
    let here = diff(
        "@@ -7,2 +6,0 @@\n-    if amount > order.total:\n-        raise ValueError(\"too much\")\n",
    );
    let elsewhere = diff("@@ -11,1 +8,0 @@\n-\n");
    let args = ["ci", "drift", "--base-policy-absent", "--hunks", "-"];
    let uncovered = |diff: &str| -> Vec<Value> {
        run(&ws, &args, diff).1["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|finding| finding["type"] == "uncovered-change")
            .cloned()
            .collect()
    };
    assert_eq!(uncovered(&here), found);
    assert_eq!(uncovered(&elsewhere), Vec::<Value>::new());

    ok(&ws, &["add", "--module", "refunds"]);
    ok(&ws, &["commit"]);
    assert_eq!(uncovered(&here), found);
    assert_eq!(changes(&ws), found);
    healthy(&ws);
}

#[test]
fn a_removal_stays_through_landings_until_the_text_is_back_or_a_claim_reaches_it() {
    let (_scratch, ws) = repository("deleted-marks");
    land(&ws, &claims(8, json!(CLAIMED_BODY)));
    let cut = CODE.replace(CHECKED, "");
    code(&ws, &cut);
    let before = changes(&ws);
    say(&ws, "A refund is written down.");
    land(&ws, &claims(14, json!([3, 3])));
    assert_eq!(changes(&ws), before);
    assert_eq!(
        state(&ws)["coverage"]["app/refunds.py"]["unexplained"],
        json!([{"lines": [6, 6], "deleted": 2}])
    );

    code(&ws, &format!("import os\n{cut}{EXTRA}"));
    say(&ws, "A refund is audited.");
    land(&ws, &claims(16, json!([1, 1])));
    assert_eq!(removed(&ws), json!([[[7, 7], 2], [[14, 17], null]]));

    code(&ws, &format!("import os\n{CODE}{EXTRA}"));
    assert_eq!(removed(&ws), json!([[[16, 19], null]]));
    code(&ws, &format!("import os\n{cut}"));
    assert_eq!(removed(&ws), json!([[[7, 7], 2]]));

    land(&ws, &claims(16, json!([10, 12])));
    assert_eq!(removed(&ws), json!([[[7, 7], 2]]));
    land(&ws, &claims(8, json!([8, 9])));
    assert_eq!(removed(&ws), json!([]));
    assert!(state(&ws)["coverage"]["app/refunds.py"]
        .get("unexplained")
        .is_none());
    code(&ws, &format!("import os\n{CODE}"));
    assert_eq!(removed(&ws), json!([[[8, 9], null]]));
    healthy(&ws);
}

#[test]
fn removed_blank_comment_first_and_last_lines_are_changes() {
    let (_scratch, ws) = repository("deleted-edges");
    code(&ws, &CODE.replace("\"\"\"Refund rules.\"\"\"\n", ""));
    assert_eq!(removed(&ws), json!([[[1, 1], 1]]));
    code(&ws, &CODE.replace("LIMIT = 50\n\n\n", "LIMIT = 50\n\n"));
    assert_eq!(removed(&ws).as_array().unwrap().len(), 1);
    code(&ws, "");
    assert_eq!(removed(&ws), json!([[[1, 1], 14]]));
    land(&ws, &json!([]));
    assert_eq!(removed(&ws), json!([[[1, 1], 14]]));
    land(&ws, &claims(8, json!("file")));
    assert_eq!(removed(&ws), json!([]));
}

#[test]
fn a_removal_stays_with_a_file_renamed_in_the_same_landing() {
    let (_scratch, ws) = repository("deleted-rename");
    let cut = CODE.replace(CHECKED, "");
    let moved = ws.join("app/rules.py");
    std::fs::remove_file(ws.join("app/refunds.py")).unwrap();
    write(&moved, &cut);
    let found = json!([[[6, 6], 2]]);
    assert_eq!(removed(&ws), found);
    land(&ws, &json!([]));
    assert_eq!(removed(&ws), found);
    write(&moved, &format!("{cut}{EXTRA}"));
    assert_eq!(removed(&ws), json!([[[6, 6], 2], [[13, 16], null]]));
}

fn seen_from(ws: &Path, head: &str) -> napl::kinds::Observed {
    let store = napl::disk::open(ws);
    let states = napl::compile::head_states(&store, Some(head)).unwrap();
    let recorded = napl::kinds::recorded(
        &store,
        &states,
        napl::kinds::ModuleKind::Anchored,
        "refunds",
    )
    .unwrap()
    .unwrap();
    let path = "requirements/refunds.napl";
    let text = std::fs::read_to_string(ws.join(path)).unwrap();
    let files = napl::workspace::covered_files(ws, &["app/**".to_string()]).unwrap();
    napl::kinds::observe(&store, path, &text, &files, &recorded).unwrap()
}

#[test]
fn a_state_is_judged_the_same_whatever_head_the_disk_names() {
    let (_scratch, ws) = repository("given-state");
    let first = common::head(&ws).unwrap();
    let raised = CODE.replace("LIMIT = 50", "LIMIT = 90");
    code(&ws, &raised.replace(CHECKED, ""));
    land(&ws, &json!([]));
    let given = common::head(&ws).unwrap();
    code(&ws, &format!("import os\n{CODE}"));
    let seen = seen_from(&ws, &given);
    assert_eq!(seen.unexplained["app/refunds.py"], [Some((1, 1))]);
    assert!(seen.deleted.is_empty());

    write(&ws.join(".napl/store/HEAD"), &format!("{first}\n"));
    assert_eq!(seen_from(&ws, &given), seen);
}

fn proposed(ws: &Path, event: &str, attribution: Option<Value>) -> Value {
    let mut call =
        json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "a refactor"});
    if let Some(attribution) = attribution {
        call["module"] = json!("refunds");
        call["attribution"] = attribution;
    }
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "napl_propose", "arguments": call}});
    run(ws, &["mcp"], &format!("{line}\n")).1["result"]["structuredContent"].clone()
}

fn approve(ws: &Path) {
    let decided = conduct(ws, "me", &mut Cursor::new("y\n"), &mut Vec::new()).unwrap();
    assert!(decided["decisions"][0]["landed"].is_string(), "{decided}");
}

#[test]
fn a_claims_only_landing_keeps_an_older_claim_whole_and_its_changes_reported() {
    let (_scratch, ws) = repository("deleted-adding");
    land(&ws, &claims(8, json!([3, 14])));
    let event = capture_prompt(&ws, "tidy the refunds");
    let edited = CODE
        .replace("LIMIT = 50", "LIMIT = 90")
        .replace("refunded {order.id}", "refund {order.id}");
    code(&ws, &edited.replace(CHECKED, ""));
    let live = || -> Vec<Value> {
        let blamed = ok(&ws, &["blame", "app/refunds.py"]);
        let listed = blamed["claims"].as_array().unwrap().iter();
        listed.map(|claim| claim["lines"].clone()).collect()
    };
    let (limit, gap, receipt) = (
        json!([[3, 3], null]),
        json!([[6, 6], 2]),
        json!([[12, 12], null]),
    );
    assert_eq!(removed(&ws), json!([limit, gap, receipt]));
    let mut held = live();

    proposed(&ws, &event, Some(claims(8, json!([12, 12]))));
    approve(&ws);

    held.push(json!([12, 12]));
    held.sort_by_key(|lines| lines[0].as_u64());
    assert_eq!(live(), held);
    assert_eq!(removed(&ws), json!([limit, gap]));

    let event = capture_prompt(&ws, "drop the check");
    code(
        &ws,
        &edited
            .replace(CHECKED, "")
            .replace("\n\n\ndef receipt", "\n\ndef receipt"),
    );
    let asked = proposed(&ws, &event, None);
    let answered: Vec<Value> = asked["unexplained"]
        .as_array()
        .unwrap()
        .iter()
        .map(|change| {
            assert_ne!(change["sentences"], json!([]), "{change}");
            json!([change["lines"], change["deleted"]])
        })
        .collect();
    assert_eq!(json!(answered), removed(&ws));
    assert_eq!(answered[..2], [limit, gap]);
    proposed(&ws, &event, Some(asked["attribution"].clone()));
    approve(&ws);
    assert_eq!(removed(&ws), json!([]));
    healthy(&ws);
}

const GONE: &str = "app/refunds.py";

fn tool(ws: &Path, arguments: Value) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "napl_propose", "arguments": arguments}});
    run(ws, &["mcp"], &format!("{line}\n")).1["result"]["structuredContent"].clone()
}

fn lost(ws: &Path) -> Value {
    changes(ws)
        .iter()
        .map(|finding| json!([finding["path"], finding["lines"], finding["deleted"]]))
        .collect()
}

fn uncovered_in_status(ws: &Path) -> Vec<Value> {
    ok(ws, &["status"])["driftFindings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|finding| finding["type"] == "uncovered-change")
        .cloned()
        .collect()
}

fn intent_hunks(ws: &Path, base: &str, diff: &str) -> Value {
    let args = ["ci", "intent-diff", "--base", base, "--hunks", "-"];
    run(ws, &args, diff).1["uncoveredHunks"].clone()
}

fn removal_diff(new_side: &str) -> String {
    let body: String = CODE.lines().map(|line| format!("-{line}\n")).collect();
    let mode = if new_side == "/dev/null" {
        "deleted file mode 100644\n"
    } else {
        ""
    };
    format!("diff --git a/{GONE} b/{GONE}\n{mode}--- a/{GONE}\n+++ {new_side}\n@@ -1,14 +0,0 @@\n{body}")
}

fn remove(ws: &Path) {
    std::fs::remove_file(ws.join(GONE)).unwrap();
}

fn empty(ws: &Path) {
    code(ws, "");
}

fn shows_until_explained(label: &str, take: fn(&Path), new_side: &str) {
    let (_scratch, ws) = repository(label);
    code(&ws, &format!("{CODE}{EXTRA}"));
    land(&ws, &json!([]));
    write(&ws.join("app/audit.py"), "def audit():\n    pass\n");
    land(&ws, &json!([]));
    let base = common::head(&ws).unwrap();
    let event = capture_prompt(&ws, "drop the refunds");
    take(&ws);
    std::fs::remove_file(ws.join("app/audit.py")).unwrap();

    let found = json!([[GONE, [1, 1], 14]]);
    assert_eq!(lost(&ws), found, "14 lines were explained, 18 were there");
    let drifted = changes(&ws);
    assert_eq!(uncovered_in_status(&ws), drifted);
    let hunk = json!([{"module": "refunds", "path": GONE, "lines": [1, 1], "deleted": 14}]);
    let diff = removal_diff(new_side);
    assert_eq!(intent_hunks(&ws, &base, &diff), hunk);
    let asked = tool(
        &ws,
        json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "a tidy up"}),
    );
    let answered = |asked: &Value| -> Value {
        asked["unexplained"]
            .as_array()
            .unwrap_or_else(|| panic!("{asked}"))
            .iter()
            .filter(|change| change["path"] == GONE)
            .map(|change| json!([change["path"], change["lines"], change["deleted"]]))
            .collect()
    };
    assert_eq!(answered(&asked), found);

    ok(&ws, &["add", "--module", "refunds"]);
    ok(&ws, &["commit"]);
    assert_eq!(changes(&ws), drifted);
    assert_eq!(uncovered_in_status(&ws), drifted);
    assert_eq!(intent_hunks(&ws, &base, &diff), hunk);
    let (exit, again) = run(&ws, &["add", "--module", "refunds"], "");
    assert_ne!(exit, 0, "nothing is left to record: {again}");
    code(&ws, CODE);
    let event = capture_prompt(&ws, "drop the refunds again");
    take(&ws);
    let later = tool(
        &ws,
        json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "a tidy up"}),
    );
    assert_eq!(answered(&later), found, "{later}");
    healthy(&ws);
}

#[test]
fn a_deleted_covered_file_is_a_change_until_it_is_explained() {
    shows_until_explained("gone-file", remove, "/dev/null");
}

#[test]
fn an_emptied_covered_file_reads_as_a_deleted_one() {
    shows_until_explained("gone-emptied", empty, &format!("b/{GONE}"));
}

#[test]
fn a_renamed_away_file_no_claim_followed_is_in_the_pull_request_findings() {
    let (_scratch, ws) = repository("gone-renamed");
    write(&ws.join("app/notes.py"), "NOTE = 1\nMORE = 2\n");
    write(&ws.join("lib/notes.py"), "NOTE = 1\nMORE = 2\n");
    write(
        &ws.join("requirements/refunds.napl"),
        &SPEC.replace("[\"app/**\"]", "[\"app/**\", \"lib/**\"]"),
    );
    land(&ws, &json!([]));
    let base = common::head(&ws).unwrap();
    std::fs::rename(ws.join("lib/notes.py"), ws.join("lib/memo.py")).unwrap();
    let diff = "diff --git a/lib/notes.py b/lib/memo.py\nsimilarity index 100%\nrename from lib/notes.py\nrename to lib/memo.py\n";
    let moved = intent_hunks(&ws, &base, diff);
    assert_eq!(moved, json!([]), "a file moved whole is no change");

    write(&ws.join("lib/memo.py"), "OTHER = 3\n");
    let hunks = intent_hunks(&ws, &base, diff);
    assert!(
        hunks
            .as_array()
            .unwrap()
            .iter()
            .any(|hunk| hunk["path"] == "lib/notes.py" && hunk["deleted"] == 2),
        "{hunks} {}",
        lost(&ws)
    );
}

fn refused_naming_file(ws: &Path, event: &str) {
    let by_line = claims(8, json!([1, 1]));
    let refusal = tool(
        ws,
        json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "a refactor", "module": "refunds",
            "attribution": [{"sentence": {"promptLines": [8, 8]}, "path": GONE, "lines": [1, 1]}]}),
    );
    let hint = refusal["refusal"]["hint"]
        .as_str()
        .unwrap_or_else(|| panic!("{refusal}"));
    assert!(hint.contains("\"file\""), "{refusal}");
    let file = ws.join("../claims.json");
    write(&file, &by_line.to_string());
    let args = [
        "add",
        "--module",
        "refunds",
        "--attribution",
        file.to_str().unwrap(),
    ];
    let (exit, refused) = run(ws, &args, "");
    assert_ne!(exit, 0, "{refused}");
    let detail = refused.to_string();
    assert!(detail.contains("\\\"file\\\""), "{detail}");
}

fn uncovered_refunds(ws: &Path) -> bool {
    changes(ws).iter().any(|finding| finding["path"] == GONE)
}

#[test]
fn a_file_claim_or_the_text_back_clears_a_deleted_or_emptied_file() {
    for (label, take) in [
        ("cleared-gone", remove as fn(&Path)),
        ("cleared-empty", empty),
    ] {
        let (_scratch, ws) = repository(label);
        let event = capture_prompt(&ws, "drop the refunds");
        take(&ws);
        refused_naming_file(&ws, &event);

        code(&ws, CODE);
        assert!(!uncovered_refunds(&ws), "{label}: the text is back");
        take(&ws);
        ok(&ws, &["add", "--module", "refunds"]);
        ok(&ws, &["commit"]);
        assert!(uncovered_refunds(&ws), "{label}");
        code(&ws, CODE);
        assert!(
            !uncovered_refunds(&ws),
            "{label}: the text is back after a landing"
        );
        take(&ws);

        let asked = tool(
            &ws,
            json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "a refactor"}),
        );
        assert!(asked["unexplained"].is_array(), "{asked}");
        land(&ws, &claims(8, json!("file")));
        assert!(!uncovered_refunds(&ws), "{label}: {:?}", changes(&ws));
        healthy(&ws);
    }
}

#[test]
fn the_skeleton_napl_propose_answers_with_explains_a_deleted_or_emptied_file_as_it_is() {
    for (label, take) in [
        ("skeleton-gone", remove as fn(&Path)),
        ("skeleton-empty", empty),
    ] {
        let (scratch, ws) = repository(label);
        let event = capture_prompt(&ws, "drop the refunds");
        take(&ws);
        let asked = tool(
            &ws,
            json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "a refactor"}),
        );
        let skeleton = asked["attribution"].clone();
        assert!(
            skeleton
                .as_array()
                .is_some_and(|claims| !claims.is_empty()
                    && claims.iter().all(|claim| claim["lines"] == "file")),
            "{asked}"
        );
        let proposed = tool(
            &ws,
            json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "a refactor", "module": "refunds", "attribution": skeleton}),
        );
        let id = proposed["proposalId"]
            .as_str()
            .unwrap_or_else(|| panic!("{proposed}"));
        ok(&ws, &["proposal", "share", id]);
        let base = common::head(&ws).unwrap();
        let new_side = if label == "skeleton-gone" {
            "/dev/null"
        } else {
            "b/app/refunds.py"
        };
        let hunks = intent_hunks(&ws, &base, &removal_diff(new_side));
        assert_eq!(hunks[0]["proposal"], id, "{hunks}");
        let elsewhere = scratch.root.join("elsewhere/ws");
        copy_tree(&ws, &elsewhere);
        approve(&ws);
        approve(&elsewhere);
        assert_eq!(changes(&ws), Vec::<Value>::new(), "{label}");
        assert_eq!(
            changes(&elsewhere),
            Vec::<Value>::new(),
            "{label}: a checkout that holds only the shared proposal"
        );
        assert_eq!(
            state(&ws)["coverage"].get(GONE).is_some(),
            label == "skeleton-empty"
        );
        healthy(&ws);
    }
}

#[test]
fn the_skeleton_of_an_amendment_names_a_deleted_file_as_a_file() {
    let (_scratch, ws) = repository("skeleton-amended");
    let event = capture_prompt(&ws, "drop the refunds");
    remove(&ws);
    let mut call = json!({"promptEventIds": [event], "disposition": "amended", "module": "refunds",
        "ops": [{"op": "add-sentence", "section": "refunds", "text": "Refunds are no longer handled here."}]});
    let asked = tool(&ws, call.clone());
    let skeleton = asked["attribution"].clone();
    assert_eq!(skeleton[0]["lines"], "file", "{asked}");
    assert_eq!(skeleton[0]["path"], GONE, "{asked}");
    call["attribution"] = skeleton;
    let proposed = tool(&ws, call);
    assert!(proposed["proposalId"].is_string(), "{proposed}");
    assert!(proposed.get("unclaimed").is_none(), "{proposed}");
    approve(&ws);
    assert_eq!(changes(&ws), Vec::<Value>::new());
    healthy(&ws);
}

#[test]
fn a_merge_drops_a_deleted_file_that_one_side_explained() {
    let (scratch, ws) = repository("gone-merged");
    let other = scratch.root.join("other/ws");
    copy_tree(&ws, &other);
    remove(&ws);
    land(&ws, &json!([]));
    remove(&other);
    land(&other, &claims(8, json!("file")));

    merged(&ws, &other);
    assert_eq!(changes(&ws), Vec::<Value>::new());
    healthy(&ws);
}

#[test]
fn a_shared_proposal_keeps_a_deleted_file_beside_changed_lines() {
    let (scratch, ws) = repository("gone-shared");
    write(&ws.join("app/mail.py"), "SENDER = 1\nRETRY = 1\n");
    land(
        &ws,
        &json!([{"sentence": {"promptLines": [12, 12]}, "path": "app/mail.py", "lines": "file"}]),
    );
    let base = common::head(&ws).unwrap();
    let event = capture_prompt(&ws, "move the mail out");
    std::fs::remove_file(ws.join("app/mail.py")).unwrap();
    code(
        &ws,
        &CODE.replace("order.balance -= amount", "order.balance -= amount + 0"),
    );
    let asked = tool(
        &ws,
        json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "a move"}),
    );
    let proposed = tool(
        &ws,
        json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "a move", "module": "refunds", "attribution": asked["attribution"]}),
    );
    let id = proposed["proposalId"]
        .as_str()
        .unwrap_or_else(|| panic!("{asked} {proposed}"));
    ok(&ws, &["proposal", "share", id]);
    let elsewhere = scratch.root.join("elsewhere/ws");
    copy_tree(&ws, &elsewhere);
    let diff = "diff --git a/app/mail.py b/app/mail.py\ndeleted file mode 100644\n--- a/app/mail.py\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-SENDER = 1\n-RETRY = 1\ndiff --git a/app/refunds.py b/app/refunds.py\n--- a/app/refunds.py\n+++ b/app/refunds.py\n@@ -9 +9 @@\n-    order.balance -= amount\n+    order.balance -= amount + 0\n";
    for checkout in [&ws, &elsewhere] {
        let hunks = intent_hunks(checkout, &base, diff);
        let named: Vec<&Value> = hunks
            .as_array()
            .unwrap()
            .iter()
            .map(|hunk| &hunk["proposal"])
            .collect();
        assert_eq!(named, [&json!(id), &json!(id)], "{hunks}");
        approve(checkout);
        assert_eq!(changes(checkout), Vec::<Value>::new());
        healthy(checkout);
    }
}

fn drafted(ws: &Path, event: &str, lines: &str) -> Value {
    tool(
        ws,
        json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "a refactor", "module": "refunds",
            "attribution": [{"sentence": {"promptLines": [8, 8]}, "path": GONE, "lines": lines}]}),
    )
}

#[test]
fn a_file_claim_explains_a_removal_only_when_it_was_drafted_on_it() {
    let (_scratch, ws) = repository("gone-drafted-before");
    let event = capture_prompt(&ws, "drop the refunds");
    code(&ws, &format!("{CODE}{EXTRA}"));
    let proposed = drafted(&ws, &event, "file");
    assert!(proposed["proposalId"].is_string(), "{proposed}");
    remove(&ws);
    conduct(&ws, "me", &mut Cursor::new("y\n"), &mut Vec::new()).unwrap();
    assert_eq!(lost(&ws), json!([[GONE, [1, 1], 14]]));

    let (_scratch, ws) = repository("gone-drafted-after");
    let event = capture_prompt(&ws, "drop the refunds");
    remove(&ws);
    let proposed = drafted(&ws, &event, "file");
    assert!(proposed["proposalId"].is_string(), "{proposed}");
    code(&ws, "def other():\n    pass\n");
    conduct(&ws, "me", &mut Cursor::new("y\n"), &mut Vec::new()).unwrap();
    assert!(uncovered_refunds(&ws), "{:?}", changes(&ws));
}

#[test]
fn a_claim_on_a_deleted_file_leaves_the_sentence_its_other_claims() {
    let (_scratch, ws) = repository("gone-other-claims");
    write(&ws.join("app/mail.py"), "SENDER = 1\n");
    land(
        &ws,
        &json!([{"sentence": {"promptLines": [12, 12]}, "path": "app/mail.py", "lines": "file"}]),
    );
    std::fs::remove_file(ws.join("app/mail.py")).unwrap();
    land(
        &ws,
        &json!([{"sentence": {"promptLines": [8, 8]}, "path": "app/mail.py", "lines": "file"}]),
    );
    assert_eq!(changes(&ws), Vec::<Value>::new());
    let claims = state(&ws)["claims"].clone();
    assert!(
        claims
            .as_array()
            .unwrap()
            .iter()
            .any(|claim| claim["path"] == GONE && claim["lines"] == json!([7, 8])),
        "{claims}"
    );
    assert!(state(&ws)["coverage"].get("app/mail.py").is_none());
    healthy(&ws);
}

const LEDGER: &str =
    "def book(order):\n    return order.id\n\n\ndef close(order):\n    order.open = False\n    return True\n";

const EDITED: &str =
    "def book(order):\n    return order.id\n\n\ndef close(order):\n    return False\n";

fn rename(ws: &Path, from: &str, to: &str) {
    std::fs::rename(ws.join(from), ws.join(to)).unwrap();
}

fn reported(ws: &Path) -> Vec<Value> {
    changes(ws)
        .iter()
        .map(|finding| json!([finding["path"], finding["lines"], finding["deleted"]]))
        .collect()
}

fn landed_again(ws: &Path, sentence: &str) {
    say(ws, sentence);
    land(ws, &json!([]));
}

#[test]
fn a_moved_file_is_no_change_for_an_anchored_module() {
    let files = [
        ("app/ledger.py", LEDGER),
        ("app/a.py", "A = 1\n"),
        ("app/b.py", "A = 1\n"),
    ];
    let (_scratch, ws) = repository_holding("moved-anchored", &files);
    for (from, to) in [
        ("app/ledger.py", "app/books.py"),
        ("app/a.py", "app/c.py"),
        ("app/b.py", "app/d.py"),
        ("app/refunds.py", "app/returns.py"),
    ] {
        rename(&ws, from, to);
    }
    assert_eq!(reported(&ws), Vec::<Value>::new(), "before the landing");
    landed_again(&ws, "A refund is written down.");
    assert_eq!(reported(&ws), Vec::<Value>::new(), "and after it");
    healthy(&ws);

    rename(&ws, "app/books.py", "app/journal.py");
    write(&ws.join("app/journal.py"), EDITED);
    assert_eq!(
        reported(&ws).len(),
        2,
        "a file renamed and rewritten is one gone and one new"
    );
}

#[test]
fn marks_go_with_a_moved_file_and_end_when_the_text_is_back() {
    let (_scratch, ws) = repository_holding("moved-marked", &[("app/ledger.py", LEDGER)]);
    write(&ws.join("app/ledger.py"), EDITED);
    code(&ws, &CODE.replace("LIMIT = 50", "LIMIT = 60"));
    landed_again(&ws, "A refund is written down.");
    let marked = json!([
        ["app/ledger.py", [6, 6], null],
        ["app/refunds.py", [3, 3], null],
    ]);
    assert_eq!(json!(reported(&ws)), marked);

    rename(&ws, "app/ledger.py", "app/books.py");
    rename(&ws, "app/refunds.py", "app/returns.py");
    let moved = json!([
        ["app/books.py", [6, 6], null],
        ["app/returns.py", [3, 3], null],
    ]);
    assert_eq!(json!(reported(&ws)), moved, "before the landing");
    landed_again(&ws, "A refund is counted.");
    assert_eq!(json!(reported(&ws)), moved, "and after it");
    landed_again(&ws, "A refund is dated.");
    assert_eq!(json!(reported(&ws)), moved);

    write(&ws.join("app/books.py"), LEDGER);
    write(&ws.join("app/returns.py"), CODE);
    assert_eq!(reported(&ws), Vec::<Value>::new(), "the text is back");
    landed_again(&ws, "A refund is signed.");
    assert_eq!(reported(&ws), Vec::<Value>::new());
    healthy(&ws);
}

#[test]
fn removed_lines_go_with_a_moved_file() {
    let (_scratch, ws) = repository_holding("moved-removed", &[("app/ledger.py", LEDGER)]);
    write(
        &ws.join("app/ledger.py"),
        &LEDGER.replace("    order.open = False\n", ""),
    );
    landed_again(&ws, "A refund is written down.");
    assert_eq!(json!(reported(&ws)), json!([["app/ledger.py", [5, 5], 1]]));
    rename(&ws, "app/ledger.py", "app/books.py");
    let moved = json!([["app/books.py", [5, 5], 1]]);
    assert_eq!(json!(reported(&ws)), moved);
    landed_again(&ws, "A refund is counted.");
    assert_eq!(json!(reported(&ws)), moved);
    write(&ws.join("app/books.py"), LEDGER);
    assert_eq!(reported(&ws), Vec::<Value>::new());
    healthy(&ws);
}
