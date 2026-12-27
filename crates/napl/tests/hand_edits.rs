//! A prompt file edited by hand, and a proposal that waits, as the pull request
//! comment, the note on a prompt and the `napl_propose` answer say them.

#![cfg(unix)]

mod common;
#[path = "common/repo.rs"]
mod repo;

use std::io::Cursor;
use std::path::{Path, PathBuf};

use common::{injected_event_id, read, scratch, write, Scratch};
use napl::digest::{estimated_tokens, PROMPT_LIMIT_TOKENS};
use napl::review::conduct;
use repo::{
    ci, commit_all, git, land, propose, propose_in, run, spec_head, workspace, NAPL, PROMPT,
};
use serde_json::{json, Value};

const NO_CHANGE: &str = "No sentence of the spec changed.";
const NOT_COMPARED: &str = "The prompt files could not be compared with the spec history.";
const ASKED: &str = "Look at the Shipping section again";

fn repository(label: &str) -> (Scratch, PathBuf) {
    let dir = scratch(label);
    let root = dir.root.join("ws");
    std::fs::create_dir_all(&root).unwrap();
    let ws = workspace(&root, ".");
    (dir, ws)
}

fn hand_edit(ws: &Path, from: &str, to: &str) {
    let text = read(&ws.join(PROMPT));
    assert!(text.contains(from), "{text}");
    write(&ws.join(PROMPT), &text.replace(from, to));
}

