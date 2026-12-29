#![cfg(unix)]

mod common;
#[path = "common/repo.rs"]
mod repo;

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use common::{display, injected_event_id, local_area, napl_json, scratch, write};
use napl::event_store::{clock, record, ulid};
use napl::review::{conduct, pending_items, Item, Probe};
use repo::{git, run, workspace, NAPL};
use serde_json::{json, Value};

const KEY: &str = concat!("ghp_", "Zq7Xv2Lm9Kp4Rt6Wy1Bn8Cd3Fg5Hj0Sa2De4");
const DENIED: &str = "Bluefinch";
const LEAD: &str = "Rotate the leaked token";
const WITHHELD: &str = "prompt text withheld: .napl/redact.json does not read";
const DAY_MILLIS: u64 = 24 * 60 * 60 * 1000;
const DIGEST_CUT: usize = 80;
const HINT_CUT: usize = 40;
const STATUS_CUT: usize = 120;
const PROMPTS_CUT: usize = 200;
const REVIEW_CUT: usize = 300;

fn asked(cut: usize) -> String {
    let mut text = String::from(LEAD);
    while text.len() + 24 < cut {
        text.push_str(" now");
    }
    format!("{text} {KEY} before friday")
}

#[derive(Default)]
struct Shown {
    wrong: Vec<String>,
}

impl Shown {
    fn look(&mut self, place: &str, output: &str, expected: &str) {
        let excerpt: String = output
            .find(expected)
            .map(|at| {
                output[at..]
                    .chars()
                    .take_while(|c| *c != '\n')
                    .take(340)
                    .collect()
            })
            .unwrap_or_default();
        println!("SHOWN | {place} | {excerpt}");
        if KEY.as_bytes().windows(8).any(|part| {
            output
                .as_bytes()
                .windows(part.len())
                .any(|window| window == part)
        }) {
            self.wrong.push(format!("{place} quotes the key"));
        }
        if !output.contains(expected) {
            self.wrong
                .push(format!("{place} lacks {expected:?}: {output}"));
        }
    }

    fn clean(&mut self, place: &str, output: &str) {
        self.look(place, output, LEAD);
    }

    fn withheld(&mut self, place: &str, output: &str) {
        self.look(place, output, WITHHELD);
        if output.contains(LEAD) {
            self.wrong.push(format!("{place} holds prompt text"));
        }
    }

    fn done(self) {
        assert!(self.wrong.is_empty(), "{}", self.wrong.join("\n"));
    }
}

fn hook(ws: &Path, event: &str, extra: Value) -> String {
    let mut payload = json!({"session_id": "s1", "cwd": ws});
    for (key, value) in extra.as_object().into_iter().flatten() {
        payload[key] = value.clone();
    }
    let output = run(
        ws,
        NAPL,
        &["hook", "claude-code", event],
        &[],
        &payload.to_string(),
    );
    assert!(output.status.success());
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    reply["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn prompt(ws: &Path, text: &str) -> String {
    injected_event_id(&hook(ws, "prompt", json!({"prompt": text})))
}

fn mcp(ws: &Path, method: &str, params: Value) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let output = run(ws, NAPL, &["mcp"], &[], &format!("{line}\n"));
    serde_json::from_slice(&output.stdout).unwrap()
}

fn tool(ws: &Path, name: &str, arguments: Value) -> Value {
    mcp(
        ws,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )["result"]["structuredContent"]
        .clone()
}

fn status(ws: &Path) -> Value {
    let output = run(ws, NAPL, &["status"], &[], "");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn set_aside(ws: &Path, event: &str) {
    let answer = tool(
        ws,
        "napl_propose",
        json!({"promptEventIds": [event], "disposition": "deferred", "reason": "after the release"}),
    );
    assert_eq!(answer["outcome"], "recorded", "{answer}");
}

fn line_of<'a>(context: &'a str, held: &[&str]) -> &'a str {
    context
        .lines()
        .find(|line| held.iter().all(|part| line.contains(part)))
        .unwrap_or_default()
}

