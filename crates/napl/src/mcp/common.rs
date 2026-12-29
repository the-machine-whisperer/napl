use std::path::Path;

use serde_json::{json, Map, Value};

use super::state::unknown_module;
use crate::amend::{Refusal, REFUSAL_CODES};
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
