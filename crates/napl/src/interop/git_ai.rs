use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Map, Value};

use super::{bounded, import_dir, rejected, store_record};
use crate::error::Result;

const SCHEMA: &str = "authorship/3.0.0";
const DIVIDER: &str = "---";

pub fn import(workspace: &Path, commit: &str, note: &str) -> Result<Value> {
    if !(4..=64).contains(&commit.len()) || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(rejected(format!(
            "--commit {commit:?} is not a commit hash"
        )));
    }
    let record = parse(commit, note)?;
    let path = store_record(
        &import_dir(workspace, "git-ai")?,
        &commit.to_ascii_lowercase(),
        &record,
    )?;
    let hints = record["hints"].as_array().map_or(0, Vec::len);
    let refs = record["refs"].as_array().map_or(0, Vec::len);
    Ok(json!({
        "commit": commit,
        "hints": hints,
        "outcome": "success",
        "refs": refs,
        "source": "git-ai",
        "stored": path.display().to_string(),
    }))
}

fn parse(commit: &str, note: &str) -> Result<Value> {
    let lines: Vec<&str> = note.lines().collect();
    let divider = lines
        .iter()
        .position(|line| *line == DIVIDER)
        .ok_or_else(|| {
            rejected("the note has no `---` divider, so it is not a git-ai authorship log")
        })?;
    let metadata: Value = serde_json::from_str(&lines[divider + 1..].join("\n"))
        .map_err(|err| rejected(format!("the note's metadata section is not JSON: {err}")))?;
    if metadata["schema_version"].as_str() != Some(SCHEMA) {
        return Err(rejected(format!(
            "the note's schema_version is not {SCHEMA}"
        )));
    }
    let mut path: Option<String> = None;
    let mut hints: Vec<Value> = Vec::new();
    let mut refs: BTreeMap<String, Value> = BTreeMap::new();
    for line in &lines[..divider] {
        if line.trim().is_empty() {
            continue;
        }
        let Some(entry) = line.strip_prefix("  ") else {
            path = Some(checked_path(line)?);
            continue;
        };
        let path = path
            .as_ref()
            .ok_or_else(|| rejected("an attestation entry precedes every file path"))?;
        let (key, ranges) = entry
            .split_once(' ')
            .ok_or_else(|| rejected(format!("attestation entry {entry:?} has no line range")))?;
        if key.len() > 64
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b':')
        {
            return Err(rejected(format!(
                "attestation key {key:?} is not a git-ai key"
            )));
        }
        let (kind, reference) = resolve(&metadata, key);
        let mut hint =
            json!({"key": key, "kind": kind, "lines": parse_ranges(ranges)?, "path": path});
        if let Some(reference) = reference {
            hint["sessionId"] = reference["sessionId"].clone();
            hint["model"] = reference["model"].clone();
            hint["tool"] = reference["tool"].clone();
            let id = key.split("::").next().unwrap_or(key).to_string();
            refs.entry(id).or_insert(reference);
        }
        hints.push(hint);
    }
    Ok(json!({
        "v": 1,
        "source": "git-ai",
        "schemaVersion": SCHEMA,
        "commit": commit,
        "baseCommit": bounded(&metadata["base_commit_sha"]),
        "hints": hints,
        "refs": refs.into_values().collect::<Vec<Value>>(),
    }))
}

fn checked_path(line: &str) -> Result<String> {
    let path = line
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(line);
    if path.is_empty()
        || path.starts_with('/')
        || path.starts_with(' ')
        || path.split('/').any(|part| part == "..")
    {
        return Err(rejected(format!(
            "attested path {path:?} is not a repository-relative path"
        )));
    }
    Ok(path.to_string())
}

fn parse_ranges(text: &str) -> Result<Vec<Value>> {
    let bad = || rejected(format!("line range {text:?} is malformed"));
    text.split(',')
        .map(|part| {
            let (start, end) = part.split_once('-').unwrap_or((part, part));
            let start: u32 = start.parse().map_err(|_| bad())?;
            let end: u32 = end.parse().map_err(|_| bad())?;
            (start >= 1 && end >= start)
                .then(|| json!([start, end]))
                .ok_or_else(bad)
        })
        .collect()
}

fn resolve(metadata: &Value, key: &str) -> (&'static str, Option<Value>) {
    if key.starts_with("h_") {
        return ("human", None);
    }
    let (table, id) = match key.split_once("::") {
        Some((session, _)) => ("sessions", session),
        None => ("prompts", key),
    };
    let Some(record) = metadata[table].get(id) else {
        return ("unknown", None);
    };
    let mut reference = Map::new();
    reference.insert("key".into(), json!(id));
    reference.insert("tool".into(), bounded(&record["agent_id"]["tool"]));
    reference.insert("sessionId".into(), bounded(&record["agent_id"]["id"]));
    reference.insert("model".into(), bounded(&record["agent_id"]["model"]));
    reference.insert("messagesUrl".into(), bounded(&record["messages_url"]));
    ("ai", Some(Value::Object(reference)))
}
