//! Capture, proposals, kinds and the AGENTS.md block meeting through the
//! binary and the MCP server, over an anchored Python module.

mod common;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{data_home, injected_event_id, read, scratch, write, Scratch};
use napl::event_store::links;
use napl::review::conduct;
use serde_json::{json, Value};

const REFUNDS_PY: &str = "\"\"\"Refund rules.\"\"\"\n\nLIMIT = 50\n\n\ndef refund(order, amount):\n    if amount > order.total:\n        raise ValueError(\"too much\")\n    order.balance -= amount\n    return order\n\n\ndef receipt(order):\n    return f\"refunded {order.id}\"\n";
const PARTIAL: &str = "\n\ndef partial_refund(order, amount):\n    return refund(order, amount)\n";
const PROMPT_PATH: &str = "requirements/refunds.napl";
const PROMPT: &str = "---\nmodule: refunds\nkind: anchored\ncovers: [\"app/**\"]\n---\n# Refunds\n\nA refund above the order total is refused. A refund lowers the balance.\n";
const ADDED: &str = "A partial refund keeps the order open.";

fn anchored(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    write(&ws.join("app/refunds.py"), REFUNDS_PY);
    write(&ws.join(PROMPT_PATH), PROMPT);
    write(&ws.join("README.md"), "outside the covers\n");
    (scratch, ws)
}

fn pipe(cwd: &Path, args: &[&str], input: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .args(args)
        .current_dir(cwd)
        .env("XDG_DATA_HOME", data_home())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "napl {args:?} failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn napl(cwd: &Path, args: &[&str]) -> Value {
    serde_json::from_str(&pipe(cwd, args, "")).unwrap()
}

fn hook(cwd: &Path, event: &str, extra: Value) -> Option<Value> {
    let mut payload = json!({"session_id": "s1", "prompt_id": "turn-1", "cwd": cwd});
    for (key, value) in extra.as_object().into_iter().flatten() {
        payload[key] = value.clone();
    }
    let output = pipe(cwd, &["hook", "claude-code", event], &payload.to_string());
    (!output.is_empty()).then(|| serde_json::from_str(&output).unwrap())
}

fn prompted(cwd: &Path, prompt: &str) -> String {
    let reply = hook(cwd, "prompt", json!({"prompt": prompt})).unwrap();
    injected_event_id(
        reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap(),
    )
}

fn tool(cwd: &Path, workspace: &Path, name: &str, arguments: Value) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
    let output = pipe(
        cwd,
        &["mcp", "--workspace", workspace.to_str().unwrap()],
        &format!("{line}\n"),
    );
    let reply: Value = serde_json::from_str(&output).unwrap();
    reply["result"]["structuredContent"].clone()
}

