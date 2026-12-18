use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

pub const HARNESSES: [&str; 5] = ["claude-code", "codex", "cursor", "copilot", "generic"];

pub const EVENTS: [&str; 8] = [
    "session-start",
    "prompt",
    "pre-tool",
    "post-tool",
    "subagent-start",
    "subagent-stop",
    "stop",
    "session-end",
];

pub const MIN_PAYLOADS_PER_HARNESS: usize = 12;

const SOURCES: [&str; 2] = ["recorded", "synthesized"];

#[derive(Debug, Clone)]
pub struct Payload {
    pub version: String,
    pub event: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct HarnessSet {
    pub harness: String,
    pub payloads: Vec<Payload>,
}

#[derive(Debug, Clone)]
pub struct Corpus {
    pub sets: Vec<HarnessSet>,
}

#[derive(Debug, Default)]
pub struct Report {
    pub counts: Vec<(String, usize)>,
    pub versions: Vec<(String, Vec<String>)>,
    pub events_missing: Vec<(String, Vec<String>)>,
    pub provenance: Vec<ProvenanceRow>,
    pub required: Vec<(String, String, Vec<&'static str>)>,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ProvenanceRow {
    pub harness: String,
    pub version: String,
    pub source: String,
    pub doc_url: String,
    pub retrieved: String,
}

impl Report {
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }
}

pub fn default_dir() -> PathBuf {
    let local = PathBuf::from("fixtures/hooks");
    if local.is_dir() {
        return local;
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/hooks")
}

pub fn parse_file_name(name: &str) -> Option<(String, u32)> {
    let stem = name.strip_suffix(".json")?;
    let (event, number) = stem.rsplit_once('-')?;
    if !EVENTS.contains(&event) {
        return None;
    }
    let n: u32 = number.parse().ok()?;
    (n >= 1 && number == n.to_string()).then(|| (event.to_string(), n))
}

fn sorted_entries(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|error| format!("{}: {error}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    entries.sort();
    Ok(entries)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn event_rank(event: &str) -> usize {
    EVENTS
        .iter()
        .position(|known| *known == event)
        .unwrap_or(EVENTS.len())
}

pub fn load(dir: &Path, only: &[String]) -> Result<Corpus, String> {
    let mut sets = Vec::new();
    for harness in HARNESSES {
        if !only.is_empty() && !only.iter().any(|wanted| wanted == harness) {
            continue;
        }
        let harness_dir = dir.join(harness);
        if !harness_dir.is_dir() {
            continue;
        }
        let mut payloads = Vec::new();
        for version_dir in sorted_entries(&harness_dir)?
            .into_iter()
            .filter(|path| path.is_dir())
        {
            let version = file_name(&version_dir);
            for path in sorted_entries(&version_dir)? {
                let name = file_name(&path);
                if name == "provenance.json" {
                    continue;
                }
                let (event, n) = parse_file_name(&name)
                    .ok_or_else(|| format!("{}: not `<event>-<n>.json`", path.display()))?;
                let bytes =
                    fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
                payloads.push((
                    event_rank(&event),
                    n,
                    Payload {
                        version: version.clone(),
                        event,
                        bytes,
                    },
                ));
            }
        }
        payloads.sort_by(|a, b| (&a.2.version, a.0, a.1).cmp(&(&b.2.version, b.0, b.1)));
        sets.push(HarnessSet {
            harness: harness.to_string(),
            payloads: payloads
                .into_iter()
                .map(|(_, _, payload)| payload)
                .collect(),
        });
    }
    sets.retain(|set| !set.payloads.is_empty());
    if sets.is_empty() {
        return Err(format!("no payloads under {}", dir.display()));
    }
    Ok(Corpus { sets })
}

fn lookup<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.')
        .try_fold(value, |current, key| current.as_object()?.get(key))
}

fn present(value: &Value, spec: &str) -> bool {
    spec.split('|')
        .any(|alternative| lookup(value, alternative).is_some())
}

fn native_names(harness: &str, event: &str) -> &'static [&'static str] {
    match (harness, event) {
        ("claude-code" | "codex", "session-start") => &["SessionStart"],
        ("claude-code" | "codex", "prompt") => &["UserPromptSubmit"],
        ("claude-code" | "codex", "pre-tool") => &["PreToolUse"],
        ("claude-code" | "codex", "post-tool") => &["PostToolUse"],
        ("claude-code" | "codex", "subagent-start") => &["SubagentStart"],
        ("claude-code" | "codex", "subagent-stop") => &["SubagentStop"],
        ("claude-code" | "codex", "stop") => &["Stop"],
        ("claude-code" | "codex", "session-end") => &["SessionEnd"],
        ("cursor", "session-start") => &["sessionStart"],
        ("cursor", "session-end") => &["sessionEnd"],
        ("cursor", "prompt") => &["beforeSubmitPrompt"],
        ("cursor", "pre-tool") => &["preToolUse", "beforeShellExecution"],
        ("cursor", "post-tool") => &["postToolUse", "afterFileEdit"],
        ("cursor", "subagent-start") => &["subagentStart"],
        ("cursor", "subagent-stop") => &["subagentStop"],
        ("cursor", "stop") => &["stop"],
        ("copilot", "session-start") => &["SessionStart"],
        ("copilot", "session-end") => &["SessionEnd"],
        ("copilot", "prompt") => &["UserPromptSubmit"],
        ("copilot", "pre-tool") => &["PreToolUse"],
        ("copilot", "post-tool") => &["PostToolUse"],
        ("copilot", "subagent-stop") => &["SubagentStop"],
        ("copilot", "stop") => &["Stop"],
        _ => &[],
    }
}

fn event_fields(harness: &str, event: &str, native: Option<&str>) -> &'static [&'static str] {
    match (harness, event, native) {
        ("claude-code", "session-start", _) => &["source"],
        ("claude-code", "prompt", _) => &["permission_mode", "prompt"],
        ("claude-code", "pre-tool", _) => {
            &["permission_mode", "tool_name", "tool_input", "tool_use_id"]
        }
        ("claude-code", "post-tool", _) => &[
            "permission_mode",
            "tool_name",
            "tool_input",
            "tool_response",
            "tool_use_id",
        ],
        ("claude-code", "subagent-start", _) => &["agent_id", "agent_type"],
        ("claude-code", "subagent-stop", _) => &[
            "permission_mode",
            "stop_hook_active",
            "agent_id",
            "agent_type",
            "agent_transcript_path",
            "last_assistant_message",
        ],
        ("claude-code", "stop", _) => &[
            "permission_mode",
            "stop_hook_active",
            "last_assistant_message",
        ],
        ("claude-code", "session-end", _) => &["reason"],
        ("codex", "session-start", _) => &["permission_mode", "source"],
        ("codex", "prompt", _) => &["turn_id", "permission_mode", "prompt"],
        ("codex", "pre-tool", _) => &[
            "turn_id",
            "permission_mode",
            "tool_name",
            "tool_use_id",
            "tool_input",
        ],
        ("codex", "post-tool", _) => &[
            "turn_id",
            "permission_mode",
            "tool_name",
            "tool_use_id",
            "tool_input",
            "tool_response",
        ],
        ("codex", "subagent-start", _) => &["turn_id", "permission_mode", "agent_id", "agent_type"],
        ("codex", "subagent-stop", _) => &[
            "turn_id",
            "permission_mode",
            "agent_id",
            "agent_type",
            "agent_transcript_path",
            "stop_hook_active",
            "last_assistant_message",
        ],
        ("codex", "stop", _) => &[
            "turn_id",
            "permission_mode",
            "stop_hook_active",
            "last_assistant_message",
        ],
        ("codex", "session-end", _) => &["reason"],
        ("cursor", "session-start", _) => &["session_id", "is_background_agent"],
        ("cursor", "session-end", _) => &[
            "session_id",
            "reason",
            "duration_ms",
            "is_background_agent",
            "final_status",
        ],
        ("cursor", "prompt", _) => &["prompt"],
        ("cursor", "pre-tool", Some("beforeShellExecution")) => &["command", "cwd", "sandbox"],
        ("cursor", "pre-tool", _) => &["tool_name", "tool_input", "tool_use_id", "cwd"],
        ("cursor", "post-tool", Some("afterFileEdit")) => &["file_path", "edits"],
        ("cursor", "post-tool", _) => &[
            "tool_name",
            "tool_input",
            "tool_output",
            "tool_use_id",
            "cwd",
            "duration",
        ],
        ("cursor", "subagent-start", _) => &[
            "subagent_id",
            "subagent_type",
            "task",
            "parent_conversation_id",
            "tool_call_id",
            "subagent_model",
            "is_parallel_worker",
        ],
        ("cursor", "subagent-stop", _) => &[
            "subagent_type",
            "status",
            "task",
            "description",
            "summary",
            "duration_ms",
            "message_count",
            "tool_call_count",
            "loop_count",
            "modified_files",
            "agent_transcript_path",
        ],
        ("cursor", "stop", _) => &["status", "loop_count"],
        ("copilot", "session-start", _) => &["source"],
        ("copilot", "session-end", _) => &["reason"],
        ("copilot", "prompt", _) => &["prompt"],
        ("copilot", "pre-tool", _) => &["toolName|tool_name", "toolArgs|tool_input"],
        ("copilot", "post-tool", _) => &[
            "toolName|tool_name",
            "toolArgs|tool_input",
            "toolResult|tool_result",
        ],
        ("copilot", "subagent-start", _) => &["transcriptPath", "agentName"],
        ("copilot", "subagent-stop", _) => &[
            "transcriptPath|transcript_path",
            "agentId|agent_id",
            "agentType|agent_type",
            "agentName|agent_name",
            "response|last_assistant_message",
            "stopReason|stop_reason",
        ],
        ("copilot", "stop", _) => &[
            "transcriptPath|transcript_path",
            "stopReason|stop_reason",
            "stop_hook_active",
        ],
        ("generic", "prompt", _) => &["prompt"],
        ("generic", "pre-tool" | "post-tool", _) => &["tool.name", "tool.paths"],
        ("generic", "subagent-start" | "subagent-stop", _) => &["agent.id", "agent.type"],
        _ => &[],
    }
}

fn common_fields(harness: &str) -> &'static [&'static str] {
    match harness {
        "claude-code" | "codex" => &["session_id", "transcript_path", "cwd", "hook_event_name"],
        "cursor" => &[
            "conversation_id",
            "generation_id",
            "model",
            "hook_event_name",
            "cursor_version",
            "workspace_roots",
            "user_email",
            "transcript_path",
        ],
        "copilot" => &["sessionId|session_id", "timestamp", "cwd"],
        "generic" => &["event", "session", "cwd", "at"],
        _ => &[],
    }
}

