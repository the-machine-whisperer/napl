use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use napl::event_store::{layout, record};
use serde_json::{json, Value};

const NAPL: &str = env!("CARGO_BIN_EXE_napl");
const PRICING: &str = "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n# Pricing\n\nA quote takes order lines.\n\n## Free shipping\n\nShipping is free from 10000 cents.\n";

struct Rig {
    root: PathBuf,
    project: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Rig {
    fn new(label: &str) -> Rig {
        let root =
            std::env::temp_dir().join(format!("napl-capture-loop-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let project = root.join("project");
        std::fs::create_dir_all(project.join(".napl")).unwrap();
        std::fs::create_dir_all(project.join("quote/src")).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::write(project.join("quote/pricing.napl"), PRICING).unwrap();
        Rig { root, project }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(NAPL);
        command
            .args(args)
            .current_dir(&self.project)
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_DATA_HOME", self.root.join("xdg"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn pipe(&self, args: &[&str], input: &str) -> String {
        let mut child = self.command(args).spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn hook(&self, harness: &str, event: &str, extra: Value) -> Option<Value> {
        let mut payload = json!({"session_id": "s1", "prompt_id": "turn-1", "cwd": self.project});
        for (key, value) in extra.as_object().into_iter().flatten() {
            payload[key] = value.clone();
        }
        let output = self.pipe(&["hook", harness, event], &payload.to_string());
        (!output.is_empty()).then(|| serde_json::from_str(&output).unwrap())
    }

    fn context(&self, event: &str, extra: Value) -> String {
        let reply = self.hook("claude-code", event, extra).unwrap();
        reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn tool(&self, name: &str, arguments: Value) -> Value {
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
        let output = self.pipe(&["mcp"], &format!("{line}\n"));
        let reply: Value = serde_json::from_str(&output).unwrap();
        reply["result"]["structuredContent"].clone()
    }

    fn status(&self) -> Value {
        serde_json::from_str(&self.pipe(&["status"], "")).unwrap()
    }
}

fn event_id(context: &str) -> String {
    context
        .split_once("this prompt is event ")
        .and_then(|(_, rest)| rest.get(..26))
        .unwrap()
        .to_string()
}

#[test]
fn a_prompt_is_injected_disposed_through_mcp_and_the_stop_allows() {
    let rig = Rig::new("disposed");
    let digest = rig.context("session-start", json!({"source": "startup"}));
    assert!(
        digest.contains("- pricing (quote/pricing.napl): pricing, free-shipping"),
        "{digest}"
    );
    assert!(
        digest.contains("undispositioned prompt events in the recent log: 0")
            && digest.contains("napl_propose")
    );
    assert!(digest.chars().count() <= 8000);

    let delegated = rig.context("subagent-start", json!({"agent_id": "a1"}));
    assert!(delegated.contains("belong to the main session"));
    let note = rig.context(
        "prompt",
        json!({"prompt": "Make free shipping start at 7500"}),
    );
    let id = event_id(&note);
    assert!(note.contains("pricing#free-shipping"), "{note}");

    rig.hook(
        "claude-code",
        "post-tool",
        json!({"tool_name": "Write", "tool_input": {"file_path": rig.project.join("quote/src/a.ts")}}),
    );
    let state = rig.tool("napl_state", json!({}));
    assert_eq!(state["undispositioned"][0]["promptEventId"], json!(id));
    assert_eq!(
        state["undispositioned"][0]["editedPaths"],
        json!(["quote/src/a.ts"])
    );

    let refused = rig.tool(
        "napl_propose",
        json!({"promptEventIds": ["unknown"], "disposition": "no-spec-change"}),
    );
    assert_eq!(refused["refusal"]["code"], "reference-unresolvable");
    assert!(
        refused["refusal"]["hint"].as_str().unwrap().contains(&id),
        "{refused}"
    );
    let recorded = rig.tool(
        "napl_propose",
        json!({"promptEventIds": [id], "disposition": "no-spec-change", "reason": "already stated"}),
    );
    assert_eq!(recorded["outcome"], "recorded");

    assert_eq!(
        rig.hook("claude-code", "stop", json!({"stop_hook_active": false})),
        None
    );
    let status = rig.status();
    assert!(status.get("undispositioned").is_none(), "{status}");
    assert!(status.get("captureGaps").is_none(), "{status}");
}

#[test]
fn an_undisposed_prompt_blocks_the_stop_once_and_status_lists_it() {
    let rig = Rig::new("blocked");
    let id = event_id(&rig.context("prompt", json!({"prompt": "Do the thing"})));

    let blocked = rig
        .hook("claude-code", "stop", json!({"stop_hook_active": false}))
        .unwrap();
    assert_eq!(blocked["decision"], "block");
    let reason = blocked["reason"].as_str().unwrap().to_string();
    assert!(reason.contains(&id), "{reason}");
    assert_eq!(
        rig.hook("claude-code", "stop", json!({"stop_hook_active": true})),
        None
    );
    assert_eq!(
        rig.hook("claude-code", "stop", json!({"stop_hook_active": false})),
        None
    );

    assert_eq!(
        rig.hook("codex", "prompt", json!({"prompt": reason})),
        None,
        "a stop reminder fed back as a prompt is not a new event"
    );
    let status = rig.status();
    let open = status["undispositioned"].as_array().unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0]["promptEventId"], json!(id));
    assert_eq!(open[0]["preview"], "Do the thing");
}

#[test]
fn every_harness_blocks_its_own_way_and_a_reminder_is_never_repeated() {
    let rig = Rig::new("harnesses");
    for (harness, key) in [
        ("cursor", "followup_message"),
        ("copilot", "decision"),
        ("codex", "decision"),
    ] {
        let session = json!({"session_id": harness, "conversation_id": harness, "prompt": "x"});
        rig.hook(harness, "prompt", session.clone());
        let blocked = rig.hook(harness, "stop", session.clone()).unwrap();
        assert!(blocked.get(key).is_some(), "{harness}: {blocked}");
        assert_eq!(
            rig.hook(harness, "stop", session),
            None,
            "{harness} is reminded once"
        );
    }
}

#[test]
fn a_workspace_without_hooks_accepts_an_empty_id_list_and_records_the_gap() {
    let rig = Rig::new("hookless");
    let refused = rig.tool(
        "napl_propose",
        json!({"promptEventIds": ["unknown"], "disposition": "transient"}),
    );
    assert_eq!(refused["refusal"]["code"], "reference-unresolvable");
    let recorded = rig.tool(
        "napl_propose",
        json!({"promptEventIds": [], "disposition": "transient", "reason": "a question"}),
    );
    assert_eq!(recorded["outcome"], "recorded");
    let state = rig.tool("napl_state", json!({}));
    assert_eq!(state["captureGaps"][0]["reason"], "no-hook-events");
    assert_eq!(rig.status()["captureGaps"][0]["reason"], "no-hook-events");
}

#[test]
fn a_directory_outside_a_napl_workspace_is_never_blocked_or_injected() {
    let rig = Rig::new("plain");
    std::fs::remove_dir_all(rig.project.join(".napl")).unwrap();
    assert_eq!(rig.hook("claude-code", "session-start", json!({})), None);
    assert_eq!(
        rig.hook("claude-code", "prompt", json!({"prompt": "x"})),
        None
    );
    assert_eq!(rig.hook("claude-code", "stop", json!({})), None);
}

#[test]
fn session_start_sweeps_expired_segments_and_status_reports_a_hook_that_never_finished() {
    let rig = Rig::new("retention");
    let project = std::fs::canonicalize(&rig.project).unwrap();
    let workspace = layout::workspace_dir(&rig.root.join("xdg"), &layout::workspace_id(&project));
    let segments = layout::segments_dir(&workspace);
    std::fs::create_dir_all(&segments).unwrap();
    let expired = segments.join("01J00000000000000000000001-2147483646.jsonl");
    let old = record::frame(&record::started(
        "01J00000000000000000000001",
        "codex",
        "prompt",
        "t",
        "2147483646",
    ));
    std::fs::write(&expired, old).unwrap();
    assert_eq!(rig.status()["captureGaps"][0]["reason"], "hook-incomplete");
    rig.context("session-start", json!({}));
    assert!(!expired.exists());
    assert!(rig.status().get("captureGaps").is_none());
}