fn sentence_id(state: &Value, text: &str) -> String {
    state["modules"][0]["sections"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|section| section["sentences"].as_array().unwrap())
        .find(|sentence| sentence["text"] == text)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn land_baseline(ws: &Path) {
    pipe(ws, &["add", "--module", "refunds"], "");
    pipe(ws, &["commit"], "");
}

fn blamed(ws: &Path) -> Vec<(Value, String)> {
    napl(ws, &["blame", "app/refunds.py"])["claims"]
        .as_array()
        .unwrap()
        .iter()
        .map(|claim| {
            (
                claim["lines"].clone(),
                claim["text"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn a_captured_prompt_becomes_an_approved_anchored_landing_that_blame_and_agents_md_answer() {
    let (scratch, ws) = anchored("seam-anchored");
    land_baseline(&ws);
    napl(&ws, &["export", "agents-block", "--write"]);
    assert!(!read(&ws.join("AGENTS.md")).contains("Partial refunds"));

    let link = scratch.root.join("link");
    std::os::unix::fs::symlink(&ws, &link).unwrap();
    let below = link.join("app");
    assert_eq!(
        links::data_dir(&below).unwrap(),
        links::data_dir(&ws).unwrap()
    );

    assert!(hook(&below, "session-start", json!({"source": "startup"})).is_some());
    let event = prompted(&below, "allow partial refunds");
    write(
        &ws.join("app/refunds.py"),
        &format!("{REFUNDS_PY}{PARTIAL}"),
    );
    hook(
        &below,
        "post-tool",
        json!({"tool_name": "Edit", "tool_input": {"file_path": ws.join("app/refunds.py")}}),
    );

    let state = tool(
        &ws,
        &link,
        "napl_state",
        json!({"depth": "full", "scope": {"paths": ["app/refunds.py"]}}),
    );
    assert_eq!(state["modules"][0]["kind"], "anchored", "{state}");
    assert_eq!(
        state["undispositioned"][0]["promptEventId"],
        json!(event),
        "{state}"
    );
    assert_eq!(
        state["undispositioned"][0]["editedPaths"],
        json!(["app/refunds.py"]),
        "{state}"
    );

    let lowers = sentence_id(&state, "A refund lowers the balance.");
    let proposed = tool(
        &ws,
        &link,
        "napl_propose",
        json!({
            "promptEventIds": [event],
            "disposition": "amended",
            "module": "refunds",
            "rationale": "partial refunds",
            "ops": [{"op": "add-section", "title": "Partial refunds", "level": 2, "sentences": [ADDED]}],
            "attribution": [
                {"sentence": {"promptLines": [12, 12]}, "path": "app/refunds.py", "lines": [17, 18]},
                {"sentence": lowers, "path": "app/refunds.py", "lines": [9, 9]},
            ],
        }),
    );
    assert_eq!(proposed["outcome"], "proposed", "{proposed}");
    assert_eq!(proposed["policy"]["mode"], "review");
    assert_eq!(proposed["policy"]["needsApproval"], true);
    let id = proposed["proposalId"].as_str().unwrap();
    assert_eq!(read(&ws.join(PROMPT_PATH)), PROMPT);

    let reviewed = conduct(
        &ws,
        "tester",
        &mut std::io::Cursor::new("y\n"),
        &mut Vec::new(),
    )
    .unwrap();
    let decided = &reviewed["decisions"][0];
    assert!(decided["landed"].is_string(), "{reviewed}");
    assert!(decided.get("agentsBlockRefused").is_none(), "{reviewed}");
    assert_eq!(napl(&ws, &["proposal", "show", id])["state"], "landed");
    assert!(read(&ws.join(PROMPT_PATH)).contains(ADDED));

    let status = napl(&ws.join("app"), &["status"]);
    assert!(status.get("undispositioned").is_none(), "{status}");
    assert!(status.get("captureGaps").is_none(), "{status}");
    assert!(status.get("proposals").is_none(), "{status}");
    assert_eq!(status["pending"], json!([]), "{status}");

    let claims = blamed(&ws);
    assert!(
        claims.contains(&(json!([17, 18]), ADDED.to_string())),
        "{claims:?}"
    );
    assert_eq!(
        claims
            .iter()
            .filter(|(lines, _)| *lines == json!([9, 9]))
            .collect::<Vec<_>>(),
        [&(json!([9, 9]), "A refund lowers the balance.".to_string())],
        "a claim names its sentence and never the others on the same line"
    );
    assert!(read(&ws.join("AGENTS.md")).contains("Partial refunds"));
    assert!(
        hook(&below, "stop", json!({})).is_none(),
        "nothing is left to remind about"
    );
}

#[test]
fn an_auto_policy_lands_an_anchored_amendment_at_once_and_says_so() {
    let (_scratch, ws) = anchored("seam-auto");
    land_baseline(&ws);
    write(
        &ws.join(napl::review::POLICY_FILE),
        r#"{"v":1,"mode":"auto"}"#,
    );
    conduct(
        &ws,
        "tester",
        &mut std::io::Cursor::new("y\n"),
        &mut Vec::new(),
    )
    .unwrap();
    napl(&ws, &["export", "agents-block", "--write"]);

    let event = prompted(&ws, "name the limit");
    let proposed = tool(
        &ws,
        &ws,
        "napl_propose",
        json!({
            "promptEventIds": [event],
            "disposition": "amended",
            "module": "refunds",
            "ops": [{"op": "add-section", "title": "Limits", "level": 2, "sentences": ["The limit is fifty."]}],
            "attribution": [{"sentence": {"promptLines": [12, 12]}, "path": "app/refunds.py", "lines": [3, 3]}],
        }),
    );
    assert_eq!(proposed["outcome"], "landed", "{proposed}");
    assert_eq!(proposed["policy"]["mode"], "auto");
    assert_eq!(proposed["policy"]["needsApproval"], false);
    assert!(read(&ws.join(PROMPT_PATH)).contains("The limit is fifty."));
    assert!(read(&ws.join("AGENTS.md")).contains("Limits"));
    assert!(blamed(&ws).contains(&(json!([3, 3]), "The limit is fifty.".to_string())));
}

#[test]
fn claims_follow_the_kind_and_a_block_that_cannot_refresh_never_fails_a_landing() {
    let (_scratch, ws) = anchored("seam-claims");
    write(
        &ws.join("policy.napl"),
        "---\nmodule: policy\nkind: spec\n---\n# Policy\n\nRefunds are logged.\n",
    );
    let event = prompted(&ws, "check the claims");
    let propose = |module: &str, claim: Value| {
        tool(&ws, &ws, "napl_propose", json!({
            "promptEventIds": [event],
            "disposition": "amended",
            "module": module,
            "ops": [{"op": "add-section", "title": "Notes", "level": 2, "sentences": ["Notes are kept."]}],
            "attribution": [claim],
        }))["refusal"]["code"]
            .clone()
    };
    let claim = |path: &str, line: usize| json!({"sentence": {"promptLines": [line, line]}, "path": path, "lines": "file"});
    assert_eq!(
        propose("refunds", claim("README.md", 12)),
        "attribution-out-of-cover"
    );
    assert_eq!(
        propose("refunds", claim("app/refunds.py", 10)),
        "reference-unresolvable",
        "a heading is not claimable"
    );
    assert_eq!(
        propose("policy", claim("app/refunds.py", 10)),
        "attribution-out-of-cover"
    );

    write(&ws.join("AGENTS.md"), "<!-- napl:state:begin v1 -->\n");
    pipe(&ws, &["add", "--module", "refunds"], "");
    let committed = napl(&ws, &["commit"]);
    let report = &committed["outcomes"][0]["report"];
    assert_eq!(report["outcome"], "success", "{committed}");
    assert!(
        report["agentsBlockRefused"]
            .as_str()
            .unwrap()
            .contains("AGENTS.md"),
        "{committed}"
    );
    assert_eq!(
        read(&ws.join("AGENTS.md")),
        "<!-- napl:state:begin v1 -->\n"
    );
}
