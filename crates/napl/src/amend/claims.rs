use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Map, Value};

use super::ops::resolve_sentence;
use super::outline::Outline;
use super::refusal::{usage, Refusal};
use crate::kinds::{gone_files, statements, ModuleKind};
use crate::source::SourceModule;
use crate::workspace::covered_files;

pub struct ClaimContext<'a> {
    pub workspace: &'a Path,
    pub cover: &'a str,
    pub module: &'a SourceModule,
    pub base: &'a str,
    pub result: &'a str,
    pub outline: &'a Outline,
    pub removed: &'a [String],
    pub result_lines: usize,
}

const CLAIM_KEYS: [&str; 4] = ["sentence", "path", "lines", "direction"];

enum Cover {
    Directory,
    Globs(BTreeMap<String, Vec<u8>>),
    Nothing,
}

pub fn validate_claims(context: &ClaimContext, value: &Value) -> Result<Vec<Value>, Refusal> {
    let Some(items) = value.as_array() else {
        return Err(usage("attribution", "attribution is an array of claims"));
    };
    let cover = if items.is_empty() {
        Cover::Directory
    } else {
        cover_of(context)?
    };
    items
        .iter()
        .enumerate()
        .map(|(index, item)| validate_claim(context, &cover, index, item))
        .collect()
}

fn cover_of(context: &ClaimContext) -> Result<Cover, Refusal> {
    match context.module.kind {
        ModuleKind::Generated => Ok(Cover::Directory),
        ModuleKind::Spec => Ok(Cover::Nothing),
        ModuleKind::Anchored => covered_files(context.workspace, &context.module.covers)
            .map(Cover::Globs)
            .map_err(|err| Refusal::new("io-error", "attribution", err.detail)),
    }
}

fn validate_claim(
    context: &ClaimContext,
    cover: &Cover,
    index: usize,
    item: &Value,
) -> Result<Value, Refusal> {
    let at = format!("attribution[{index}]");
    let Some(map) = item.as_object() else {
        return Err(usage(
            at,
            "each claim is an object with sentence, path and lines",
        ));
    };
    if let Some(extra) = map.keys().find(|key| !CLAIM_KEYS.contains(&key.as_str())) {
        return Err(usage(
            format!("{at}.{extra}"),
            "a claim takes only sentence, path, lines and direction",
        ));
    }
    check_direction(map, &at)?;
    if let Cover::Nothing = cover {
        return Err(Refusal::new(
            "attribution-out-of-cover",
            format!("{at}.path"),
            "a spec module describes no code, so it takes no claims",
        ));
    }
    let sentence = claim_sentence(context, map, &at)?;
    claimable(context, &sentence, &format!("{at}.sentence"))?;
    let path = claim_path(context, cover, map, &at)?;
    let lines = claim_lines(context, cover, map, &at, &path)?;
    Ok(json!({"direction": "prompt_to_code", "lines": lines, "path": path, "sentence": sentence}))
}

fn claimable(context: &ClaimContext, sentence: &Value, at: &str) -> Result<(), Refusal> {
    if context.module.kind != ModuleKind::Anchored {
        return Ok(());
    }
    let (text, range) = match sentence {
        Value::String(_) => (context.base, None),
        named => (context.result, named.get("promptLines").and_then(line_pair)),
    };
    let landable = statements(&context.module.path, text)
        .map_err(|err| Refusal::new("prompt-invalid", at.to_string(), err.detail))?;
    let holds = landable.iter().any(|statement| match range {
        Some((first, last)) => {
            statement.lines.0 as usize <= last && first <= statement.lines.1 as usize
        }
        None => sentence.as_str() == Some(statement.id.as_str()),
    });
    holds.then_some(()).ok_or_else(|| {
        Refusal::new(
            "reference-unresolvable",
            at.to_string(),
            "it names no sentence a claim can hold; headings, code fences, docs fences and test blocks are never claimed",
        )
    })
}

fn check_direction(map: &Map<String, Value>, at: &str) -> Result<(), Refusal> {
    match map.get("direction") {
        None => Ok(()),
        Some(Value::String(direction)) if direction == "prompt_to_code" => Ok(()),
        Some(_) => Err(usage(
            format!("{at}.direction"),
            "direction is prompt_to_code",
        )),
    }
}

fn claim_sentence(
    context: &ClaimContext,
    map: &Map<String, Value>,
    at: &str,
) -> Result<Value, Refusal> {
    let where_sentence = format!("{at}.sentence");
    match map.get("sentence") {
        Some(Value::String(id)) => {
            let sentence = resolve_sentence(context.outline, id, &where_sentence)?;
            if context.removed.contains(&sentence.id) {
                return Err(Refusal::new(
                    "reference-unresolvable",
                    where_sentence,
                    format!("the proposal removes sentence {id}, so no claim can name it"),
                ));
            }
            Ok(Value::String(sentence.id.clone()))
        }
        Some(Value::Object(lines)) => prompt_lines(context, lines, &where_sentence),
        _ => Err(usage(
            where_sentence,
            "sentence is a sentence id from the base or {promptLines: [first, last]} in the amended prompt",
        )),
    }
}

