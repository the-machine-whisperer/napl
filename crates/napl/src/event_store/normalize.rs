use serde_json::{json, Map, Value};

use super::origin;

const SESSION: [&str; 4] = ["session_id", "sessionId", "conversation_id", "session"];
const TURN: [&str; 4] = ["turn_id", "prompt_id", "generation_id", "turn"];
const TRANSCRIPT: [&str; 2] = ["transcript_path", "transcriptPath"];
const TOOL_NAME: [&str; 2] = ["tool_name", "toolName"];
const TOOL_INPUT: [&str; 2] = ["tool_input", "toolArgs"];
const PATH_FIELDS: [&str; 5] = [
    "file_path",
    "path",
    "notebook_path",
    "filePath",
    "target_file",
];
const PATH_LISTS: [&str; 2] = ["paths", "files"];
const AGENT_ID: [&str; 2] = ["agent_id", "subagent_id"];
const AGENT_TYPE: [&str; 3] = ["agent_type", "subagent_type", "agentName"];
const PARENT: [&str; 2] = ["parent_conversation_id", "parent"];
const PATCH_TOOL: &str = "apply_patch";
const PATCH_TEXT: [&str; 3] = ["command", "input", "patch"];
const PATCH_HEADERS: [&str; 4] = [
    "*** Add File: ",
    "*** Update File: ",
    "*** Delete File: ",
    "*** Move to: ",
];
const EDIT_TOOL: &str = "edit";
const DELEGATION_EVENT: &str = "subagent-start";
const PROMPT_EVENT: &str = "prompt";
const DELEGATION_TEXT: &str = "task";

pub const UNKNOWN_SESSION: &str = "unknown";

fn first_text(object: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|key| object.get(*key))
        .filter_map(Value::as_str)
        .find(|text| !text.is_empty())
        .map(str::to_string)
}

fn working_directory(object: &Map<String, Value>, fallback: &str) -> String {
    first_text(object, &["cwd"])
        .or_else(|| {
            object
                .get("workspace_roots")
                .and_then(Value::as_array)
                .and_then(|roots| roots.iter().find_map(Value::as_str))
                .map(str::to_string)
        })
        .unwrap_or_else(|| fallback.to_string())
}

fn collect_paths(object: &Map<String, Value>, out: &mut Vec<String>) {
    for key in PATH_FIELDS {
        if let Some(path) = object.get(key).and_then(Value::as_str) {
            out.push(path.to_string());
        }
    }
    for key in PATH_LISTS {
        for path in object
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(path) = path.as_str() {
                out.push(path.to_string());
            }
        }
    }
}

fn patch_paths(input: &Map<String, Value>, out: &mut Vec<String>) {
    for key in PATCH_TEXT {
        let Some(text) = input.get(key).and_then(Value::as_str) else {
            continue;
        };
        for line in text.lines() {
            if let Some(path) = PATCH_HEADERS
                .iter()
                .find_map(|header| line.strip_prefix(header))
            {
                out.push(path.trim().to_string());
            }
        }
    }
}

fn file_edit(object: &Map<String, Value>) -> Option<Value> {
    object.get("edits")?.as_array()?;
    let path = object.get("file_path").and_then(Value::as_str)?;
    Some(json!({"name": EDIT_TOOL, "paths": [path]}))
}

fn tool(object: &Map<String, Value>) -> Option<Value> {
    let nested = object.get("tool").and_then(Value::as_object);
    let Some(name) = first_text(object, &TOOL_NAME)
        .or_else(|| nested.and_then(|tool| first_text(tool, &["name"])))
    else {
        return file_edit(object);
    };
    let mut paths: Vec<String> = Vec::new();
    for key in TOOL_INPUT {
        if let Some(input) = object.get(key).and_then(Value::as_object) {
            collect_paths(input, &mut paths);
            if name == PATCH_TOOL {
                patch_paths(input, &mut paths);
            }
        }
    }
    if let Some(tool) = nested {
        collect_paths(tool, &mut paths);
    }
    let mut seen: Vec<String> = Vec::new();
    for path in paths {
        if !seen.contains(&path) {
            seen.push(path);
        }
    }
    Some(json!({"name": name, "paths": seen}))
}

