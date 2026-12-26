use std::path::Path;

use napl_store::hash::content_hash;
use serde_json::{json, Map, Value};

use super::drafts::list_proposals;
use super::tools::no_workspace;
use crate::amend::{outline, Outline, Refusal, Sentence};
use crate::digest::{drift_counts, inline, open_proposals};
use crate::error::OutcomeCode;
use crate::event_store::links::{self, PromptEvent};
use crate::kinds::{kind_of, ModuleKind};
use crate::proposals::ProposalView;
use crate::source::SourceModule;
use crate::workspace::discover_sources;

const LISTED_LIMIT: usize = 50;
const PREVIEW_CHARS: usize = 120;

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
    let events = links::undispositioned(workspace).map_err(|err| store_refusal(&err))?;
    let gaps = links::capture_gaps(workspace).map_err(|err| store_refusal(&err))?;
    let omitted_events = events.len().saturating_sub(LISTED_LIMIT);
    let omitted_gaps = gaps.len().saturating_sub(LISTED_LIMIT);
    let drift = drift_counts(workspace);
    let mut state = json!({
        "head": read_head(workspace),
        "branch": read_branch(workspace),
        "modules": modules,
        "openProposals": proposals_json(workspace, &sources),
        "undispositioned": events.iter().skip(omitted_events).map(event_json).collect::<Vec<Value>>(),
        "drift": {
            "d0": drift.map(|(d0, _)| d0),
            "d1": drift.map(|(_, d1)| d1),
            "d2Open": null,
        },
        "captureGaps": gaps.into_iter().skip(omitted_gaps).collect::<Vec<Value>>(),
    });
    if omitted_events + omitted_gaps > 0 {
        state["omitted"] = json!({"undispositioned": omitted_events, "captureGaps": omitted_gaps});
    }
    Ok(state)
}

fn store_refusal(err: &std::io::Error) -> Refusal {
    Refusal::new(
        "io-error",
        "workspace",
        format!("the local event store does not read: {err}"),
    )
}

fn event_json(event: &PromptEvent) -> Value {
    json!({
        "promptEventId": event.id,
        "preview": inline(&event.prompt, PREVIEW_CHARS),
        "at": event.at,
        "editedPaths": event.edited_paths,
    })
}

pub fn discover(workspace: &Path) -> Result<Vec<SourceModule>, Refusal> {
    discover_sources(workspace).map_err(|err| {
        let code = if err.code == OutcomeCode::MappingIntegrity {
            "prompt-invalid"
        } else {
            "io-error"
        };
        Refusal::new(
            code,
            "workspace",
            format!("the workspace's prompts do not read: {}", err.detail),
        )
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
    let items = value
        .as_array()
        .ok_or_else(|| invalid(at, "an array of strings"))?;
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_string)
                .ok_or_else(|| invalid(at, "an array of strings"))
        })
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
    let scope = map.get("scope").map(|value| {
        value
            .as_object()
            .ok_or_else(|| invalid("scope", "scope is an object"))
    });
    let scope = scope.transpose()?.unwrap_or(&empty);
    if let Some(extra) = scope
        .keys()
        .find(|key| *key != "modules" && *key != "paths")
    {
        return Err(invalid(
            &format!("scope.{extra}"),
            "scope takes only modules and paths",
        ));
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

fn select<'a>(
    sources: &'a [SourceModule],
    scope: &Scope,
) -> Result<Vec<&'a SourceModule>, Refusal> {
    if let Some(names) = &scope.modules {
        if let Some(missing) = names
            .iter()
            .find(|name| !sources.iter().any(|source| &source.module == *name))
        {
            return Err(unknown_module(sources, missing, "scope.modules"));
        }
    }
    Ok(sources
        .iter()
        .filter(|source| {
            scope
                .modules
                .as_ref()
                .is_none_or(|names| names.contains(&source.module))
        })
        .filter(|source| {
            scope
                .paths
                .as_ref()
                .is_none_or(|paths| paths.iter().any(|path| covers(source, path)))
        })
        .collect())
}

pub fn unknown_module(sources: &[SourceModule], name: &str, at: &str) -> Refusal {
    let names: Vec<&str> = sources
        .iter()
        .map(|source| source.module.as_str())
        .collect();
    Refusal::new(
        "reference-unresolvable",
        at,
        format!(
            "no module is named {name:?}; the workspace's modules are {}",
            names.join(", ")
        ),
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
    let ordinal = same
        .iter()
        .position(|other| other.id == sentence.id)
        .unwrap_or(0)
        + 1;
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

fn kind_name(text: &str) -> &'static str {
    match kind_of(text) {
        Ok(ModuleKind::Anchored) => "anchored",
        Ok(ModuleKind::Spec) => "spec",
        _ => "generated",
    }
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
        "kind": kind_name(text),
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
        .and_then(|head| {
            head.trim()
                .strip_prefix("ref: refs/heads/")
                .map(str::to_string)
        })
        .map_or(Value::Null, Value::String)
}

fn proposal_json(view: &ProposalView) -> Value {
    json!({
        "id": view.id,
        "module": view.module,
        "summary": view.summary,
        "status": view.state,
        "promptEventIds": view.prompt_event_ids,
    })
}

fn proposals_json(workspace: &Path, sources: &[SourceModule]) -> Vec<Value> {
    open_proposals(workspace).map_or_else(
        || drafted_proposals(workspace, sources),
        |views| views.iter().map(proposal_json).collect(),
    )
}

fn drafted_proposals(workspace: &Path, sources: &[SourceModule]) -> Vec<Value> {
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
