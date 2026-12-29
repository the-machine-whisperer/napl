mod common;

use std::io::{Cursor, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{capture_prompt, data_home, napl_json, plain, read, scratch, write, Scratch};
use napl::review::{conduct, pending_items, Item};
use serde_json::{json, Value};

const PROMPT_PATH: &str = "requirements/pricing.napl";
const CODE_PATH: &str = "app/pricing.py";
const CODE: &str = "def total(items):\n    return sum(price for _, price in items)\n\n\ndef discount(amount, percent):\n    return amount - amount * percent / 100\n\n\ndef shown(amount):\n    return round(amount, 2)\n";
const PROMPT: &str = "---\nmodule: pricing\nkind: anchored\ncovers: [\"app/**\"]\n---\n# Pricing\n\n## Totals\n\nThe total of a cart is the sum of its item prices.\n\n## Discounts\n\nA discount takes a percentage off an amount.\n";
const TOTAL: &str = "The total of a cart is the sum of its item prices.";
const DISCOUNT: &str = "A discount takes a percentage off an amount.";

fn sentences(root: &Path) -> Vec<Value> {
    napl_json(root, &["status", "--module", "pricing"])["plan"]["sentences"]
        .as_array()
        .unwrap()
        .clone()
}

fn sentence(root: &Path, text: &str) -> Value {
    sentences(root)
        .into_iter()
        .find(|sentence| plain(&sentence["text"]) == text)
        .unwrap()
}

fn claim(root: &Path, text: &str, lines: [u32; 2]) -> Value {
    json!({"sentence": sentence(root, text)["id"], "path": CODE_PATH, "lines": lines})
}

fn anchored(label: &str) -> (Scratch, PathBuf) {
    let dir = scratch(label);
    let root = dir.root.join("ws");
    write(&root.join(CODE_PATH), CODE);
    write(&root.join(PROMPT_PATH), PROMPT);
    std::fs::create_dir_all(root.join(".napl")).unwrap();
    let claims = dir.root.join("claims.json");
    let listed = json!([
        claim(&root, TOTAL, [1, 2]),
        claim(&root, DISCOUNT, [5, 6]),
        claim(&root, DISCOUNT, [9, 10]),
    ]);
    write(&claims, &listed.to_string());
    let claims = claims.to_str().unwrap();
    napl_json(
        &root,
        &["add", "--module", "pricing", "--attribution", claims],
    );
    napl_json(&root, &["commit"]);
    (dir, root)
}

fn run(root: &Path, args: &[&str], input: &str) -> Vec<u8> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .args(args)
        .current_dir(root)
        .env("XDG_DATA_HOME", data_home())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{input}").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    output.stdout
}

fn propose(root: &Path, arguments: &Value) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "napl_propose", "arguments": arguments}});
    let reply: Value = serde_json::from_slice(&run(root, &["mcp"], &line.to_string())).unwrap();
    reply["result"]["structuredContent"].clone()
}

fn shell(root: &Path, edits: &[(&str, &str)]) {
    let path = root.join(CODE_PATH);
    let text = edits.iter().fold(read(&path), |text, (from, to)| {
        assert!(text.contains(from), "no {from:?}");
        text.replace(from, to)
    });
    write(&path, &text);
}

fn edit_tool(root: &Path, edits: &[(&str, &str)]) {
    shell(root, edits);
    let payload = json!({"session_id": "test-session", "cwd": root, "tool_name": "Edit", "tool_input": {"file_path": root.join(CODE_PATH)}});
    run(
        root,
        &["hook", "claude-code", "post-tool"],
        &payload.to_string(),
    );
}

const FACTORED: (&str, &str) = (
    "return amount - amount * percent / 100",
    "return amount * (1 - percent / 100)",
);
const SPELLED: (&str, &str) = ("return round(amount, 2)", "return round(amount, ndigits=2)");

fn no_change(event: &str) -> Value {
    json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "a refactor"})
}

fn sent_back(event: &str, attribution: &Value) -> Value {
    let mut call = no_change(event);
    call["module"] = json!("pricing");
    call["attribution"] = attribution.clone();
    call
}

fn proposals(root: &Path) -> Vec<Value> {
    napl_json(root, &["proposal", "list"])["proposals"]
        .as_array()
        .unwrap()
        .clone()
}