pub fn normalize(
    harness: &str,
    event: &str,
    payload: &Map<String, Value>,
    fallback_cwd: &str,
    at: &str,
) -> Value {
    let mut out = Map::new();
    out.insert("v".to_string(), json!(1));
    out.insert("harness".to_string(), json!(harness));
    out.insert("event".to_string(), json!(event));
    out.insert(
        "session".to_string(),
        json!(first_text(payload, &SESSION).unwrap_or_else(|| UNKNOWN_SESSION.to_string())),
    );
    out.insert(
        "cwd".to_string(),
        json!(working_directory(payload, fallback_cwd)),
    );
    out.insert("at".to_string(), json!(at));
    if let Some(turn) = first_text(payload, &TURN) {
        out.insert("turn".to_string(), json!(turn));
    }
    if let Some(id) = first_text(payload, &AGENT_ID) {
        out.insert(
            "agent".to_string(),
            json!({"id": id, "type": first_text(payload, &AGENT_TYPE)}),
        );
    }
    if let Some(parent) = first_text(payload, &PARENT) {
        out.insert("parent".to_string(), json!(parent));
    }
    let delegated = (event == DELEGATION_EVENT)
        .then(|| payload.get(DELEGATION_TEXT))
        .flatten();
    if let Some(prompt) = payload.get("prompt").or(delegated).and_then(Value::as_str) {
        out.insert("prompt".to_string(), json!(prompt));
        if event == PROMPT_EVENT && origin::harness_generated(payload, prompt) {
            out.insert("origin".to_string(), json!(origin::HARNESS_ORIGIN));
        }
    }
    if let Some(tool) = tool(payload) {
        out.insert("tool".to_string(), tool);
    }
    if let Some(transcript) = first_text(payload, &TRANSCRIPT) {
        out.insert("transcriptPath".to_string(), json!(transcript));
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: &str = "2026-12-13T00:00:00.000Z";

    fn run(harness: &str, event: &str, payload: Value) -> Value {
        normalize(
            harness,
            event,
            payload.as_object().unwrap(),
            "/fallback",
            AT,
        )
    }

    #[test]
    fn a_claude_code_prompt_maps_session_turn_prompt_and_transcript() {
        let out = run(
            "claude-code",
            "prompt",
            json!({"session_id": "abc123", "transcript_path": "/t.jsonl", "cwd": "/p", "hook_event_name": "UserPromptSubmit",
                "prompt_id": "550e", "prompt": "Write a function", "permission_mode": "default"}),
        );
        assert_eq!(out["session"], "abc123");
        assert_eq!(out["turn"], "550e");
        assert_eq!(out["prompt"], "Write a function");
        assert_eq!(out["transcriptPath"], "/t.jsonl");
        assert_eq!(out["cwd"], "/p");
        assert_eq!(out["harness"], "claude-code");
        assert_eq!(out["event"], "prompt");
        assert!(out.get("permission_mode").is_none() && out.get("hook_event_name").is_none());
    }

    #[test]
    fn a_codex_tool_event_carries_the_tool_name_and_no_paths_for_a_shell_command() {
        let out = run(
            "codex",
            "pre-tool",
            json!({"session_id": "thr", "turn_id": "turn_7", "tool_name": "Bash", "tool_input": {"command": "git status"}}),
        );
        assert_eq!(out["tool"], json!({"name": "Bash", "paths": []}));
        assert_eq!(out["turn"], "turn_7");
    }

    #[test]
    fn a_file_tool_lists_its_paths_once() {
        let out = run(
            "claude-code",
            "post-tool",
            json!({"session_id": "s", "tool_name": "Write", "tool_input": {"file_path": "/a.txt", "path": "/a.txt", "files": ["/b.txt"]}}),
        );
        assert_eq!(out["tool"]["paths"], json!(["/a.txt", "/b.txt"]));
    }

    #[test]
    fn a_cursor_subagent_event_maps_conversation_agent_and_parent() {
        let out = run(
            "cursor",
            "subagent-start",
            json!({"conversation_id": "conv-1", "generation_id": "gen-1", "workspace_roots": ["/root"],
                "subagent_id": "sub-1", "subagent_type": "explore", "parent_conversation_id": "conv-0"}),
        );
        assert_eq!(out["session"], "conv-1");
        assert_eq!(out["turn"], "gen-1");
        assert_eq!(out["cwd"], "/root");
        assert_eq!(out["agent"], json!({"id": "sub-1", "type": "explore"}));
        assert_eq!(out["parent"], "conv-0");
    }

    #[test]
    fn a_copilot_event_reads_camel_case_fields() {
        let out = run(
            "copilot",
            "post-tool",
            json!({"sessionId": "sess-3f9a", "cwd": "/p", "toolName": "edit", "toolArgs": {"path": "/x.rs"}, "transcriptPath": "/e.jsonl"}),
        );
        assert_eq!(out["session"], "sess-3f9a");
        assert_eq!(out["tool"], json!({"name": "edit", "paths": ["/x.rs"]}));
        assert_eq!(out["transcriptPath"], "/e.jsonl");
    }

    #[test]
    fn a_generic_event_keeps_its_nested_tool() {
        let out = run(
            "generic",
            "pre-tool",
            json!({"event": "pre-tool", "session": "0199", "cwd": "/p", "turn": "turn-1", "tool": {"name": "command_execution", "paths": ["/a"]}}),
        );
        assert_eq!(out["session"], "0199");
        assert_eq!(out["turn"], "turn-1");
        assert_eq!(
            out["tool"],
            json!({"name": "command_execution", "paths": ["/a"]})
        );
    }

    #[test]
    fn a_patch_a_cursor_file_edit_and_a_delegation_task_are_read() {
        let patched = run(
            "codex",
            "post-tool",
            json!({"tool_name": "apply_patch", "tool_input": {"command": "*** Begin Patch\n*** Update File: src/a.ts\n*** Add File: src/b.ts\n*** End Patch"}}),
        );
        assert_eq!(patched["tool"]["paths"], json!(["src/a.ts", "src/b.ts"]));
        let edited = run(
            "cursor",
            "post-tool",
            json!({"file_path": "/p/src/c.ts", "edits": [{}]}),
        );
        assert_eq!(
            edited["tool"],
            json!({"name": "edit", "paths": ["/p/src/c.ts"]})
        );
        let delegated = run("cursor", "subagent-start", json!({"task": "Find callers"}));
        assert_eq!(delegated["prompt"], "Find callers");
        assert!(run("cursor", "stop", json!({"task": "x"}))
            .get("prompt")
            .is_none());
    }

    #[test]
    fn a_missing_session_and_cwd_take_the_documented_defaults() {
        let out = run("generic", "stop", json!({}));
        assert_eq!(out["session"], UNKNOWN_SESSION);
        assert_eq!(out["cwd"], "/fallback");
        assert_eq!(out["at"], AT);
        assert!(
            out.get("prompt").is_none() && out.get("tool").is_none() && out.get("agent").is_none()
        );
    }

    #[test]
    fn unknown_fields_and_non_string_prompts_are_dropped() {
        let out = run(
            "codex",
            "prompt",
            json!({"prompt": 7, "model": "gpt", "extra": {"deep": true}}),
        );
        assert!(out.get("prompt").is_none());
        assert!(out.get("model").is_none() && out.get("extra").is_none());
    }
}