pub fn required_fields(harness: &str, event: &str, value: &Value) -> Vec<&'static str> {
    let native = value.get("hook_event_name").and_then(|name| name.as_str());
    let mut fields = common_fields(harness).to_vec();
    fields.extend_from_slice(event_fields(harness, event, native));
    if harness == "copilot" && value.get("session_id").is_some() {
        fields.push("hook_event_name");
    }
    fields
}

#[derive(Clone, Copy)]
enum Kind {
    Text,
    Name,
    Count,
    Flag,
    List,
    Object,
    Nullable,
    Value,
}

fn kind_of(field: &str) -> Kind {
    match field {
        "session_id" | "sessionId" | "conversation_id" | "generation_id" | "cwd" | "prompt"
        | "hook_event_name" | "tool_name" | "tool.name" | "session" | "event" | "agent.id" => {
            Kind::Name
        }
        "duration" | "duration_ms" | "loop_count" | "message_count" | "tool_call_count" => {
            Kind::Count
        }
        "stop_hook_active" | "is_background_agent" | "is_parallel_worker" => Kind::Flag,
        "workspace_roots" | "modified_files" | "edits" | "tool.paths" => Kind::List,
        "tool_input" => Kind::Object,
        "transcript_path" | "transcriptPath" | "user_email" => Kind::Nullable,
        "source"
        | "permission_mode"
        | "turn_id"
        | "tool_use_id"
        | "tool_call_id"
        | "model"
        | "cursor_version"
        | "agent_type"
        | "agent_id"
        | "agent.type"
        | "subagent_type"
        | "subagent_id"
        | "subagent_model"
        | "agent_transcript_path"
        | "last_assistant_message"
        | "reason"
        | "status"
        | "summary"
        | "task"
        | "description"
        | "command"
        | "file_path"
        | "final_status"
        | "parent_conversation_id"
        | "agentName"
        | "at" => Kind::Text,
        _ => Kind::Value,
    }
}