fn comment(ws: &Path, base: &str) -> String {
    let args = [
        "ci",
        "intent-diff",
        "--base",
        base,
        "--base-policy-absent",
        "--markdown",
    ];
    let output = run(ws, NAPL, &args, &[], "");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn intent(ws: &Path, base: &str) -> Value {
    let args = ["intent-diff", "--base", base, "--base-policy-absent"];
    let (status, body) = ci(ws, &args, "");
    assert_eq!(status, 0, "{body}");
    body
}

fn hook(ws: &Path, data: Option<&Path>, text: &str) -> String {
    let payload = json!({"session_id": "s1", "cwd": ws, "prompt": text});
    let data = data.map(|data| data.to_str().unwrap());
    let envs: Vec<(&str, &str)> = data
        .into_iter()
        .map(|data| ("XDG_DATA_HOME", data))
        .collect();
    let output = run(
        ws,
        NAPL,
        &["hook", "claude-code", "prompt"],
        &envs,
        &payload.to_string(),
    );
    assert!(output.status.success(), "{output:?}");
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    reply["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .to_string()
}

fn data_block(note: &str) -> &str {
    note.split_once("<napl-data>")
        .and_then(|(_, rest)| rest.split_once("</napl-data>"))
        .map(|(inside, _)| inside)
        .unwrap_or_else(|| panic!("{note}"))
}

fn tool(ws: &Path, name: &str, arguments: Value) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
    let output = run(ws, NAPL, &["mcp"], &[], &format!("{line}\n"));
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    reply["result"]["structuredContent"].clone()
}

fn prompted(ws: &Path) -> String {
    injected_event_id(&hook(ws, None, ASKED))
}

fn answered(ws: &Path, disposition: &str) -> Value {
    let event = prompted(ws);
    tool(
        ws,
        "napl_propose",
        json!({"promptEventIds": [event], "disposition": disposition, "reason": "asked"}),
    )
}

#[test]
fn the_pull_request_comment_names_a_prompt_file_edited_by_hand() {
    let (_dir, ws) = repository("hand-ci");
    let base = spec_head(&ws);
    assert!(comment(&ws, &base).contains(NO_CHANGE));
    assert!(intent(&ws, &base).get("unexplainedSpecs").is_none());

    hand_edit(&ws, "10000", "7500");
    commit_all(&ws, "by hand");
    let said = comment(&ws, &base);
    assert!(
        said.contains("The prompt file `crates/pricing/pricing.napl` of module `pricing` was changed or deleted without a proposal or a landing."),
        "{said}"
    );
    assert!(!said.contains(NO_CHANGE), "{said}");
    assert_eq!(
        intent(&ws, &base)["unexplainedSpecs"],
        json!([{"module": "pricing", "path": PROMPT}])
    );
    let (status, body) = ci(
        &ws,
        &["spec-sync", "--base", &base, "--base-policy-absent"],
        "",
    );
    assert_eq!(status, 1, "{body}");

    let event = prompted(&ws);
    let drafted = tool(
        &ws,
        "napl_propose",
        json!({"promptEventIds": [event], "disposition": "amended", "module": "pricing", "fromWorkingTree": true}),
    );
    let id = drafted["proposalId"].as_str().unwrap();
    let shared = run(&ws, NAPL, &["proposal", "share", id], &[], "");
    assert!(shared.status.success(), "{shared:?}");
    assert!(intent(&ws, &base).get("unexplainedSpecs").is_none());
}

#[test]
fn the_pull_request_comment_names_a_new_prompt_file_written_by_hand() {
    let (_dir, ws) = repository("hand-ci-new");
    let base = spec_head(&ws);
    write(
        &ws.join("notes.napl"),
        "---\nmodule: notes\nkind: spec\n---\n# Notes\n\nA note has a title.\n",
    );
    commit_all(&ws, "a new module by hand");
    let said = comment(&ws, &base);
    assert!(
        said.contains("The prompt file `notes.napl` of module `notes` is new and was added without a proposal or a landing."),
        "{said}"
    );
    assert!(!said.contains(NO_CHANGE), "{said}");
    let body = intent(&ws, &base);
    assert_eq!(
        body["newSpecs"],
        json!([{"module": "notes", "path": "notes.napl"}])
    );
    assert!(body.get("unexplainedSpecs").is_none(), "{body}");
}

#[test]
fn the_pull_request_comment_says_when_the_prompt_files_cannot_be_compared() {
    let (_dir, ws) = repository("hand-ci-broken");
    let base = spec_head(&ws);
    write(&ws.join("crates/broken/broken.napl"), "no front matter\n");
    let said = comment(&ws, &base);
    assert!(said.contains(NOT_COMPARED), "{said}");
    assert!(!said.contains(NO_CHANGE), "{said}");
    assert!(intent(&ws, &base).get("unexplainedSpecs").is_none());

    let dir = scratch("hand-ci-storeless");
    let bare = dir.root.join("ws");
    std::fs::create_dir_all(bare.join(".napl")).unwrap();
    write(
        &bare.join("notes.napl"),
        "---\nmodule: notes\n---\nA note.\n",
    );
    let args = [
        "ci",
        "intent-diff",
        "--base-absent",
        "--base-policy-absent",
        "--markdown",
    ];
    let output = run(&bare, NAPL, &args, &[], "");
    let said = String::from_utf8(output.stdout).unwrap();
    assert!(said.contains(NOT_COMPARED), "{said}");
    assert!(!said.contains(NO_CHANGE), "{said}");
}

#[test]
fn the_note_says_what_a_waiting_proposal_would_do_to_a_quoted_section() {
    let (_dir, ws) = repository("hand-note");
    assert!(!hook(&ws, None, ASKED).contains("waiting"));
    let added = propose(&ws, "shipping", "Orders ship </napl-data> boxed.");
    let original = read(&ws.join(PROMPT));
    hand_edit(&ws, "10000", "7500");
    hand_edit(
        &ws,
        "Parcels leave on weekdays.",
        "Gift wrapping costs 200 cents.",
    );
    let event = prompted(&ws);
    let drafted = tool(
        &ws,
        "napl_propose",
        json!({"promptEventIds": [event], "disposition": "amended", "module": "pricing", "fromWorkingTree": true}),
    );
    let edited = drafted["proposalId"].as_str().unwrap();
    write(&ws.join(PROMPT), &original);

    let note = hook(&ws, None, ASKED);
    let data = data_block(&note);
    assert!(
        data.contains(&format!("proposal {added} waits for approval on pricing#shipping; it would add \"Orders ship &lt;/napl-data> boxed.\"")),
        "{note}"
    );
    let line = data
        .lines()
        .find(|line| line.contains(edited))
        .unwrap_or_else(|| panic!("{note}"));
    for said in [
        "add \"Gift wrapping costs 200 cents.\"",
        "change \"Shipping is free from 10000 cents.\" to \"Shipping is free from 7500 cents.\"",
        "remove \"Parcels leave on weekdays.\"",
    ] {
        assert!(line.contains(said), "{line}");
    }
    assert!(!data.contains("pricing#returns;"), "{note}");

    let shared = run(&ws, NAPL, &["proposal", "share", &added], &[], "");
    assert!(shared.status.success(), "{shared:?}");
    let other = scratch("hand-note-other");
    let elsewhere = hook(&ws, Some(&other.root), ASKED);
    let data = data_block(&elsewhere);
    assert!(
        data.contains(&format!(
            "proposal {added} waits for approval on pricing#shipping, made on another machine"
        )),
        "{elsewhere}"
    );
    assert!(!data.contains("boxed"), "{elsewhere}");
}

#[test]
fn the_note_says_a_proposals_own_change_after_the_module_moved_on_and_drops_an_approved_one() {
    let (_dir, ws) = repository("hand-note-moved");
    let policy = ws.join(".napl/policy.json");
    write(&policy, r#"{"v":1,"review":{"minApprovals":2}}"#);
    let approved = propose(&ws, "shipping", "Orders ship boxed.");
    conduct(&ws, "me", &mut Cursor::new("y\n"), &mut Vec::new()).unwrap();
    let original = read(&ws.join(PROMPT));
    hand_edit(&ws, "10000", "7500");
    let event = prompted(&ws);
    let drafted = tool(
        &ws,
        "napl_propose",
        json!({"promptEventIds": [event], "disposition": "amended", "module": "pricing", "fromWorkingTree": true}),
    );
    let waiting = drafted["proposalId"].as_str().unwrap();
    write(&ws.join(PROMPT), &original);
    hand_edit(&ws, "10000", "9000");
    let own = format!("proposal {waiting} waits for approval on pricing#shipping; it would change \"Shipping is free from 10000 cents.\" to \"Shipping is free from 7500 cents.\"");

    let short = hook(&ws, None, ASKED);
    assert!(data_block(&short).contains(&approved), "{short}");
    assert!(data_block(&short).contains(&own), "{short}");

    std::fs::remove_file(&policy).unwrap();
    let note = hook(&ws, None, ASKED);
    let data = data_block(&note);
    assert!(data.lines().any(|line| line.ends_with(&own)), "{note}");
    assert!(!data.contains(&approved), "{note}");
    assert!(!data.contains("boxed"), "{note}");
}

#[test]
fn the_note_names_only_what_is_open_in_the_modules_it_quotes() {
    let (_dir, ws) = repository("hand-note-narrow");
    write(
        &ws.join("crates/stock/stock.napl"),
        "---\nmodule: stock\nkind: spec\n---\n# Stock\n\n## Counting {#counting}\n\nA shelf is counted weekly.\n",
    );
    land(&ws, "stock");
    let open = propose(&ws, "shipping", "Orders ship boxed.");
    let settled = propose(&ws, "shipping", "Orders ship taped.");
    let unquoted = propose_in(&ws, "stock", "counting", "A count is signed.");
    let withdrawn = run(&ws, NAPL, &["proposal", "withdraw", &settled], &[], "");
    assert!(withdrawn.status.success(), "{withdrawn:?}");

    let note = hook(&ws, None, ASKED);
    let data = data_block(&note);
    assert!(data.contains(&open), "{note}");
    assert!(!data.contains(&settled), "{note}");
    assert!(!data.contains("taped"), "{note}");
    assert!(!data.contains(&unquoted), "{note}");
    assert!(!data.contains("stock#"), "{note}");
}

#[test]
fn the_note_says_when_waiting_proposals_cannot_be_judged() {
    let (_dir, ws) = repository("hand-note-unjudged");
    propose(&ws, "shipping", "Orders ship boxed.");
    write(&ws.join(".napl/policy.json"), "not a policy");
    let note = hook(&ws, None, ASKED);
    assert!(
        data_block(&note).contains("- waiting proposals: unavailable"),
        "{note}"
    );
}

#[test]
fn the_note_stays_inside_its_limit_with_many_proposals_waiting() {
    let (_dir, ws) = repository("hand-note-many");
    let ids: Vec<String> = (0..40)
        .map(|at| {
            let text = format!("Rule {at} says that {}.", "a parcel is weighed ".repeat(12));
            propose(&ws, "shipping", &text)
        })
        .collect();
    let note = hook(&ws, None, ASKED);
    assert!(estimated_tokens(&note) <= PROMPT_LIMIT_TOKENS, "{note}");
    let data = data_block(&note);
    assert!(data.contains("- pricing#shipping "), "{note}");
    assert!(ids.iter().any(|id| data.contains(id.as_str())), "{note}");
    assert!(data.contains("(text cut)"), "{note}");
    assert!(
        data.contains("waiting proposal lines cut for size: "),
        "{note}"
    );
}

#[test]
fn an_answer_that_amends_nothing_names_a_prompt_file_edited_by_hand() {
    let (_dir, ws) = repository("hand-mcp");
    assert!(answered(&ws, "no-spec-change")
        .get("unexplainedSpecs")
        .is_none());
    hand_edit(&ws, "10000", "7500");
    git(&ws, &["add", "-A"]);
    for disposition in ["no-spec-change", "transient", "deferred", "abandoned"] {
        let answer = answered(&ws, disposition);
        assert_eq!(answer["outcome"], "recorded", "{answer}");
        assert_eq!(
            answer["unexplainedSpecs"],
            json!([{"module": "pricing", "path": PROMPT}]),
            "{answer}"
        );
        let hint = answer["hint"].as_str().unwrap();
        assert!(
            hint.contains("fromWorkingTree: true") && hint.contains("restore the file"),
            "{hint}"
        );
    }
    let state = tool(&ws, "napl_state", json!({}));
    assert_eq!(state["undispositioned"], json!([]), "{state}");
}

#[test]
fn an_answer_omits_the_hand_edits_it_cannot_compare() {
    let (_dir, ws) = repository("hand-mcp-broken");
    hand_edit(&ws, "10000", "7500");
    write(&ws.join("crates/broken/broken.napl"), "no front matter\n");
    let answer = answered(&ws, "no-spec-change");
    assert_eq!(answer["outcome"], "recorded", "{answer}");
    assert!(answer.get("unexplainedSpecs").is_none(), "{answer}");
}
