use std::path::Path;

use napl_store::hash::content_hash;
use serde_json::{json, Map, Value};

use super::drafts::list_proposals;
use super::tools::no_workspace;
use crate::amend_proto::{outline, Outline, Refusal, Sentence};
use crate::error::OutcomeCode;
use crate::source::SourceModule;
use crate::workspace::discover_sources;

struct Scope {
    modules: Option<Vec<String>>,
    paths: Option<Vec<String>>,
    full: bool,
}

pub fn napl_state(workspace: Option<&Path>, arguments: &Value) -> Result<Value, Refusal> {
    let scope = parse_scope(arguments)?;
    let workspace = workspace.ok_or_else(no_workspace)?;
    let sources = discover(workspace)?;
    let selected = select(&sources, &scope)?;
    let mut modules = Vec::with_capacity(selected.len());
    for source in selected {
        let text = read_module(workspace, source)?;
        modules.push(module_json(source, &text, scope.full));
    }
    Ok(json!({
        "head": read_head(workspace),
        "branch": read_branch(workspace),
        "modules": modules,
        "openProposals": open_proposals(workspace, &sources),
        "undispositioned": [],
        "drift": {"d0": null, "d1": null, "d2Open": null},
        "captureGaps": [],
        "notComputed": ["undispositioned", "drift", "captureGaps"],
    }))
}

pub fn discover(workspace: &Path) -> Result<Vec<SourceModule>, Refusal> {
    discover_sources(workspace).map_err(|err| {
        let code = if err.code == OutcomeCode::MappingIntegrity {
            "prompt-invalid"
        } else {
            "io-error"
        };
        Refusal::new(code, "workspace", format!("the workspace's prompts do not read: {}", err.detail))
    })
}

pub fn read_module(workspace: &Path, source: &SourceModule) -> Result<String, Refusal> {
    std::fs::read_to_string(workspace.join(&source.path)).map_err(|err| {
        Refusal::new(
            "io-error",
            source.path.clone(),
            format!("the prompt file does not read: {err}"),
        )
    })
}

fn invalid(at: &str, hint: &str) -> Refusal {
    Refusal::new("usage", at, hint)
}

fn string_list(value: Option<&Value>, at: &str) -> Result<Option<Vec<String>>, Refusal> {
    let Some(value) = value else {
        return Ok(None);
    };
    let items = value.as_array().ok_or_else(|| invalid(at, "an array of strings"))?;
    items
        .iter()
        .map(|item| item.as_str().map(str::to_string).ok_or_else(|| invalid(at, "an array of strings")))
        .collect::<Result<Vec<String>, Refusal>>()
        .map(Some)
}

fn parse_scope(arguments: &Value) -> Result<Scope, Refusal> {
    let empty = Map::new();
    let map = arguments.as_object().unwrap_or(&empty);
    if let Some(extra) = map.keys().find(|key| *key != "scope" && *key != "depth") {
        return Err(invalid(extra, "napl_state takes only scope and depth"));
    }
    let full = match map.get("depth") {
        None => false,
        Some(Value::String(depth)) if depth == "digest" => false,
        Some(Value::String(depth)) if depth == "full" => true,
        Some(_) => return Err(invalid("depth", "depth is digest or full")),
    };
    let scope = map.get("scope").map(|value| value.as_object().ok_or_else(|| invalid("scope", "scope is an object")));
    let scope = scope.transpose()?.unwrap_or(&empty);
    if let Some(extra) = scope.keys().find(|key| *key != "modules" && *key != "paths") {
        return Err(invalid(&format!("scope.{extra}"), "scope takes only modules and paths"));
    }
    Ok(Scope {
        modules: string_list(scope.get("modules"), "scope.modules")?,
        paths: string_list(scope.get("paths"), "scope.paths")?,
        full,
    })
}

