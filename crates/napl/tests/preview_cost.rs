#![cfg(unix)]

mod common;
#[path = "common/repo.rs"]
mod repo;

use std::io::Cursor;
use std::path::Path;

use common::{display, injected_event_id, local_area, napl_json, scratch, write};
use napl::review::conduct;
use repo::{run, workspace, NAPL};
use serde_json::{json, Value};

const KEY: &str = concat!("ghp_", "Zq7Xv2Lm9Kp4Rt6Wy1Bn8Cd3Fg5Hj0Sa2De4");
const DENIED: &str = "Bluefinch";
const LEAD: &str = "The request repeated the leaked token";
const DIGEST_CUT: usize = 160;

fn reason() -> String {
    let mut text = String::from(LEAD);
    while text.len() + 24 < DIGEST_CUT {
        text.push_str(" now");
    }
    format!("{text} {KEY} for {DENIED} and more")
}

fn quotes_the_key(shown: &str) -> bool {
    KEY.as_bytes()
        .windows(8)
        .any(|part| shown.as_bytes().windows(part.len()).any(|at| at == part))
}

fn assert_shown(place: &str, shown: &str) {
    assert!(shown.contains(LEAD), "{place} lacks the reason: {shown}");
    assert!(!quotes_the_key(shown), "{place} quotes the key: {shown}");
    assert!(
        !shown.contains(DENIED),
        "{place} quotes a denied word: {shown}"
    );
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

fn denying(ws: &Path) {
    write(
        &ws.join(".napl/redact.json"),
        &json!({"v": 1, "deny": [DENIED]}).to_string(),
    );
}

fn deferred(ws: &Path) -> String {
    let event = prompt(ws, "add a returns rule");
    let answer = tool(
        ws,
        "napl_propose",
        json!({"promptEventIds": [event], "disposition": "deferred", "reason": reason()}),
    );
    assert_eq!(answer["outcome"], "recorded", "{answer}");
    event
}

fn stored(ws: &Path) -> String {
    std::fs::read_dir(local_area(ws).join("segments"))
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect()
}

#[test]
fn status_shows_the_reason_of_a_disposition_as_it_shows_a_prompt() {
    let dir = scratch("cost-status");
    let ws = workspace(&dir.root.join("ws"), "");
    denying(&ws);
    deferred(&ws);
    let report = status(&ws);
    let shown = report["setAside"][0]["reason"].as_str().unwrap_or_default();
    assert_shown("status setAside reason", shown);
    assert!(shown.contains("[redacted:"), "{shown}");
    assert!(stored(&ws).contains(&reason()), "the stored reason changed");
}

#[test]
fn mcp_answers_and_the_digest_show_the_reason_of_a_disposition_as_a_prompt() {
    let dir = scratch("cost-mcp");
    let ws = workspace(&dir.root.join("ws"), "");
    denying(&ws);
    let event = deferred(&ws);
    let state = tool(&ws, "napl_state", json!({}));
    let shown = state["setAside"][0]["reason"].as_str().unwrap_or_default();
    assert_shown("napl_state setAside reason", shown);
    let digest = hook(&ws, "session-start", json!({}));
    let line = digest
        .lines()
        .find(|line| line.contains(&event) && line.contains("reason:"))
        .unwrap_or_default();
    assert_shown("session-start set-aside line", line);
    let reply = mcp(&ws, "resources/read", json!({"uri": "napl://state/digest"}));
    let text = reply["result"]["contents"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert_shown("resources/read napl://state/digest", text);
}

const CODE: &str = "def total(items):\n    return sum(price for _, price in items)\n";
const CODE_PATH: &str = "app/pricing.py";
const ANCHORED_PATH: &str = "requirements/pricing.napl";
const ANCHORED: &str = "---\nmodule: totals\nkind: anchored\ncovers: [\"app/**\"]\n---\n# Totals\n\n## Totals\n\nThe total of a cart is the sum of its item prices.\n";

fn anchored(ws: &Path, scratch_root: &Path) {
    write(&ws.join(CODE_PATH), CODE);
    write(&ws.join(ANCHORED_PATH), ANCHORED);
    let planned = napl_json(ws, &["status", "--module", "totals"]);
    let claims = scratch_root.join("claims.json");
    write(
        &claims,
        &json!([{"sentence": planned["plan"]["sentences"][0]["id"], "path": CODE_PATH, "lines": [1, 2]}])
            .to_string(),
    );
    napl_json(
        ws,
        &[
            "add",
            "--module",
            "totals",
            "--attribution",
            &display(&claims),
        ],
    );
    napl_json(ws, &["commit"]);
}

#[test]
fn the_review_page_shows_the_reason_of_a_disposition_as_it_shows_a_prompt() {
    let dir = scratch("cost-review");
    let ws = workspace(&dir.root.join("ws"), "");
    anchored(&ws, &dir.root);
    denying(&ws);
    let event = prompt(&ws, "add a limit");
    write(&ws.join(CODE_PATH), &format!("{CODE}\n\nLIMIT = 3\n"));
    hook(
        &ws,
        "post-tool",
        json!({"tool_name": "Write", "tool_input": {"file_path": ws.join(CODE_PATH)}}),
    );
    tool(
        &ws,
        "napl_propose",
        json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": reason()}),
    );
    let mut screen = Vec::new();
    conduct(&ws, "me", &mut Cursor::new(String::new()), &mut screen).unwrap();
    let page = String::from_utf8(screen).unwrap();
    let line = page
        .lines()
        .find(|line| line.contains("answered no-spec-change:"))
        .unwrap_or_default();
    assert_shown("review unexplained line", line);
}

#[test]
fn a_very_long_prompt_shows_its_start_and_no_secret_near_it() {
    let dir = scratch("cost-long");
    let ws = workspace(&dir.root.join("ws"), "");
    let filler = "read the store and report what it holds\n".repeat(30_000);
    prompt(&ws, &format!("Rotate {KEY} first\n{filler}"));
    prompt(&ws, &format!("Rotate it last\n{filler}{KEY}\n"));
    let report = status(&ws);
    let previews: Vec<&str> = report["undispositioned"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|open| open["preview"].as_str())
        .collect();
    assert_eq!(previews.len(), 2, "{report}");
    assert!(
        previews[0].starts_with("Rotate [redacted:") && previews[0].ends_with("..."),
        "{previews:?}"
    );
    assert!(
        previews[1].starts_with("Rotate it last read the store") && previews[1].ends_with("..."),
        "{previews:?}"
    );
    assert!(!quotes_the_key(&report.to_string()), "{report}");
}
