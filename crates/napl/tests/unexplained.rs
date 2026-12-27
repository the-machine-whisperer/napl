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
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    code(&ws, CODE);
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