fn uncovered(root: &Path) -> Vec<Value> {
    napl_json(root, &["drift"])["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| finding["type"] == "uncovered-change")
        .map(|finding| finding["lines"].clone())
        .collect()
}

fn claimed(root: &Path, text: &str) -> Vec<Value> {
    sentence(root, text)["claims"]
        .as_array()
        .unwrap()
        .iter()
        .map(|claim| claim["lines"].clone())
        .collect()
}

fn approved(root: &Path, id: &Value) -> Value {
    let input: String = pending_items(root, "me")
        .unwrap()
        .iter()
        .map(|item| match item {
            Item::Proposal(found) if id == found.as_str() => "y\n",
            _ => "s\n",
        })
        .collect();
    let reviewed = conduct(root, "me", &mut Cursor::new(input), &mut Vec::new()).unwrap();
    reviewed["decisions"][0].clone()
}

fn asks_about_line_six(label: &str, change: fn(&Path, &[(&str, &str)])) {
    let (_dir, root) = anchored(label);
    let quiet = propose(&root, &no_change(&capture_prompt(&root, "what is this")));
    for member in ["unexplained", "hint", "attribution", "unexplainedRefused"] {
        assert!(quiet.get(member).is_none(), "{quiet}");
    }
    let event = capture_prompt(&root, "tidy the discount");
    change(&root, &[FACTORED]);

    let answer = propose(&root, &no_change(&event));

    let discount = sentence(&root, DISCOUNT)["id"].clone();
    assert_eq!(answer["outcome"], "recorded", "{answer}");
    assert_eq!(
        answer["unexplained"],
        json!([{"module": "pricing", "path": CODE_PATH, "lines": [6, 6], "sentences": [discount]}])
    );
    assert_eq!(
        answer["attribution"],
        json!([claim(&root, DISCOUNT, [6, 6])])
    );
    let hint = answer["hint"].as_str().unwrap();
    assert!(
        hint.contains("module \"pricing\"") && hint.contains(DISCOUNT),
        "{hint}"
    );
    assert!(hint.contains("that are true:\n<napl-data>\n"), "{hint}");
    assert_eq!(uncovered(&root), [json!([6, 6])]);
    assert_eq!(propose(&root, &no_change(&event)), answer);
    assert!(proposals(&root).is_empty());
}

#[test]
fn no_spec_change_is_answered_with_the_lines_an_edit_tool_changed() {
    asks_about_line_six("reconcile-edit", edit_tool);
}

#[test]
fn no_spec_change_is_answered_with_the_lines_a_shell_command_changed() {
    asks_about_line_six("reconcile-shell", shell);
}

#[test]
fn the_skeleton_sent_back_lands_claims_and_no_text() {
    let (_dir, root) = anchored("reconcile-lands");
    let event = capture_prompt(&root, "tidy the discount");
    shell(&root, &[FACTORED]);
    let asked = propose(&root, &no_change(&event));

    let call = sent_back(&event, &asked["attribution"]);
    let drafted = propose(&root, &call);

    assert_eq!(drafted["outcome"], "proposed", "{drafted}");
    assert_eq!(drafted["policy"]["needsApproval"], true);
    assert!(drafted.get("unexplained").is_none(), "{drafted}");
    let listed = proposals(&root);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], drafted["proposalId"]);
    assert_eq!(listed[0]["summary"], "a refactor");
    assert_eq!(propose(&root, &call), drafted);
    assert_eq!(proposals(&root).len(), 1);
    assert_eq!(uncovered(&root), [json!([6, 6])]);

    let decided = approved(&root, &drafted["proposalId"]);

    assert!(decided["landed"].is_string(), "{decided}");
    assert_eq!(
        napl_json(&root, &["drift"])["findings"],
        json!([]),
        "nothing is left to explain"
    );
    assert_eq!(read(&root.join(PROMPT_PATH)), PROMPT);
    assert_eq!(
        claimed(&root, DISCOUNT),
        [json!([5, 5]), json!([6, 6]), json!([9, 10])]
    );
    assert_eq!(claimed(&root, TOTAL), [json!([1, 2])]);
    let retried = propose(&root, &call);
    assert_eq!(retried["outcome"], "landed", "{retried}");
    assert_eq!(retried["proposalId"], drafted["proposalId"]);
}

#[test]
fn lines_nobody_claimed_stay_unexplained_under_a_claim_the_sentence_keeps() {
    let (_dir, root) = anchored("reconcile-rest");
    let event = capture_prompt(&root, "tidy the discount");
    shell(
        &root,
        &[
            FACTORED,
            ("def discount(amount, percent)", "def discount(amount, off)"),
        ],
    );
    shell(&root, &[SPELLED]);
    let asked = propose(&root, &no_change(&event));
    assert_eq!(asked["attribution"].as_array().unwrap().len(), 2, "{asked}");

    let drafted = propose(
        &root,
        &sent_back(&event, &json!([claim(&root, DISCOUNT, [9, 9])])),
    );
    assert_eq!(
        drafted["unexplained"],
        json!([
            asked["unexplained"][0],
            {"module": "pricing", "path": CODE_PATH, "lines": [10, 10], "sentences": [sentence(&root, DISCOUNT)["id"]]},
        ]),
        "{drafted}"
    );
    assert_eq!(
        drafted["attribution"][0],
        claim(&root, DISCOUNT, [9, 9]),
        "the draft this call would replace keeps its claims"
    );
    let decided = approved(&root, &drafted["proposalId"]);

    assert!(decided["landed"].is_string(), "{decided}");
    assert_eq!(uncovered(&root), [json!([5, 6]), json!([10, 10])]);
}

