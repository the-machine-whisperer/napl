use serde_json::{Map, Value};

pub const HARNESS_ORIGIN: &str = "harness";
const EXPANSION_FIELD: &str = "expansion_type";
const EXPANSION_ARGUMENTS: &str = "command_args";
const EXPANSION_KINDS: [&str; 2] = ["slash_command", "mcp_prompt"];
const NOTIFICATION_TAG: &str = "task-notification";
const NOTIFICATION_PREAMBLE: &str = "[SYSTEM NOTIFICATION";
const ARGUMENTS_TAG: &str = "command-args";
const COMMAND_TAGS: [&str; 3] = ["command-message", "command-name", ARGUMENTS_TAG];

fn opens(text: &str, tag: &str) -> bool {
    text.strip_prefix('<')
        .and_then(|rest| rest.strip_prefix(tag))
        .is_some_and(|rest| rest.starts_with('>') || rest.starts_with(char::is_whitespace))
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

fn arguments(text: &str) -> &str {
    let open = format!("<{ARGUMENTS_TAG}>");
    text.split_once(open.as_str())
        .and_then(|(_, rest)| rest.split_once(&format!("</{ARGUMENTS_TAG}>")))
        .map_or("", |(inner, _)| inner.trim())
}

fn bare_command(text: &str) -> bool {
    COMMAND_TAGS.iter().any(|tag| opens(text, tag))
        && COMMAND_TAGS.iter().any(|tag| ends_with_tag(text, tag))
        && arguments(text).is_empty()
}

fn bare_expansion(payload: &Map<String, Value>) -> bool {
    let text = |key: &str| payload.get(key).and_then(Value::as_str);
    text(EXPANSION_FIELD).is_some_and(|kind| EXPANSION_KINDS.contains(&kind))
        && text(EXPANSION_ARGUMENTS).is_some_and(|given| given.trim().is_empty())
}

pub fn harness_generated(payload: &Map<String, Value>, prompt: &str) -> bool {
    let text = prompt.trim();
    bare_expansion(payload) || notification(text) || bare_command(text)
}
