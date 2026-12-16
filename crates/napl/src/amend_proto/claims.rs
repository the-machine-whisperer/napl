use std::path::Path;

use serde_json::{json, Map, Value};

use super::ops::resolve_sentence;
use super::outline::Outline;
use super::refusal::{usage, Refusal};

pub struct ClaimContext<'a> {
    pub workspace: &'a Path,
    pub cover: &'a str,
    pub outline: &'a Outline,
    pub removed: &'a [String],
    pub result_lines: usize,
}

const CLAIM_KEYS: [&str; 4] = ["sentence", "path", "lines", "direction"];

pub fn validate_claims(context: &ClaimContext, value: &Value) -> Result<Vec<Value>, Refusal> {
    let Some(items) = value.as_array() else {
        return Err(usage("attribution", "attribution is an array of claims"));
    };
    items
        .iter()
        .enumerate()
        .map(|(index, item)| validate_claim(context, index, item))
        .collect()
}

fn validate_claim(context: &ClaimContext, index: usize, item: &Value) -> Result<Value, Refusal> {
    let at = format!("attribution[{index}]");
    let Some(map) = item.as_object() else {
        return Err(usage(at, "each claim is an object with sentence, path and lines"));
    };
    if let Some(extra) = map.keys().find(|key| !CLAIM_KEYS.contains(&key.as_str())) {
        return Err(usage(format!("{at}.{extra}"), "a claim takes only sentence, path, lines and direction"));
    }
    check_direction(map, &at)?;
    let sentence = claim_sentence(context, map, &at)?;
    let path = claim_path(context, map, &at)?;
    let lines = claim_lines(context, map, &at, &path)?;
    Ok(json!({"direction": "prompt_to_code", "lines": lines, "path": path, "sentence": sentence}))
}

fn check_direction(map: &Map<String, Value>, at: &str) -> Result<(), Refusal> {
    match map.get("direction") {
        None => Ok(()),
        Some(Value::String(direction)) if direction == "prompt_to_code" => Ok(()),
        Some(_) => Err(usage(format!("{at}.direction"), "direction is prompt_to_code")),
    }
}

fn claim_sentence(context: &ClaimContext, map: &Map<String, Value>, at: &str) -> Result<Value, Refusal> {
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

fn prompt_lines(context: &ClaimContext, lines: &Map<String, Value>, at: &str) -> Result<Value, Refusal> {
    let range = lines.get("promptLines").and_then(line_pair);
    let Some((first, last)) = range.filter(|_| lines.len() == 1) else {
        return Err(usage(at.to_string(), "promptLines is a pair [first, last] of 1-based lines"));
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

fn claim_path(context: &ClaimContext, map: &Map<String, Value>, at: &str) -> Result<String, Refusal> {
    let where_path = format!("{at}.path");
    let Some(Value::String(path)) = map.get("path") else {
        return Err(usage(where_path, "path is the workspace-relative path of a code file"));
    };
    let refuse = |why: String| Err(Refusal::new("attribution-out-of-cover", where_path.clone(), why));
    let segments: Vec<&str> = path.split('/').collect();
    let canonical = !path.starts_with('/')
        && !path.contains('\\')
        && segments.iter().all(|segment| !segment.is_empty() && *segment != "." && *segment != "..");
    if !canonical {
        return refuse(format!("{path:?} is not a canonical workspace-relative path"));
    }
    let hidden = segments.iter().any(|segment| segment.starts_with('.'));
    let inside = context.cover.is_empty() || path.starts_with(&format!("{}/", context.cover));
    if hidden || !inside || path.ends_with(".napl") {
        return refuse(format!(
            "{path:?} is outside the module's cover, the code files under {:?}",
            if context.cover.is_empty() { "." } else { context.cover }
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

fn claim_lines(context: &ClaimContext, map: &Map<String, Value>, at: &str, path: &str) -> Result<Value, Refusal> {
    let where_lines = format!("{at}.lines");
    match map.get("lines") {
        Some(Value::String(whole)) if whole == "file" => Ok(Value::String(whole.clone())),
        Some(pair) => {
            let Some((first, last)) = line_pair(pair) else {
                return Err(usage(where_lines, "lines is \"file\" or a pair [first, last] of 1-based lines"));
            };
            let count = std::fs::read(context.workspace.join(path))
                .map(|bytes| line_count(&bytes))
                .unwrap_or(0);
            if first == 0 || first > last || last > count {
                return Err(Refusal::new(
                    "reference-unresolvable",
                    where_lines,
                    format!("lines [{first}, {last}] is outside {path}, which has {count} lines"),
                ));
            }
            Ok(json!([first, last]))
        }
        None => Err(usage(where_lines, "lines is \"file\" or a pair [first, last] of 1-based lines")),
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