fn text_of(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn old_prompt(ws: &Path, text: &str, days: u64) -> String {
    let now = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let made = now - days * DAY_MILLIS;
    let id = ulid::encode(made, 7);
    let event = json!({"event": "prompt", "harness": "claude-code", "session": "old", "cwd": ws, "prompt": text, "at": clock::rfc3339(made)});
    let segment = local_area(ws)
        .join("segments")
        .join(format!("{id}-1.jsonl"));
    std::fs::write(segment, record::frame(&record::event(&id, event))).unwrap();
    id
}

fn removed_checkout(main: &Path, text: &str) {
    let linked = main.parent().unwrap().join("linked");
    git(
        main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "linked",
            linked.to_str().unwrap(),
        ],
    );
    hook(&linked, "session-start", json!({}));
    prompt(&linked, text);
    git(
        main,
        &["worktree", "remove", "--force", linked.to_str().unwrap()],
    );
}

fn gap_detail(value: &Value) -> String {
    value["captureGaps"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|gap| gap["reason"] == "checkout-gone")
        .map(|gap| text_of(&gap["detail"]).to_string())
        .unwrap_or_default()
}

fn unreadable(ws: &Path) {
    write(&ws.join(".napl/redact.json"), "{");
}

#[test]
fn status_quotes_no_secret_and_honours_the_deny_list() {
    let dir = scratch("preview-status");
    let ws = workspace(&dir.root.join("ws"), "");
    write(
        &ws.join(".napl/redact.json"),
        &json!({"v": 1, "deny": [DENIED]}).to_string(),
    );
    set_aside(&ws, &prompt(&ws, &asked(STATUS_CUT)));
    prompt(&ws, &asked(STATUS_CUT));
    prompt(&ws, &format!("{LEAD} of {DENIED}"));
    let report = status(&ws);
    let mut shown = Shown::default();
    let open = &report["undispositioned"];
    shown.clean(
        "status undispositioned preview",
        text_of(&open[0]["preview"]),
    );
    shown.clean(
        "status set-aside preview",
        text_of(&report["setAside"][0]["preview"]),
    );
    shown.clean("status as printed", &report.to_string());
    assert!(!report.to_string().contains(DENIED), "{report}");
    shown.done();
}

#[test]
fn the_session_start_digest_quotes_no_secret() {
    let dir = scratch("preview-digest");
    let ws = workspace(&dir.root.join("ws"), "");
    let aside = prompt(&ws, &asked(DIGEST_CUT));
    set_aside(&ws, &aside);
    let open = prompt(&ws, &asked(DIGEST_CUT));
    let old = old_prompt(&ws, &asked(DIGEST_CUT), 80);
    let digest = hook(&ws, "session-start", json!({}));
    let mut shown = Shown::default();
    shown.clean("digest open prompt", line_of(&digest, &["- ", &open, "\""]));
    shown.clean(
        "digest set-aside prompt",
        line_of(&digest, &[&aside, "reason:"]),
    );
    shown.clean(
        "digest expiring prompt",
        line_of(&digest, &[&old, "goes after"]),
    );
    shown.clean("session-start digest as printed", &digest);
    let delegated = hook(&ws, "subagent-start", json!({"agent_id": "a1"}));
    shown.clean("subagent-start digest", &delegated);
    let note = hook(&ws, "prompt", json!({"prompt": asked(DIGEST_CUT)}));
    shown.look(
        "prompt note (quotes no prompt)",
        &note,
        "this prompt is event",
    );
    shown.done();
}

