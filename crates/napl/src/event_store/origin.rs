use serde_json::{Map, Value};

pub const HARNESS_ORIGIN: &str = "harness";
const EXPANSION_FIELD: &str = "expansion_type";
const EXPANSION_KINDS: [&str; 2] = ["slash_command", "mcp_prompt"];
const NOTIFICATION_TAG: &str = "task-notification";
const NOTIFICATION_PREAMBLE: &str = "[SYSTEM NOTIFICATION";
const PEER_TAGS: [&str; 2] = ["cross-session-message", "agent-message"];
const PEER_PREAMBLE: &str = "Another Claude session sent a message:";
const COMMAND_TAGS: [&str; 3] = ["command-message", "command-name", "command-args"];

fn opens(text: &str, tag: &str) -> bool {
    text.strip_prefix('<')
        .and_then(|rest| rest.strip_prefix(tag))
        .is_some_and(|rest| rest.starts_with('>') || rest.starts_with(char::is_whitespace))
}

fn closes(text: &str, tag: &str) -> bool {
    text.contains(&format!("</{tag}>"))
}

fn ends_with_tag(text: &str, tag: &str) -> bool {
    text.ends_with(&format!("</{tag}>"))
}

fn notification(text: &str) -> bool {
    let body = if text.starts_with(NOTIFICATION_PREAMBLE) {
        match text.find(&format!("<{NOTIFICATION_TAG}>")) {
            Some(at) => &text[at..],
            None => return false,
        }
    } else {
        text
    };
    opens(body, NOTIFICATION_TAG) && ends_with_tag(body, NOTIFICATION_TAG)
}

fn peer_message(text: &str) -> bool {
    let body = text
        .strip_prefix(PEER_PREAMBLE)
        .map_or(text, str::trim_start);
    PEER_TAGS
        .iter()
        .any(|tag| opens(body, tag) && closes(body, tag))
}

fn command_expansion(text: &str) -> bool {
    COMMAND_TAGS.iter().any(|tag| opens(text, tag))
        && COMMAND_TAGS.iter().any(|tag| ends_with_tag(text, tag))
}

pub fn harness_generated(payload: &Map<String, Value>, prompt: &str) -> bool {
    let expanded = payload
        .get(EXPANSION_FIELD)
        .and_then(Value::as_str)
        .is_some_and(|kind| EXPANSION_KINDS.contains(&kind));
    let text = prompt.trim();
    expanded || notification(text) || peer_message(text) || command_expansion(text)
}