fn kind_problem(found: &Value, kind: Kind) -> Option<&'static str> {
    match kind {
        Kind::Text if !found.is_string() => Some("a string"),
        Kind::Name if found.as_str().is_none_or(str::is_empty) => Some("a non-empty string"),
        Kind::Count if !found.is_number() => Some("a number"),
        Kind::Flag if !found.is_boolean() => Some("a boolean"),
        Kind::List if !found.is_array() => Some("an array"),
        Kind::Object if !found.is_object() => Some("an object"),
        Kind::Nullable if !(found.is_null() || found.is_string()) => Some("a string or null"),
        Kind::Value if found.is_null() => Some("not null"),
        _ => None,
    }
}

fn type_problems(value: &Value, spec: &str) -> Vec<String> {
    let Some((field, found)) = spec
        .split('|')
        .find_map(|alternative| lookup(value, alternative).map(|found| (alternative, found)))
    else {
        return Vec::new();
    };
    kind_problem(found, kind_of(field))
        .map(|expected| format!("field `{field}` must be {expected}"))
        .into_iter()
        .collect()
}

pub fn validate_payload(harness: &str, event: &str, bytes: &[u8]) -> Vec<String> {
    let value: Value = match serde_json::from_slice(bytes) {
        Ok(value) => value,
        Err(error) => return vec![format!("not JSON: {error}")],
    };
    if !value.is_object() {
        return vec!["not a JSON object".to_string()];
    }
    let mut problems: Vec<String> = required_fields(harness, event, &value)
        .into_iter()
        .filter(|spec| !present(&value, spec))
        .map(|spec| format!("missing required field `{spec}`"))
        .collect();
    problems.extend(
        required_fields(harness, event, &value)
            .into_iter()
            .flat_map(|spec| type_problems(&value, spec)),
    );
    let allowed = native_names(harness, event);
    if let Some(native) = value.get("hook_event_name").and_then(|name| name.as_str()) {
        if !allowed.is_empty() && !allowed.contains(&native) {
            problems.push(format!(
                "hook_event_name `{native}` is not a documented `{harness}` name for `{event}`"
            ));
        }
    }
    if harness == "generic" && value.get("event").and_then(|name| name.as_str()) != Some(event) {
        problems.push(format!("`event` does not equal `{event}`"));
    }
    if harness == "generic"
        && !value
            .get("at")
            .and_then(|at| at.as_str())
            .is_some_and(|at| at.contains('T'))
    {
        problems.push("`at` is not an RFC 3339 timestamp".to_string());
    }
    if event == "prompt" && !present_string(&value, "prompt") {
        problems.push("`prompt` is not a string".to_string());
    }
    problems
}

