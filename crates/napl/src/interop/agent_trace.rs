use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use napl_store::hash::content_hash;
use napl_store::store_hash::ObjectKind;
use serde_json::{json, Value};

use super::{bounded, import_dir, rejected, store_record};
use crate::attribution::Entry;
use crate::disk::{self, Store};
use crate::error::{error, OutcomeCode, Result};
use crate::objects::{event_transition, read_module_state, ModuleState};
use crate::porcelain::causal_order;
use crate::store_view::{flatten_tree, get_blob, get_json, has_object};

const VERSION: &str = "0.1.0";
const UNKNOWN_TIME: &str = "1970-01-01T00:00:00Z";

pub fn import(workspace: &Path, text: &str) -> Result<Value> {
    let records = parse_stream(text)?;
    let dir = import_dir(workspace, "agent-trace")?;
    let mut stored: Vec<String> = Vec::with_capacity(records.len());
    for record in &records {
        let id = record["id"].as_str().unwrap_or_default();
        let path = store_record(&dir, &content_hash(id)[..32], record)?;
        stored.push(path.display().to_string());
    }
    Ok(json!({
        "outcome": "success",
        "records": stored.len(),
        "source": "agent-trace",
        "stored": stored,
    }))
}

fn parse_stream(text: &str) -> Result<Vec<Value>> {
    let mut records = Vec::new();
    for value in serde_json::Deserializer::from_str(text).into_iter::<Value>() {
        match value.map_err(|err| rejected(format!("the input is not Agent Trace JSON: {err}")))? {
            Value::Array(items) => records.extend(items),
            item => records.push(item),
        }
    }
    if records.is_empty() {
        return Err(rejected("the input holds no Agent Trace record"));
    }
    records.iter().map(reference_record).collect()
}

fn required<'a>(value: &'a Value, field: &str) -> Result<&'a str> {
    value[field]
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| rejected(format!("an Agent Trace record lacks the string {field:?}")))
}

fn items<'a>(value: &'a Value, field: &str) -> Result<&'a Vec<Value>> {
    value[field]
        .as_array()
        .ok_or_else(|| rejected(format!("an Agent Trace record lacks the array {field:?}")))
}

fn reference_record(record: &Value) -> Result<Value> {
    let version = required(record, "version")?;
    if version != "0.1" && !version.starts_with("0.1.") {
        return Err(rejected(format!(
            "Agent Trace version {version:?} is not 0.1.x"
        )));
    }
    let mut hints = Vec::new();
    let mut refs = Vec::new();
    for file in items(record, "files")? {
        let path = required(file, "path")?;
        for conversation in items(file, "conversations")? {
            let url = bounded(&conversation["url"]);
            let related: Vec<Value> = conversation["related"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|link| json!({"type": bounded(&link["type"]), "url": bounded(&link["url"])}))
                .collect();
            if !url.is_null() || !related.is_empty() {
                refs.push(json!({"related": related, "url": url}));
            }
            for range in items(conversation, "ranges")? {
                let start = range["start_line"].as_u64().filter(|line| *line >= 1);
                let end = range["end_line"].as_u64();
                let (Some(start), Some(end)) = (start, end.filter(|end| Some(*end) >= start))
                else {
                    return Err(rejected(format!("a line range of {path:?} is malformed")));
                };
                let contributor = match &range["contributor"] {
                    Value::Null => &conversation["contributor"],
                    own => own,
                };
                hints.push(json!({
                    "contentHash": bounded(&range["content_hash"]),
                    "kind": bounded(&contributor["type"]),
                    "lines": [[start, end]],
                    "model": bounded(&contributor["model_id"]),
                    "path": path,
                    "url": url,
                }));
            }
        }
    }
    Ok(json!({
        "v": 1,
        "source": "agent-trace",
        "version": version,
        "id": required(record, "id")?,
        "timestamp": required(record, "timestamp")?,
        "vcs": {"type": bounded(&record["vcs"]["type"]), "revision": bounded(&record["vcs"]["revision"])},
        "tool": {"name": bounded(&record["tool"]["name"]), "version": bounded(&record["tool"]["version"])},
        "hints": hints,
        "refs": refs,
    }))
}

