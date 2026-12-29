use std::path::Path;

use serde_json::{json, Map, Value};

use super::state::{discover, unknown_module};
use crate::amend::{Refusal, REFUSAL_CODES};
use crate::canon::canonical_bytes;
use crate::error::{CompilerError, OutcomeCode};
use crate::kinds::ModuleKind;
use crate::source::SourceModule;
use crate::workspace::covers_path;

pub struct Scope {
    pub modules: Option<Vec<String>>,
    pub paths: Option<Vec<String>>,
}

impl Scope {
    pub fn module(&self, name: &str) -> bool {
        self.modules
            .as_ref()
            .is_none_or(|names| names.iter().any(|one| one == name))
    }

    pub fn path(&self, path: &str) -> bool {
        self.paths
            .as_ref()
            .is_none_or(|paths| paths.iter().any(|scoped| under(scoped, path)))
    }
}

fn under(scoped: &str, path: &str) -> bool {
    let scoped = scoped.trim_end_matches('/');
    scoped.is_empty() || path == scoped || path.starts_with(&format!("{scoped}/"))
}

pub fn covers(workspace: &Path, source: &SourceModule, path: &str) -> bool {
    match source.kind {
        ModuleKind::Anchored => covers_path(workspace, &source.covers, path),
        ModuleKind::Generated => {
            let dir = source.path.rsplit_once('/').map_or("", |(dir, _)| dir);
            under(dir, path)
        }
        ModuleKind::Spec => false,
    }
}

pub fn usage(at: &str, hint: impl Into<String>) -> Refusal {
    Refusal::new("usage", at, hint)
}

pub fn failed(at: &str, err: CompilerError) -> Refusal {
    let code = match err.code {
        OutcomeCode::PromptInvalid | OutcomeCode::MappingIntegrity => "prompt-invalid",
        OutcomeCode::ReferenceUnresolvable => "reference-unresolvable",
        OutcomeCode::Usage => "usage",
        _ => "io-error",
    };
    Refusal::new(code, at, err.detail)
}

pub fn members<'a>(
    arguments: &'a Value,
    tool: &str,
    allowed: &[&str],
) -> Result<&'a Map<String, Value>, Refusal> {
    let map = arguments
        .as_object()
        .ok_or_else(|| usage("arguments", format!("{tool} takes an object")))?;
    match map.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(extra) => Err(usage(
            extra,
            format!("{tool} takes only {}", allowed.join(", ")),
        )),
        None => Ok(map),
    }
}

pub fn strings(value: Option<&Value>, at: &str) -> Result<Option<Vec<String>>, Refusal> {
    let Some(value) = value else {
        return Ok(None);
    };
    value
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .map(|item| item.as_str().map(str::to_string))
                .collect::<Option<Vec<String>>>()
        })
        .map(Some)
        .ok_or_else(|| usage(at, "an array of strings"))
}

pub fn text<'a>(map: &'a Map<String, Value>, key: &str, limit: usize) -> Result<&'a str, Refusal> {
    map.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty() && value.chars().count() <= limit)
        .ok_or_else(|| {
            usage(
                key,
                format!("{key} is a non-empty string of at most {limit} characters"),
            )
        })
}

pub fn scope(value: Option<&Value>, sources: &[SourceModule]) -> Result<Scope, Refusal> {
    let empty = Value::Object(Map::new());
    let map = members(value.unwrap_or(&empty), "scope", &["modules", "paths"])?;
    let scope = Scope {
        modules: strings(map.get("modules"), "scope.modules")?,
        paths: strings(map.get("paths"), "scope.paths")?,
    };
    let unknown = scope.modules.iter().flatten().find(|name| {
        !sources
            .iter()
            .any(|source| source.module.as_str() == name.as_str())
    });
    match unknown {
        Some(name) => Err(unknown_module(sources, name, "scope.modules")),
        None => Ok(scope),
    }
}

pub fn root(workspace: Option<&Path>) -> Result<&Path, Refusal> {
    workspace.ok_or_else(super::tools::no_workspace)
}

pub fn delimited(text: &str) -> String {
    format!("<napl-data>\n{}\n</napl-data>", text.replace('<', "&lt;"))
}

const OPEN_TAG: &str = "<napl-data>\n";
const CLOSE_TAG: &str = "\n</napl-data>";

const NAME_KEYS: [&str; 18] = [
    "after",
    "anchor",
    "awaitingDirection",
    "branch",
    "editedPaths",
    "id",
    "module",
    "modulePath",
    "modules",
    "name",
    "path",
    "paths",
    "ref",
    "resourceLink",
    "section",
    "sentence",
    "sentenceRef",
    "uri",
];

fn bare(name: &str) -> bool {
    !name
        .chars()
        .any(|one| matches!(one, '<' | '>') || one.is_control())
}

fn is_delimited(text: &str) -> bool {
    text.strip_prefix(OPEN_TAG)
        .and_then(|rest| rest.strip_suffix(CLOSE_TAG))
        .is_some_and(|inner| !inner.contains('<'))
}

fn outside(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once(OPEN_TAG) {
        let Some((_, tail)) = after.split_once(CLOSE_TAG) else {
            break;
        };
        out.push_str(before);
        rest = tail;
    }
    out.push_str(rest);
    out
}

fn each_string(value: &mut Value, key: &str, visit: &mut dyn FnMut(&str, &mut Value)) {
    match value {
        Value::String(_) => visit(key, value),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| each_string(item, key, visit)),
        Value::Object(members) => members
            .iter_mut()
            .filter(|(name, _)| name.as_str() != "inputRequests")
            .for_each(|(name, member)| each_string(member, name, visit)),
        _ => {}
    }
}