fn present_string(value: &Value, key: &str) -> bool {
    value.get(key).is_some_and(|found| found.is_string())
}

fn valid_date(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    let [year, month, day] = parts.as_slice() else {
        return false;
    };
    let number = |part: &str, width: usize| {
        (part.len() == width && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse::<u32>().ok())
            .flatten()
    };
    matches!(
        (number(year, 4), number(month, 2), number(day, 2)),
        (Some(y), Some(m), Some(d)) if y >= 2024 && (1..=12).contains(&m) && (1..=31).contains(&d)
    )
}

pub fn validate_provenance(bytes: &[u8]) -> Vec<String> {
    let value: Value = match serde_json::from_slice(bytes) {
        Ok(value) => value,
        Err(error) => return vec![format!("provenance.json is not JSON: {error}")],
    };
    let Some(object) = value.as_object() else {
        return vec!["provenance.json is not an object".to_string()];
    };
    let mut problems = Vec::new();
    for key in object.keys() {
        if !["source", "doc_url", "retrieved"].contains(&key.as_str()) {
            problems.push(format!("provenance.json has unknown key `{key}`"));
        }
    }
    match object.get("source").and_then(|source| source.as_str()) {
        Some(source) if SOURCES.contains(&source) => {}
        _ => problems.push("provenance.json `source` is not recorded|synthesized".to_string()),
    }
    match object.get("doc_url").and_then(|url| url.as_str()) {
        Some(url) if url.starts_with("https://") && url.len() > "https://".len() => {}
        _ => problems.push("provenance.json `doc_url` is not an https URL".to_string()),
    }
    match object.get("retrieved").and_then(|date| date.as_str()) {
        Some(date) if valid_date(date) => {}
        _ => problems.push("provenance.json `retrieved` is not YYYY-MM-DD".to_string()),
    }
    problems
}