pub fn cover_of(source: &SourceModule) -> &str {
    source.path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn covers(source: &SourceModule, path: &str) -> bool {
    let cover = cover_of(source);
    cover.is_empty() || path == cover || path.starts_with(&format!("{cover}/"))
}

fn select<'a>(sources: &'a [SourceModule], scope: &Scope) -> Result<Vec<&'a SourceModule>, Refusal> {
    if let Some(names) = &scope.modules {
        if let Some(missing) = names.iter().find(|name| !sources.iter().any(|source| &source.module == *name)) {
            return Err(unknown_module(sources, missing, "scope.modules"));
        }
    }
    Ok(sources
        .iter()
        .filter(|source| scope.modules.as_ref().is_none_or(|names| names.contains(&source.module)))
        .filter(|source| {
            scope
                .paths
                .as_ref()
                .is_none_or(|paths| paths.iter().any(|path| covers(source, path)))
        })
        .collect())
}

pub fn unknown_module(sources: &[SourceModule], name: &str, at: &str) -> Refusal {
    let names: Vec<&str> = sources.iter().map(|source| source.module.as_str()).collect();
    Refusal::new(
        "reference-unresolvable",
        at,
        format!("no module is named {name:?}; the workspace's modules are {}", names.join(", ")),
    )
}

fn sentence_json(module: &str, shape: &Outline, sentence: &Sentence) -> Value {
    let anchor = sentence
        .section
        .map_or(String::new(), |index| shape.sections[index].anchor.clone());
    let short = &sentence.hash[..16];
    let same: Vec<&Sentence> = shape
        .sentences
        .iter()
        .filter(|other| other.section == sentence.section && other.hash.starts_with(short))
        .collect();
    let ordinal = same.iter().position(|other| other.id == sentence.id).unwrap_or(0) + 1;
    let reference = if same.len() > 1 {
        format!("{module}#{anchor}/{short}~{ordinal}")
    } else {
        format!("{module}#{anchor}/{short}")
    };
    json!({
        "id": sentence.id,
        "ref": reference,
        "text": sentence.text,
        "lines": [sentence.line_start, sentence.line_end],
    })
}

fn module_json(source: &SourceModule, text: &str, full: bool) -> Value {
    let shape = outline(text);
    let sections: Vec<Value> = shape
        .sections
        .iter()
        .enumerate()
        .map(|(index, section)| {
            let sentences = shape.sentences_of(index);
            let mut entry = json!({
                "anchor": section.anchor,
                "title": section.title,
                "level": section.level,
                "sentenceCount": sentences.len(),
            });
            if full {
                entry["sentences"] = sentences
                    .iter()
                    .map(|sentence| sentence_json(&source.module, &shape, sentence))
                    .collect();
            }
            entry
        })
        .collect();
    json!({
        "name": source.module,
        "kind": "generated",
        "path": source.path,
        "base": content_hash(text),
        "sections": sections,
    })
}

fn read_head(workspace: &Path) -> Value {
    std::fs::read_to_string(workspace.join(".napl").join("store").join("HEAD"))
        .ok()
        .map(|head| head.trim().to_string())
        .filter(|head| !head.is_empty())
        .map_or(Value::Null, Value::String)
}

fn read_branch(workspace: &Path) -> Value {
    std::fs::read_to_string(workspace.join(".git").join("HEAD"))
        .ok()
        .and_then(|head| head.trim().strip_prefix("ref: refs/heads/").map(str::to_string))
        .map_or(Value::Null, Value::String)
}

fn open_proposals(workspace: &Path, sources: &[SourceModule]) -> Vec<Value> {
    list_proposals(workspace)
        .into_iter()
        .map(|proposal| {
            let module = proposal["module"].as_str().unwrap_or_default().to_string();
            let current = sources
                .iter()
                .find(|source| source.module == module)
                .and_then(|source| std::fs::read_to_string(workspace.join(&source.path)).ok())
                .map(|text| content_hash(&text));
            let status = match current {
                Some(hash) if proposal["base"].as_str() == Some(hash.as_str()) => "open",
                Some(hash) if proposal["result"]["hash"].as_str() == Some(hash.as_str()) => "applied",
                _ => "stale",
            };
            json!({
                "id": proposal["id"],
                "module": module,
                "summary": proposal["rationale"].as_str().unwrap_or("an amendment with no rationale"),
                "status": status,
            })
        })
        .collect()
}