fn canonical_text(value: &Value) -> String {
    String::from_utf8_lossy(&canonical_bytes(value))
        .trim_end()
        .to_string()
}

struct Opened {
    repeated: Vec<usize>,
    embedded: Vec<(usize, String, Value)>,
}

fn entries<'a>(message: &'a mut Value, list: &str) -> impl Iterator<Item = &'a mut Value> {
    message
        .get_mut("result")
        .and_then(|result| result.get_mut(list))
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
}

fn open(message: &mut Value) -> Opened {
    let said = message["result"]
        .get("structuredContent")
        .map(canonical_text);
    let mut repeated = Vec::new();
    for (at, item) in entries(message, "content").enumerate() {
        if said.is_some() && item["text"].as_str() == said.as_deref() {
            item["text"] = Value::Null;
            repeated.push(at);
        }
    }
    let mut embedded = Vec::new();
    for (at, entry) in entries(message, "contents").enumerate() {
        if entry["mimeType"] != "application/json" {
            continue;
        }
        let Some(text) = entry["text"].as_str().map(str::to_string) else {
            continue;
        };
        if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
            entry["text"] = parsed.clone();
            embedded.push((at, text, parsed));
        }
    }
    Opened { repeated, embedded }
}

fn close(message: &mut Value, opened: Opened) {
    let said = message["result"]
        .get("structuredContent")
        .map(canonical_text);
    for (at, item) in entries(message, "content").enumerate() {
        if opened.repeated.contains(&at) {
            item["text"] = json!(said);
        }
    }
    for (at, entry) in entries(message, "contents").enumerate() {
        if let Some((_, text, parsed)) = opened.embedded.iter().find(|(held, ..)| *held == at) {
            let kept = if entry["text"] == *parsed {
                text.clone()
            } else {
                canonical_text(&entry["text"])
            };
            entry["text"] = Value::String(kept);
        }
    }
}

fn answered(message: &mut Value, visit: &mut dyn FnMut(&str, &mut Value)) {
    for part in ["result", "error"] {
        if let Some(value) = message.get_mut(part) {
            each_string(value, part, visit);
        }
    }
}

/// Whether the answer holds prose that can name a module or a file it does not
/// also list: an error, a refusal, a hint, a resource or a prompt.
fn may_quote(message: &Value) -> bool {
    let result = &message["result"];
    message.get("error").is_some()
        || result["isError"] == true
        || result.get("contents").is_some()
        || result.get("messages").is_some()
        || result["structuredContent"].get("hint").is_some()
}

fn unsafe_names(workspace: Option<&Path>, message: &mut Value) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut collect = |key: &str, value: &mut Value| {
        let found = value
            .as_str()
            .filter(|text| NAME_KEYS.contains(&key) && !bare(text) && !is_delimited(text));
        names.extend(found.map(str::to_string));
    };
    answered(message, &mut collect);
    for entry in entries(message, "contents") {
        let text = entry["text"]
            .as_str()
            .filter(|_| entry["mimeType"] == "application/json");
        if let Some(mut parsed) = text.and_then(|text| serde_json::from_str::<Value>(text).ok()) {
            each_string(&mut parsed, "contents", &mut collect);
        }
    }
    let sources = workspace
        .filter(|_| may_quote(message))
        .and_then(|workspace| discover(workspace).ok());
    for source in sources.iter().flatten() {
        names.extend(
            [&source.module, &source.path]
                .into_iter()
                .filter(|name| !bare(name))
                .cloned(),
        );
    }
    let quoted: Vec<String> = names
        .iter()
        .map(|name| format!("{name:?}").trim_matches('"').to_string())
        .collect();
    names.extend(quoted);
    names
}

/// The one pass every MCP answer takes before it leaves: an anchor, a ref, a
/// module name, a path or a branch that could read as markup leaves as data, and
/// so does a sentence of napl's own that quotes one. The elicitation message is
/// shown to a person and passes as it is.
pub fn guard(workspace: Option<&Path>, message: &mut Value) {
    if message["method"] == "elicitation/create" {
        return;
    }
    let names = unsafe_names(workspace, message);
    if names.is_empty() {
        return;
    }
    let opened = open(message);
    answered(message, &mut |key, value| {
        let Some(text) = value.as_str().filter(|text| !is_delimited(text)) else {
            return;
        };
        let shown = outside(text);
        if (NAME_KEYS.contains(&key) && !bare(text))
            || names.iter().any(|name| shown.contains(name.as_str()))
        {
            *value = json!(delimited(text));
        }
    });
    close(message, opened);
}

pub fn delimit(value: &mut Value) {
    if let Some(text) = value.as_str().filter(|text| !text.is_empty()) {
        *value = json!(delimited(text));
    }
}

pub fn refusal_json(refusal: &Refusal) -> Value {
    let mut shown = refusal.to_json();
    if refusal.code == "prompt-invalid" {
        delimit(&mut shown["hint"]);
    }
    shown
}

pub fn scope_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {"modules": string_list(), "paths": string_list()},
    })
}

pub fn string_list() -> Value {
    json!({"type": "array", "items": {"type": "string"}})
}

pub fn refusal_schema() -> Value {
    json!({
        "type": "object",
        "required": ["code", "where", "hint"],
        "additionalProperties": false,
        "properties": {
            "code": {"enum": REFUSAL_CODES},
            "where": {"type": "string"},
            "hint": {"type": "string"},
        },
    })
}

pub fn answered_or_refused(answer: Value) -> Value {
    let refused = json!({"type": "object", "required": ["refusal"], "properties": {"refusal": refusal_schema()}});
    json!({"type": "object", "anyOf": [answer, refused]})
}