fn forbidden_name(name: &str) -> bool {
    name == "package.json"
        || name == "Cargo.toml"
        || name == ".napl"
        || name.ends_with(".napl")
        || name.ends_with(".\u{1F9D1}")
        || name.ends_with(".\u{1F916}")
}

fn scan_forbidden(dir: &Path, problems: &mut Vec<String>) {
    let Ok(entries) = sorted_entries(dir) else {
        return;
    };
    for path in entries {
        if forbidden_name(&file_name(&path)) {
            problems.push(format!(
                "{}: a name that napl discovery or cargo would pick up (Z-4)",
                path.display()
            ));
        }
        if path.is_dir() {
            scan_forbidden(&path, problems);
        }
    }
}

fn provenance_row(harness: &str, version: &str, bytes: &[u8]) -> Option<ProvenanceRow> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let text = |key: &str| {
        value
            .get(key)
            .and_then(|found| found.as_str())
            .unwrap_or("")
            .to_string()
    };
    Some(ProvenanceRow {
        harness: harness.to_string(),
        version: version.to_string(),
        source: text("source"),
        doc_url: text("doc_url"),
        retrieved: text("retrieved"),
    })
}

fn note_required(report: &mut Report, harness: &str, event: &str, bytes: &[u8]) {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return;
    };
    let key = match value.get("hook_event_name").and_then(|name| name.as_str()) {
        Some(native) => format!("{event} ({native})"),
        None => event.to_string(),
    };
    if report
        .required
        .iter()
        .any(|(h, k, _)| h == harness && *k == key)
    {
        return;
    }
    report.required.push((
        harness.to_string(),
        key,
        required_fields(harness, event, &value),
    ));
}

