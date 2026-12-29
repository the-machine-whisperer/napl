mod common;

use std::io::{Cursor, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{capture_prompt, data_home, napl_json, plain, read, scratch, write, Scratch};
use napl::proposals;
use napl::review::{conduct, pending_items, Item};
use serde_json::{json, Value};

const PROMPT_PATH: &str = "requirements/pricing.napl";
const CODE_PATH: &str = "app/pricing.py";
const CODE: &str = "def total(items):\n    return sum(price for _, price in items)\n\n\ndef discount(amount, percent):\n    return amount - amount * percent / 100\n";
const PROMPT: &str = "---\nmodule: pricing\nkind: anchored\ncovers: [\"app/**\"]\n---\n# Pricing\n\n## Totals\n\nThe total of a cart is the sum of its item prices.\n\n## Discounts\n\nA discount takes a percentage off an amount.\n";
const TOTAL: &str = "The total of a cart is the sum of its item prices.";
const DISCOUNT: &str = "A discount takes a percentage off an amount.";
const FLOOR: &str = "A discount never takes the amount below zero.";

fn sentence_id(root: &Path, text: &str) -> String {
    napl_json(root, &["status", "--module", "pricing"])["plan"]["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .find(|sentence| plain(&sentence["text"]) == text)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn claim(sentence: &str, lines: [u32; 2]) -> Value {
    json!({"sentence": sentence, "path": CODE_PATH, "lines": lines})
}

fn anchored(label: &str) -> (Scratch, PathBuf) {
    let dir = scratch(label);
    let root = dir.root.join("ws");
    write(&root.join(CODE_PATH), CODE);
    write(&root.join(PROMPT_PATH), PROMPT);
    std::fs::create_dir_all(root.join(".napl")).unwrap();
    let claims = dir.root.join("claims.json");
    write(
        &claims,
        &json!([
            claim(&sentence_id(&root, TOTAL), [1, 2]),
            claim(&sentence_id(&root, DISCOUNT), [5, 6]),
        ])
        .to_string(),
    );
    land(&root, Some(&claims));
    (dir, root)
}

fn land(root: &Path, claims: Option<&Path>) {
    let mut args = vec!["add", "--module", "pricing"];
    if let Some(claims) = claims {
        args.extend(["--attribution", claims.to_str().unwrap()]);
    }
    napl_json(root, &args);
    napl_json(root, &["commit"]);
}

fn edit(root: &Path, path: &str, from: &str, to: &str) {
    let text = read(&root.join(path));
    assert!(text.contains(from), "{path} holds no {from:?}");
    write(&root.join(path), &text.replace(from, to));
}

fn floored(root: &Path) {
    edit(
        root,
        CODE_PATH,
        "return amount - amount * percent / 100",
        "return max(0, amount - amount * percent / 100)",
    );
}

fn tool(root: &Path, name: &str, arguments: Value) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .args(["mcp", "--workspace", root.to_str().unwrap()])
        .current_dir(root)
        .env("XDG_DATA_HOME", data_home())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
    writeln!(child.stdin.take().unwrap(), "{line}").unwrap();
    let output = child.wait_with_output().unwrap();
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    reply["result"]["structuredContent"].clone()
}

fn amended(event: &str, ops: Value, attribution: Value) -> Value {
    json!({"promptEventIds": [event], "disposition": "amended", "module": "pricing", "ops": ops, "attribution": attribution})
}

fn id_of(answer: &Value) -> String {
    answer["proposalId"]
        .as_str()
        .unwrap_or_else(|| panic!("{answer}"))
        .to_string()
}

fn add(section: &str, text: &str) -> Value {
    json!([{"op": "add-sentence", "section": section, "text": text}])
}

fn open_proposals(root: &Path) -> Vec<String> {
    napl_json(root, &["proposal", "list"])["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|one| one["id"].as_str().unwrap().to_string())
        .collect()
}

fn answering(root: &Path, id: &str, answers: &str) -> String {
    let items = pending_items(root, "me").unwrap();
    let page: Vec<&String> = items
        .iter()
        .filter_map(|item| match item {
            Item::Proposal(found) => Some(found),
            _ => None,
        })
        .filter(|found| proposals::find(root, found).unwrap().state == "proposed")
        .collect();
    let number = page.iter().position(|found| *found == id);
    let first = match number.filter(|_| page.len() > 1) {
        Some(at) => format!("{}\n{answers}\n", at + 1),
        None => String::new(),
    };
    let alone = items.iter().filter_map(|item| match item {
        Item::Proposal(found) if page.len() > 1 && page.contains(&found) => None,
        Item::Proposal(found) if found == id => Some(answers),
        _ => Some("s\n"),
    });
    first + &alone.collect::<String>()
}

fn approved(root: &Path, id: &str) -> Value {
    let input = answering(root, id, "y\n");
    let reviewed = conduct(root, "me", &mut Cursor::new(input), &mut Vec::new()).unwrap();
    let decided = reviewed["decisions"][0].clone();
    assert!(decided["landed"].is_string(), "{reviewed}");
    decided
}

fn auto_policy(root: &Path) {
    write(
        &root.join(napl::review::POLICY_FILE),
        r#"{"v":1,"mode":"auto"}"#,
    );
    conduct(root, "me", &mut Cursor::new("y\n"), &mut Vec::new()).unwrap();
}

#[test]
fn a_mark_of_an_earlier_landing_and_an_edit_under_a_carried_claim_are_listed() {
    let (_dir, root) = anchored("unclaimed-marks");
    edit(&root, CODE_PATH, "return sum(", "return max(0, sum(");
    edit(&root, CODE_PATH, "in items)", "in items))");
    land(&root, None);
    let event = capture_prompt(&root, "a discount never goes below zero");
    floored(&root);

    let ops = add("discounts", FLOOR);
    let answer = tool(
        &root,
        "napl_propose",
        amended(&event, ops.clone(), json!([])),
    );

    assert_eq!(
        answer["unclaimed"],
        json!([
            {"path": CODE_PATH, "lines": [2, 2]},
            {"path": CODE_PATH, "lines": [6, 6]},
        ]),
        "{answer}"
    );
    let hint = answer["hint"].as_str().unwrap();
    assert!(hint.contains("module, ops and promptEventIds"), "{hint}");
    assert!(!hint.contains("fromWorkingTree"), "{hint}");

    let again = tool(
        &root,
        "napl_propose",
        amended(&event, ops, answer["attribution"].clone()),
    );
    assert!(again.get("unclaimed").is_none(), "{again}");
    assert_eq!(open_proposals(&root), [id_of(&again)]);
}

#[test]
fn the_hint_of_a_working_tree_draft_names_from_working_tree_and_its_repeat_replaces_it() {
    let (_dir, root) = anchored("unclaimed-tree");
    let event = capture_prompt(&root, "a discount never goes below zero");
    floored(&root);
    edit(&root, PROMPT_PATH, DISCOUNT, &format!("{DISCOUNT} {FLOOR}"));
    let call = json!({"promptEventIds": [event], "disposition": "amended", "module": "pricing", "fromWorkingTree": true});

    let answer = tool(&root, "napl_propose", call.clone());

    assert_eq!(
        answer["unclaimed"],
        json!([{"path": CODE_PATH, "lines": [6, 6]}]),
        "{answer}"
    );
    let hint = answer["hint"].as_str().unwrap();
    assert!(
        hint.contains("the same module, fromWorkingTree: true and promptEventIds"),
        "{hint}"
    );
    assert!(!hint.contains("ops"), "{hint}");

    let mut repeat = call;
    repeat["attribution"] = answer["attribution"].clone();
    let again = tool(&root, "napl_propose", repeat);
    assert!(again.get("refusal").is_none(), "{again}");
    assert!(again.get("unclaimed").is_none(), "{again}");
    assert_eq!(open_proposals(&root), [id_of(&again)]);
}

#[test]
fn the_sentences_a_hint_quotes_stand_between_the_data_tags() {
    let (_dir, root) = anchored("unclaimed-quoted");
    let event = capture_prompt(&root, "a discount never goes below zero");
    floored(&root);
    edit(&root, PROMPT_PATH, DISCOUNT, &format!("{DISCOUNT} {FLOOR}"));
    edit(
        &root,
        PROMPT_PATH,
        FLOOR,
        &format!("{FLOOR} A discount is logged."),
    );
    let call = json!({"promptEventIds": [event], "disposition": "amended", "module": "pricing", "fromWorkingTree": true});

    let answer = tool(&root, "napl_propose", call);

    let hint = answer["hint"].as_str().unwrap();
    let (_, quoted) = hint
        .split_once("it implements:\n<napl-data>\n")
        .unwrap_or_else(|| panic!("{hint}"));
    assert!(
        quoted.contains("A discount is logged.") && quoted.contains("\n</napl-data>"),
        "{hint}"
    );
}

#[test]
fn a_claim_on_a_sentence_another_landing_rewrote_is_listed_when_the_sentence_is_gone() {
    let (_dir, root) = anchored("unclaimed-gone");
    let discount = sentence_id(&root, DISCOUNT);
    let first = tool(
        &root,
        "napl_propose",
        amended(
            &capture_prompt(&root, "totals are rounded"),
            add("totals", "A total is rounded to two decimals."),
            json!([claim(&discount, [5, 6])]),
        ),
    );
    let second = tool(
        &root,
        "napl_propose",
        amended(
            &capture_prompt(&root, "any amount"),
            json!([{"op": "modify-sentence", "sentence": discount, "text": "A discount takes a percentage off any amount."}]),
            json!([]),
        ),
    );
    approved(&root, &id_of(&second));

    let decided = approved(&root, &id_of(&first));

    assert_eq!(
        decided["unclaimed"],
        json!([claim(&discount, [5, 6])]),
        "{decided}"
    );
}

#[test]
fn a_claim_dropped_when_an_altered_amendment_is_approved_is_listed() {
    let (_dir, root) = anchored("unclaimed-adopted");
    let discount = sentence_id(&root, DISCOUNT);
    edit(
        &root,
        PROMPT_PATH,
        "[\"app/**\"]",
        "[\"app/**\", \"lib/**\"]",
    );
    edit(
        &root,
        PROMPT_PATH,
        TOTAL,
        &format!("{TOTAL} A total is never negative."),
    );
    let drafted = tool(
        &root,
        "napl_propose",
        json!({"promptEventIds": [capture_prompt(&root, "libraries too")], "disposition": "amended", "module": "pricing",
            "fromWorkingTree": true, "attribution": [claim(&discount, [5, 6])]}),
    );
    write(
        &root.join(PROMPT_PATH),
        &PROMPT
            .replace("[\"app/**\"]", "[\"app/**\", \"srv/**\"]")
            .replace(DISCOUNT, "Prices are in cents."),
    );
    let shown = napl_json(&root, &["proposal", "show", &id_of(&drafted)]);
    assert_eq!(
        shown["reason"], "the module changed text the approver saw",
        "{shown}"
    );

    let decided = approved(&root, &id_of(&drafted));

    assert_eq!(
        decided["unclaimed"],
        json!([claim(&discount, [5, 6])]),
        "{decided}"
    );
}

#[test]
fn a_policy_landing_answers_with_what_it_could_not_claim_and_a_retry_repeats_it() {
    let (_dir, root) = anchored("unclaimed-auto");
    auto_policy(&root);
    let discount = sentence_id(&root, DISCOUNT);
    let call = amended(
        &capture_prompt(&root, "say it in two sentences"),
        json!([{"op": "modify-sentence", "sentence": discount, "text": "A discount takes a percentage off. It takes it off an amount."}]),
        json!([claim(&discount, [5, 6])]),
    );

    let answer = tool(&root, "napl_propose", call.clone());

    assert_eq!(answer["outcome"], "landed", "{answer}");
    let listed = json!([claim(&discount, [5, 6])]);
    assert_eq!(answer["unclaimed"], listed, "{answer}");
    let retried = tool(&root, "napl_propose", call);
    assert_eq!(retried["outcome"], "landed", "{retried}");
    assert_eq!(retried["unclaimed"], listed, "{retried}");
}