pub fn export(workspace: &Path, since: Option<&str>) -> Result<Vec<Value>> {
    let store = disk::open(workspace);
    let mut transitions: Vec<String> = Vec::new();
    if let Some(head) = crate::store_view::ObjectSource::head(&store)? {
        for event in causal_order(&store, &head)? {
            transitions.push(event_transition(&store, &event)?);
        }
    }
    let skip = match since {
        None => 0,
        Some(since) => {
            1 + transitions
                .iter()
                .position(|id| id == since)
                .ok_or_else(|| {
                    error(
                        OutcomeCode::ReferenceUnresolvable,
                        format!("--since {since:?} names no landed transition"),
                    )
                })?
        }
    };
    let mut records = Vec::new();
    for id in transitions.iter().skip(skip) {
        records.extend(transition_record(&store, id)?);
    }
    Ok(records)
}

fn files_of(store: &Store, state: &ModuleState) -> Result<BTreeMap<String, (String, u32)>> {
    flatten_tree(store, &state.output_tree)
}

fn transition_record(store: &Store, id: &str) -> Result<Option<Value>> {
    let transition = get_json(store, id, ObjectKind::Transition)?;
    let Some(new_state) = transition["newState"].as_str() else {
        return Ok(None);
    };
    let state = read_module_state(store, new_state)?;
    let Some(attribution) = &state.attribution else {
        return Ok(None);
    };
    let record = crate::attribution::parse(&String::from_utf8_lossy(&get_blob(
        store,
        &attribution.record,
    )?));
    let Some(record) = record else {
        return Ok(None);
    };
    let before = match transition["baseStateKey"].as_str() {
        Some(base) if has_object(store, base) => files_of(store, &read_module_state(store, base)?)?,
        _ => BTreeMap::new(),
    };
    let mut files = Vec::new();
    let mut times: BTreeSet<&str> = BTreeSet::new();
    for (path, (blob, _)) in files_of(store, &state)? {
        if before.get(&path).is_some_and(|(old, _)| *old == blob) {
            continue;
        }
        let entries: Vec<&Entry> = record
            .entries
            .iter()
            .filter(|entry| entry.file.as_deref() == Some(path.as_str()))
            .collect();
        let line_count = String::from_utf8_lossy(&get_blob(store, &blob)?)
            .lines()
            .count() as u32;
        let mut by_model: BTreeMap<Option<&str>, BTreeSet<(u32, u32)>> = BTreeMap::new();
        for entry in entries {
            let range = if entry.whole_file {
                (1, line_count)
            } else {
                (entry.line_start, entry.line_end)
            };
            if range.0 >= 1 && range.1 >= range.0 {
                by_model
                    .entry(entry.provenance.model.as_deref())
                    .or_default()
                    .insert(range);
                times.extend(
                    entry
                        .provenance
                        .timestamp
                        .as_deref()
                        .filter(|time| is_rfc3339(time)),
                );
            }
        }
        if by_model.is_empty() {
            continue;
        }
        let conversations: Vec<Value> = by_model
            .into_iter()
            .map(|(model, ranges)| {
                let contributor = model.map_or_else(
                    || json!({"type": "unknown"}),
                    |model| json!({"type": "ai", "model_id": model}),
                );
                json!({
                    "contributor": contributor,
                    "ranges": ranges
                        .into_iter()
                        .map(|(start, end)| json!({"start_line": start, "end_line": end}))
                        .collect::<Vec<Value>>(),
                    "related": [{"type": "napl-transition", "url": format!("napl:transition/{id}")}],
                })
            })
            .collect();
        files.push(json!({"path": path, "conversations": conversations}));
    }
    if files.is_empty() {
        return Ok(None);
    }
    let time = times.last().copied();
    Ok(Some(json!({
        "version": VERSION,
        "id": uuid_of(id),
        "timestamp": time.unwrap_or(UNKNOWN_TIME),
        "tool": {"name": "napl", "version": env!("CARGO_PKG_VERSION")},
        "files": files,
        "metadata": {"dev.napl": {
            "module": transition["module"],
            "target": transition["target"],
            "timestampSource": if time.is_some() { "reference" } else { "unavailable" },
            "transition": id,
        }},
    })))
}

fn is_rfc3339(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 20
        && [4, 7].iter().all(|at| bytes[*at] == b'-')
        && bytes[10] == b'T'
        && [13, 16].iter().all(|at| bytes[*at] == b':')
}

fn uuid_of(hash: &str) -> String {
    let hex: String = content_hash(hash)
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(32)
        .collect();
    format!(
        "{}-{}-8{}-8{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        &hex[17..20],
        &hex[20..32]
    )
}