pub fn check(dir: &Path) -> Report {
    let mut report = Report::default();
    if !dir.is_dir() {
        report
            .problems
            .push(format!("{} is not a directory", dir.display()));
        return report;
    }
    scan_forbidden(dir, &mut report.problems);
    for harness in HARNESSES {
        let harness_dir = dir.join(harness);
        let mut count = 0;
        let mut versions = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        let version_dirs = if harness_dir.is_dir() {
            sorted_entries(&harness_dir).unwrap_or_default()
        } else {
            report
                .problems
                .push(format!("{harness}: directory is missing"));
            Vec::new()
        };
        for version_dir in version_dirs.into_iter().filter(|path| path.is_dir()) {
            let version = file_name(&version_dir);
            versions.push(version.clone());
            match fs::read(version_dir.join("provenance.json")) {
                Ok(bytes) => {
                    report.problems.extend(
                        validate_provenance(&bytes)
                            .into_iter()
                            .map(|p| format!("{harness}/{version}: {p}")),
                    );
                    if let Some(row) = provenance_row(harness, &version, &bytes) {
                        report.provenance.push(row);
                    }
                }
                Err(_) => report
                    .problems
                    .push(format!("{harness}/{version}: provenance.json is missing")),
            }
            for path in sorted_entries(&version_dir).unwrap_or_default() {
                let name = file_name(&path);
                if name == "provenance.json" || path.is_dir() {
                    continue;
                }
                let Some((event, _)) = parse_file_name(&name) else {
                    report.problems.push(format!(
                        "{harness}/{version}/{name}: not `<event>-<n>.json`"
                    ));
                    continue;
                };
                count += 1;
                if !seen.contains(&event) {
                    seen.push(event.clone());
                }
                match fs::read(&path) {
                    Ok(bytes) => {
                        note_required(&mut report, harness, &event, &bytes);
                        report.problems.extend(
                            validate_payload(harness, &event, &bytes)
                                .into_iter()
                                .map(|p| format!("{harness}/{version}/{name}: {p}")),
                        );
                    }
                    Err(error) => report
                        .problems
                        .push(format!("{harness}/{version}/{name}: {error}")),
                }
            }
        }
        if count < MIN_PAYLOADS_PER_HARNESS {
            report.problems.push(format!(
                "{harness}: {count} payloads, fewer than {MIN_PAYLOADS_PER_HARNESS}"
            ));
        }
        report.counts.push((harness.to_string(), count));
        report.versions.push((harness.to_string(), versions));
        report.events_missing.push((
            harness.to_string(),
            EVENTS
                .iter()
                .filter(|event| !seen.iter().any(|s| s == *event))
                .map(|e| e.to_string())
                .collect(),
        ));
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hook::test_support::scratch;
    use serde_json::json;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn provenance(dir: &Path) {
        write(
            &dir.join("provenance.json"),
            r#"{"source":"synthesized","doc_url":"https://example.org/doc","retrieved":"2026-12-12"}"#,
        );
    }

    fn claude_prompt() -> String {
        json!({
            "session_id": "s", "transcript_path": "/t", "cwd": "/w", "hook_event_name": "UserPromptSubmit",
            "permission_mode": "default", "prompt": "hi"
        })
        .to_string()
    }

    #[test]
    fn file_names_follow_the_z7_pattern() {
        assert_eq!(
            parse_file_name("prompt-3.json"),
            Some(("prompt".to_string(), 3))
        );
        assert_eq!(
            parse_file_name("pre-tool-12.json"),
            Some(("pre-tool".to_string(), 12))
        );
        assert_eq!(
            parse_file_name("session-start-1.json"),
            Some(("session-start".to_string(), 1))
        );
        for bad in [
            "prompt-0.json",
            "prompt-01.json",
            "prompt.json",
            "tool-1.json",
            "prompt-1.txt",
            "stop-x.json",
        ] {
            assert_eq!(parse_file_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_complete_claude_prompt_has_no_problems() {
        assert!(validate_payload("claude-code", "prompt", claude_prompt().as_bytes()).is_empty());
    }

    #[test]
    fn a_missing_required_field_is_named() {
        let mut value: Value = serde_json::from_str(&claude_prompt()).unwrap();
        value.as_object_mut().unwrap().remove("prompt");
        let problems = validate_payload("claude-code", "prompt", value.to_string().as_bytes());
        assert!(
            problems.iter().any(|p| p.contains("`prompt`")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_required_field_of_the_wrong_type_is_named() {
        let cases = [
            ("prompt", json!(""), "prompt"),
            ("prompt", json!(5), "prompt"),
            ("cwd", json!(5), "cwd"),
            ("session_id", json!(null), "session_id"),
            ("permission_mode", json!(null), "permission_mode"),
            (
                "hook_event_name",
                json!(["UserPromptSubmit"]),
                "hook_event_name",
            ),
        ];
        for (key, bad, name) in cases {
            let mut value: Value = serde_json::from_str(&claude_prompt()).unwrap();
            value[key] = bad;
            let problems = validate_payload("claude-code", "prompt", value.to_string().as_bytes());
            assert!(
                problems
                    .iter()
                    .any(|p| p.contains(&format!("`{name}` must be"))),
                "{key}: {problems:?}"
            );
        }
    }

    #[test]
    fn counts_flags_and_lists_are_typed_and_a_null_transcript_path_is_allowed() {
        let stop = json!({
            "session_id": "s", "transcript_path": null, "cwd": "/w", "hook_event_name": "Stop",
            "stop_hook_active": "yes", "last_assistant_message": "done"
        });
        let problems = validate_payload("claude-code", "stop", stop.to_string().as_bytes());
        assert!(
            problems.iter().all(|p| !p.contains("transcript_path")),
            "{problems:?}"
        );
        let cursor = json!({
            "conversation_id": "c", "generation_id": "g", "model": "m", "hook_event_name": "stop",
            "cursor_version": "1", "workspace_roots": "/w", "user_email": null, "transcript_path": null,
            "status": "completed", "loop_count": "0"
        });
        let problems = validate_payload("cursor", "stop", cursor.to_string().as_bytes());
        assert!(
            problems
                .iter()
                .any(|p| p.contains("`workspace_roots` must be an array")),
            "{problems:?}"
        );
        assert!(
            problems
                .iter()
                .any(|p| p.contains("`loop_count` must be a number")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_nullable_field_must_be_text_or_null() {
        let cursor = json!({
            "conversation_id": "c", "generation_id": "g", "model": "m", "hook_event_name": "stop",
            "cursor_version": "1", "workspace_roots": ["/w"], "user_email": null, "transcript_path": null,
            "status": "completed", "loop_count": 0
        });
        let copilot = json!({
            "sessionId": "s", "timestamp": 1, "cwd": "/w", "transcriptPath": "/t",
            "stopReason": "end_turn", "stop_hook_active": false
        });
        for (harness, event, base, key) in [
            ("cursor", "stop", &cursor, "user_email"),
            ("cursor", "stop", &cursor, "transcript_path"),
            ("copilot", "stop", &copilot, "transcriptPath"),
        ] {
            for ok in [json!(null), json!("/t")] {
                let mut value = base.clone();
                value[key] = ok;
                let problems = validate_payload(harness, event, value.to_string().as_bytes());
                assert!(
                    problems.iter().all(|p| !p.contains(&format!("`{key}`"))),
                    "{harness} {key}: {problems:?}"
                );
            }
            for bad in [json!(5), json!({}), json!([]), json!(true)] {
                let mut value = base.clone();
                value[key] = bad.clone();
                let problems = validate_payload(harness, event, value.to_string().as_bytes());
                assert!(
                    problems
                        .iter()
                        .any(|p| p.contains(&format!("`{key}` must be a string or null"))),
                    "{harness} {key} {bad}: {problems:?}"
                );
            }
        }
    }

    #[test]
    fn a_wrong_native_event_name_is_rejected() {
        let mut value: Value = serde_json::from_str(&claude_prompt()).unwrap();
        value["hook_event_name"] = json!("PreToolUse");
        let problems = validate_payload("claude-code", "prompt", value.to_string().as_bytes());
        assert!(
            problems.iter().any(|p| p.contains("hook_event_name")),
            "{problems:?}"
        );
    }

    #[test]
    fn text_that_is_not_an_object_is_rejected() {
        assert!(!validate_payload("codex", "stop", b"{not json").is_empty());
        assert!(!validate_payload("codex", "stop", b"[1,2]").is_empty());
    }

    #[test]
    fn copilot_accepts_both_documented_spellings() {
        let camel = json!({"sessionId": "s", "timestamp": 1, "cwd": "/w", "prompt": "p"});
        let vscode = json!({
            "session_id": "s", "timestamp": "2026-12-12T00:00:00Z", "cwd": "/w", "prompt": "p",
            "hook_event_name": "UserPromptSubmit"
        });
        assert!(validate_payload("copilot", "prompt", camel.to_string().as_bytes()).is_empty());
        assert!(validate_payload("copilot", "prompt", vscode.to_string().as_bytes()).is_empty());
        let no_native = json!({"session_id": "s", "timestamp": "x", "cwd": "/w", "prompt": "p"});
        assert!(
            !validate_payload("copilot", "prompt", no_native.to_string().as_bytes()).is_empty()
        );
    }

    #[test]
    fn cursor_shell_and_tool_hooks_have_different_required_sets() {
        let common = json!({
            "conversation_id": "c", "generation_id": "g", "model": "m", "cursor_version": "1",
            "workspace_roots": ["/w"], "user_email": null, "transcript_path": null
        });
        let mut shell = common.clone();
        shell["hook_event_name"] = json!("beforeShellExecution");
        shell["command"] = json!("ls");
        shell["cwd"] = json!("/w");
        shell["sandbox"] = json!(false);
        assert!(validate_payload("cursor", "pre-tool", shell.to_string().as_bytes()).is_empty());
        let mut tool = shell.clone();
        tool["hook_event_name"] = json!("preToolUse");
        let problems = validate_payload("cursor", "pre-tool", tool.to_string().as_bytes());
        assert!(
            problems.iter().any(|p| p.contains("tool_name")),
            "{problems:?}"
        );
    }

    #[test]
    fn generic_nested_fields_are_checked_by_path() {
        let ok = json!({"event": "pre-tool", "session": "s", "cwd": "/w", "at": "2026-12-12T00:00:00Z",
            "tool": {"name": "Bash", "paths": []}});
        assert!(validate_payload("generic", "pre-tool", ok.to_string().as_bytes()).is_empty());
        let bad = json!({"event": "pre-tool", "session": "s", "cwd": "/w", "at": "2026-12-12T00:00:00Z",
            "tool": {"name": "Bash"}});
        let problems = validate_payload("generic", "pre-tool", bad.to_string().as_bytes());
        assert!(
            problems.iter().any(|p| p.contains("tool.paths")),
            "{problems:?}"
        );
    }

    #[test]
    fn provenance_needs_its_three_keys_and_nothing_else() {
        let good =
            br#"{"source":"synthesized","doc_url":"https://x.test/a","retrieved":"2026-12-12"}"#;
        assert!(validate_provenance(good).is_empty());
        assert!(!validate_provenance(
            br#"{"source":"guessed","doc_url":"https://x.test/a","retrieved":"2026-12-12"}"#
        )
        .is_empty());
        assert!(!validate_provenance(
            br#"{"source":"recorded","doc_url":"ftp://x","retrieved":"2026-12-12"}"#
        )
        .is_empty());
        assert!(!validate_provenance(
            br#"{"source":"recorded","doc_url":"https://x.test","retrieved":"12/12/2026"}"#
        )
        .is_empty());
        assert!(!validate_provenance(
            br#"{"source":"recorded","doc_url":"https://x.test","retrieved":"2026-13-01"}"#
        )
        .is_empty());
        assert!(!validate_provenance(br#"{"source":"recorded","doc_url":"https://x.test","retrieved":"2026-12-12","extra":1}"#).is_empty());
        assert!(!validate_provenance(b"nope").is_empty());
    }

    #[test]
    fn check_flags_a_short_set_a_missing_provenance_and_a_forbidden_name() {
        let root = scratch("corpus-check");
        let version = root.join("claude-code/v1");
        for n in 1..=3 {
            write(&version.join(format!("prompt-{n}.json")), &claude_prompt());
        }
        write(&version.join("package.json"), "{}");
        let report = check(&root);
        assert!(
            report.problems.iter().any(|p| p.contains("fewer than 12")),
            "{:?}",
            report.problems
        );
        assert!(report
            .problems
            .iter()
            .any(|p| p.contains("provenance.json is missing")));
        assert!(report.problems.iter().any(|p| p.contains("package.json")));
        assert!(report
            .problems
            .iter()
            .any(|p| p.contains("codex: directory is missing")));
        assert!(!report.ok());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn check_passes_twelve_valid_payloads_with_provenance_and_load_reads_them_in_order() {
        let root = scratch("corpus-pass");
        let version = root.join("claude-code/v1");
        provenance(&version);
        for n in 1..=12 {
            write(&version.join(format!("prompt-{n}.json")), &claude_prompt());
        }
        write(
            &version.join("stop-1.json"),
            &json!({"session_id": "s", "transcript_path": "/t", "cwd": "/w", "hook_event_name": "Stop",
                "permission_mode": "default", "stop_hook_active": false, "last_assistant_message": "x"})
            .to_string(),
        );
        let report = check(&root);
        let claude_problems: Vec<&String> = report
            .problems
            .iter()
            .filter(|p| p.starts_with("claude-code"))
            .collect();
        assert!(claude_problems.is_empty(), "{claude_problems:?}");
        let count = report
            .counts
            .iter()
            .find(|(h, _)| h == "claude-code")
            .unwrap()
            .1;
        assert_eq!(count, 13);
        let corpus = load(&root, &[]).unwrap();
        assert_eq!(corpus.sets.len(), 1);
        assert_eq!(corpus.sets[0].payloads.first().unwrap().event, "prompt");
        assert_eq!(corpus.sets[0].payloads.last().unwrap().event, "stop");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn load_refuses_an_empty_tree_and_a_badly_named_file() {
        let root = scratch("corpus-load");
        assert!(load(&root, &[]).is_err());
        write(&root.join("codex/v1/oops.json"), "{}");
        assert!(load(&root, &[]).is_err());
        fs::remove_dir_all(&root).unwrap();
    }
}