#[test]
fn mcp_answers_quote_no_secret() {
    let dir = scratch("preview-mcp");
    let ws = workspace(&dir.root.join("ws"), "");
    set_aside(&ws, &prompt(&ws, &asked(STATUS_CUT)));
    prompt(&ws, &asked(PROMPTS_CUT));
    prompt(&ws, &asked(STATUS_CUT));
    prompt(&ws, &asked(HINT_CUT));
    let state = tool(&ws, "napl_state", json!({}));
    let mut shown = Shown::default();
    shown.clean(
        "napl_state undispositioned preview",
        text_of(&state["undispositioned"][1]["preview"]),
    );
    shown.clean(
        "napl_state set-aside preview",
        text_of(&state["setAside"][0]["preview"]),
    );
    shown.clean("napl_state as answered", &state.to_string());
    let reply = mcp(&ws, "prompts/get", json!({"name": "napl-reconcile"}));
    shown.clean(
        "prompts/get napl-reconcile",
        text_of(&reply["result"]["messages"][0]["content"]["text"]),
    );
    let reply = mcp(&ws, "resources/read", json!({"uri": "napl://state/digest"}));
    shown.clean(
        "resources/read napl://state/digest",
        text_of(&reply["result"]["contents"][0]["text"]),
    );
    let refused = tool(
        &ws,
        "napl_propose",
        json!({"promptEventIds": ["unknown"], "disposition": "no-spec-change"}),
    );
    shown.clean(
        "napl_propose refusal of an unknown id",
        &refused.to_string(),
    );
    shown.done();
}

#[test]
fn the_gap_record_of_a_removed_checkout_quotes_no_secret() {
    let dir = scratch("preview-gap");
    let main = workspace(&dir.root.join("main"), "");
    removed_checkout(&main, &asked(DIGEST_CUT));
    let digest = hook(&main, "session-start", json!({}));
    let mut shown = Shown::default();
    shown.clean("digest checkout-gone line", line_of(&digest, &["is gone"]));
    shown.clean("status capture gap", &gap_detail(&status(&main)));
    let detail = gap_detail(&tool(&main, "napl_state", json!({})));
    assert!(
        detail.starts_with("<napl-data>\n") && detail.ends_with("\n</napl-data>"),
        "{detail}"
    );
    shown.clean("napl_state capture gap", &detail);
    let stored: String = std::fs::read_dir(local_area(&main).join("segments"))
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert!(
        !stored.contains(LEAD) && !stored.contains(KEY),
        "the gap record holds prompt text: {stored}"
    );
    shown.done();
}

const CODE: &str = "def total(items):\n    return sum(price for _, price in items)\n";
const CODE_PATH: &str = "app/pricing.py";
const ANCHORED_PATH: &str = "requirements/pricing.napl";
const ANCHORED: &str = "---\nmodule: totals\nkind: anchored\ncovers: [\"app/**\"]\n---\n# Totals\n\n## Totals\n\nThe total of a cart is the sum of its item prices.\n";

fn anchored(root: &Path, scratch_root: &Path) {
    write(&root.join(CODE_PATH), CODE);
    write(&root.join(ANCHORED_PATH), ANCHORED);
    let planned = napl_json(root, &["status", "--module", "totals"]);
    let claims = scratch_root.join("claims.json");
    write(
        &claims,
        &json!([{"sentence": planned["plan"]["sentences"][0]["id"], "path": CODE_PATH, "lines": [1, 2]}])
            .to_string(),
    );
    napl_json(
        root,
        &[
            "add",
            "--module",
            "totals",
            "--attribution",
            &display(&claims),
        ],
    );
    napl_json(root, &["commit"]);
}

fn proposed(ws: &Path, event: &str) -> String {
    let answer = tool(
        ws,
        "napl_propose",
        json!({"promptEventIds": [event], "disposition": "amended", "module": "pricing", "rationale": "members asked",
            "ops": [{"op": "add-sentence", "section": "shipping", "text": "Members get free shipping."}]}),
    );
    text_of(&answer["proposalId"]).to_string()
}

fn elicited(ws: &Path, event: &str) -> String {
    let probe = Probe {
        terminal: false,
        verifiable: true,
        markers: Vec::new(),
        ancestors: Vec::new(),
        elicitation: Vec::new(),
    };
    let mut session = napl::mcp::Session::new(Some(ws.to_path_buf())).with_presence(probe);
    let initialize = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"capabilities": {"elicitation": {}}}});
    napl::mcp::handle_line(&mut session, &initialize.to_string()).unwrap();
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "napl_propose", "arguments": {
        "promptEventIds": [event], "disposition": "amended", "module": "pricing", "rationale": "members asked",
        "ops": [{"op": "add-sentence", "section": "returns", "text": "Members return for free."}]}}});
    let asked = napl::mcp::handle_line(&mut session, &call.to_string()).unwrap();
    assert_eq!(asked["method"], "elicitation/create", "{asked}");
    text_of(&asked["params"]["message"]).to_string()
}