#[test]
fn a_line_changed_while_the_proposal_waited_is_not_explained_by_an_older_claim() {
    let (_dir, root) = anchored("reconcile-later");
    let long = CODE.replace(
        "    return round(amount, 2)\n",
        "    cents = round(amount, 2)\n    label = str(cents)\n    return label\n",
    );
    write(&root.join(CODE_PATH), &long);
    let first = capture_prompt(&root, "show a label");
    let call = json!({"promptEventIds": [first], "disposition": "no-spec-change", "module": "pricing", "attribution": [claim(&root, DISCOUNT, [9, 12])]});
    approved(&root, &propose(&root, &call)["proposalId"]);
    assert!(uncovered(&root).is_empty());

    let second = capture_prompt(&root, "rename the label");
    shell(
        &root,
        &[(
            "cents = round(amount, 2)",
            "cents = round(amount, ndigits=2)",
        )],
    );
    let asked = propose(&root, &no_change(&second));
    let drafted = propose(&root, &sent_back(&second, &asked["attribution"]));
    shell(&root, &[("label = str(cents)", "label = repr(cents)")]);
    let decided = approved(&root, &drafted["proposalId"]);

    assert!(decided["landed"].is_string(), "{decided}");
    assert_eq!(uncovered(&root), [json!([11, 11])]);
    assert!(claimed(&root, DISCOUNT).contains(&json!([10, 10])));
}

#[test]
fn a_disposition_that_sets_the_prompt_aside_needs_a_reason() {
    let (_dir, root) = anchored("reconcile-reason");
    let event = capture_prompt(&root, "run the tests");
    for disposition in ["transient", "deferred", "abandoned"] {
        let mut call = json!({"promptEventIds": [event], "disposition": disposition});
        for reason in [None, Some(" ")] {
            if let Some(reason) = reason {
                call["reason"] = json!(reason);
            }
            let refused = propose(&root, &call);
            assert_eq!(refused["refusal"]["code"], "usage", "{refused}");
            assert_eq!(refused["refusal"]["where"], "reason", "{refused}");
        }
        call["reason"] = json!("a one-off run");
        assert_eq!(propose(&root, &call)["outcome"], "recorded");
    }
}

#[test]
fn claims_whose_lines_are_all_rewritten_supersede_the_proposal() {
    let (_dir, root) = anchored("reconcile-gone");
    let event = capture_prompt(&root, "tidy the discount");
    shell(&root, &[FACTORED]);
    let asked = propose(&root, &no_change(&event));
    let drafted = propose(&root, &sent_back(&event, &asked["attribution"]));
    let head = napl_json(&root, &["drift"])["head"].clone();
    shell(&root, &[(FACTORED.1, "raise ValueError(percent)")]);

    let decided = approved(&root, &drafted["proposalId"]);

    assert_eq!(decided["superseded"], "claims-gone", "{decided}");
    let listed = proposals(&root);
    assert_eq!(listed[0]["state"], "superseded");
    assert_eq!(listed[0]["reason"], "claims-gone");
    assert_eq!(napl_json(&root, &["drift"])["head"], head);
    assert_eq!(uncovered(&root), [json!([6, 6])]);
}

#[test]
fn claims_alone_are_refused_beside_text_nobody_approved_and_a_broken_prompt_is_named() {
    let (_dir, root) = anchored("reconcile-refused");
    let event = capture_prompt(&root, "tidy the discount");
    shell(&root, &[FACTORED]);
    let asked = propose(&root, &no_change(&event));
    let stale = json!([{"sentence": "99.0:0000000000000000", "path": CODE_PATH, "lines": [6, 6]}]);
    let refused = propose(&root, &sent_back(&event, &stale));
    assert_eq!(refused["refusal"]["code"], "sentence-not-found");

    write(
        &root.join(PROMPT_PATH),
        &PROMPT.replace(TOTAL, "Totals are free."),
    );
    let refused = propose(&root, &sent_back(&event, &asked["attribution"]));
    assert_eq!(refused["refusal"]["where"], "module", "{refused}");
    let answer = propose(&root, &no_change(&event));
    assert!(answer.get("attribution").is_none(), "{answer}");
    assert!(answer["hint"].as_str().unwrap().contains("fromWorkingTree"));
    assert!(proposals(&root).is_empty());

    write(&root.join(PROMPT_PATH), "no frontmatter\n");
    let answer = propose(&root, &no_change(&event));
    assert_eq!(answer["outcome"], "recorded", "{answer}");
    assert!(
        answer["unexplainedRefused"]
            .as_str()
            .is_some_and(|why| why.starts_with("<napl-data>\n")),
        "{answer}"
    );
}

#[test]
fn an_auto_policy_lands_claims_without_a_person() {
    let (_dir, root) = anchored("reconcile-auto");
    write(
        &root.join(napl::review::POLICY_FILE),
        r#"{"v":1,"mode":"auto"}"#,
    );
    conduct(&root, "me", &mut Cursor::new("y\n"), &mut Vec::new()).unwrap();
    let event = capture_prompt(&root, "tidy the discount");
    shell(&root, &[FACTORED]);
    let asked = propose(&root, &no_change(&event));

    let answer = propose(&root, &sent_back(&event, &asked["attribution"]));

    assert_eq!(answer["outcome"], "landed", "{answer}");
    assert!(answer.get("unexplained").is_none(), "{answer}");
    assert!(uncovered(&root).is_empty());
}