fn prompt_lines(
    context: &ClaimContext,
    lines: &Map<String, Value>,
    at: &str,
) -> Result<Value, Refusal> {
    let range = lines.get("promptLines").and_then(line_pair);
    let Some((first, last)) = range.filter(|_| lines.len() == 1) else {
        return Err(usage(
            at.to_string(),
            "promptLines is a pair [first, last] of 1-based lines",
        ));
    };
    if first == 0 || first > last || last > context.result_lines {
        return Err(Refusal::new(
            "reference-unresolvable",
            at,
            format!(
                "promptLines [{first}, {last}] is outside the amended prompt, which has {} lines",
                context.result_lines
            ),
        ));
    }
    Ok(json!({"promptLines": [first, last]}))
}

fn line_pair(value: &Value) -> Option<(usize, usize)> {
    let pair = value.as_array()?;
    if pair.len() != 2 {
        return None;
    }
    let first = pair[0].as_u64()? as usize;
    let last = pair[1].as_u64()? as usize;
    Some((first, last))
}

fn claim_path(
    context: &ClaimContext,
    cover: &Cover,
    map: &Map<String, Value>,
    at: &str,
) -> Result<String, Refusal> {
    let where_path = format!("{at}.path");
    let Some(Value::String(path)) = map.get("path") else {
        return Err(usage(
            where_path,
            "path is the workspace-relative path of a code file",
        ));
    };
    let refuse = |why: String| {
        Err(Refusal::new(
            "attribution-out-of-cover",
            where_path.clone(),
            why,
        ))
    };
    let segments: Vec<&str> = path.split('/').collect();
    let canonical = !path.starts_with('/')
        && !path.contains('\\')
        && segments
            .iter()
            .all(|segment| !segment.is_empty() && *segment != "." && *segment != "..");
    if !canonical {
        return refuse(format!(
            "{path:?} is not a canonical workspace-relative path"
        ));
    }
    if let Cover::Globs(files) = cover {
        if files.contains_key(path) || gone(context, path)? {
            return Ok(path.clone());
        }
        return refuse(format!(
            "{path:?} is not a text file the module covers; its covers globs are {}",
            context.module.covers.join(", ")
        ));
    }
    let hidden = segments.iter().any(|segment| segment.starts_with('.'));
    let inside = context.cover.is_empty() || path.starts_with(&format!("{}/", context.cover));
    if hidden || !inside || path.ends_with(".napl") {
        return refuse(format!(
            "{path:?} is outside the module's cover, the code files under {:?}",
            if context.cover.is_empty() {
                "."
            } else {
                context.cover
            }
        ));
    }
    let is_file = std::fs::symlink_metadata(context.workspace.join(path))
        .map(|meta| meta.is_file())
        .unwrap_or(false);
    if !is_file {
        return refuse(format!("{path:?} names no file in the module's cover"));
    }
    Ok(path.clone())
}

fn gone(context: &ClaimContext, path: &str) -> Result<bool, Refusal> {
    gone_files(context.workspace, context.module, context.result)
        .map(|gone| gone.contains(path))
        .map_err(|err| Refusal::new("io-error", "attribution", err.detail))
}

fn claim_lines(
    context: &ClaimContext,
    cover: &Cover,
    map: &Map<String, Value>,
    at: &str,
    path: &str,
) -> Result<Value, Refusal> {
    let where_lines = format!("{at}.lines");
    match map.get("lines") {
        Some(Value::String(whole)) if whole == "file" => Ok(Value::String(whole.clone())),
        Some(pair) => {
            let Some((first, last)) = line_pair(pair) else {
                return Err(usage(
                    where_lines,
                    "lines is \"file\" or a pair [first, last] of 1-based lines",
                ));
            };
            let count = match cover {
                Cover::Globs(files) => files.get(path).map_or(0, |bytes| line_count(bytes)),
                _ => std::fs::read(context.workspace.join(path))
                    .map(|bytes| line_count(&bytes))
                    .unwrap_or(0),
            };
            if count == 0 && matches!(cover, Cover::Globs(_)) {
                return Err(Refusal::new(
                    "reference-unresolvable",
                    where_lines,
                    format!("{path} is deleted or empty, so lines [{first}, {last}] is outside it; claim it with \"lines\": \"file\""),
                ));
            }
            if first == 0 || first > last || last > count {
                return Err(Refusal::new(
                    "reference-unresolvable",
                    where_lines,
                    format!("lines [{first}, {last}] is outside {path}, which has {count} lines"),
                ));
            }
            Ok(json!([first, last]))
        }
        None => Err(usage(
            where_lines,
            "lines is \"file\" or a pair [first, last] of 1-based lines",
        )),
    }
}

pub fn line_count(bytes: &[u8]) -> usize {
    let newlines = bytes.iter().filter(|byte| **byte == b'\n').count();
    if bytes.last().is_some_and(|byte| *byte != b'\n') {
        newlines + 1
    } else {
        newlines
    }
}