fn reviewed(ws: &Path, input: &str) -> String {
    let mut screen = Vec::new();
    conduct(ws, "me", &mut Cursor::new(input.to_string()), &mut screen).unwrap();
    String::from_utf8(screen).unwrap()
}

fn number(ws: &Path, id: &str) -> usize {
    1 + pending_items(ws, "me")
        .unwrap()
        .iter()
        .position(|item| *item == Item::Proposal(id.to_string()))
        .unwrap()
}

fn unexplained_change(ws: &Path, text: &str) {
    let event = prompt(ws, text);
    write(&ws.join(CODE_PATH), &format!("{CODE}\n\nLIMIT = 3\n"));
    hook(
        ws,
        "post-tool",
        json!({"tool_name": "Write", "tool_input": {"file_path": ws.join(CODE_PATH)}}),
    );
    tool(
        ws,
        "napl_propose",
        json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "a constant"}),
    );
}

fn review_workspace(label: &str) -> (common::Scratch, PathBuf, String) {
    let dir = scratch(label);
    let ws = workspace(&dir.root.join("ws"), "");
    anchored(&ws, &dir.root);
    unexplained_change(&ws, &asked(REVIEW_CUT));
    let id = proposed(&ws, &prompt(&ws, &asked(REVIEW_CUT)));
    (dir, ws, id)
}

#[test]
fn the_review_surfaces_quote_no_secret() {
    let (_dir, ws, id) = review_workspace("preview-review");
    let mut shown = Shown::default();
    let message = elicited(&ws, &prompt(&ws, &asked(REVIEW_CUT)));
    shown.clean("approval prompt (elicitation)", &message);
    let page = reviewed(&ws, "");
    shown.look(
        "review page",
        line_of(&page, &["prompt ", "(claude-code)"]),
        LEAD,
    );
    let listed = page
        .split("no sentence explains")
        .nth(1)
        .unwrap_or_default();
    shown.clean("review unexplained lines", listed);
    shown.clean("review page as printed", &page);
    let single = reviewed(&ws, &format!("{}\ns\n", number(&ws, &id)));
    let opened = single.split("open one").nth(1).unwrap_or_default();
    shown.clean("review single view (unclipped)", opened);
    shown.clean("review session as printed", &single);
    shown.done();
}

#[test]
fn a_redact_config_that_does_not_read_withholds_every_preview() {
    let (dir, ws, id) = review_workspace("preview-unread");
    set_aside(&ws, &prompt(&ws, &asked(STATUS_CUT)));
    let old = old_prompt(&ws, &asked(DIGEST_CUT), 80);
    unreadable(&ws);
    removed_checkout(&ws, &asked(DIGEST_CUT));
    let mut shown = Shown::default();
    let digest = hook(&ws, "session-start", json!({}));
    shown.withheld("digest open prompt", line_of(&digest, &["- ", &old, "\""]));
    shown.withheld(
        "digest expiring prompt",
        line_of(&digest, &[&old, "goes after"]),
    );
    shown.withheld("digest checkout-gone line", line_of(&digest, &["is gone"]));
    shown.withheld("session-start digest as printed", &digest);
    let report = status(&ws);
    shown.withheld("status as printed", &report.to_string());
    let state = tool(&ws, "napl_state", json!({}));
    shown.withheld("napl_state as answered", &state.to_string());
    let reply = mcp(&ws, "prompts/get", json!({"name": "napl-reconcile"}));
    shown.withheld("prompts/get napl-reconcile", &reply.to_string());
    let refused = tool(
        &ws,
        "napl_propose",
        json!({"promptEventIds": ["unknown"], "disposition": "no-spec-change"}),
    );
    shown.withheld("napl_propose refusal", &refused.to_string());
    let single = reviewed(&ws, &format!("{}\ns\n", number(&ws, &id)));
    shown.withheld("review page and single view", &single);
    drop(dir);
    shown.done();
}
