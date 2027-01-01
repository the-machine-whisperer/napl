use napl_store::store_hash::{verify_object, ObjectKind};
use napl_store::store_objects::{
    validate_event, validate_module_state, EventPayload, Snapshot, StateRef,
};
use napl_store::store_tree::{validate_tree, EntryKind};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::outcome::{integrity, Result};

pub const MAX_OBJECT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub name: String,
    pub kind: ObjectKind,
    pub envelope: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    Required,
    Attribution,
    Promised,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    pub name: String,
    pub need: Need,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn is_hash(candidate: &str) -> bool {
    candidate.len() == 64
        && candidate
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn syncable(kind: ObjectKind) -> bool {
    matches!(
        kind.as_wire(),
        "snapshot"
            | "tree"
            | "module-state"
            | "event"
            | "transition"
            | "block-index"
            | "target-def"
            | "blob"
            | "proposal"
            | "decision"
            | "provenance"
            | "verdict"
            | "migration"
    )
}

pub fn parse(name: &str, envelope: Vec<u8>) -> Result<Object> {
    let verified = verify_object(name, &envelope)
        .map_err(|error| integrity(format!("object {name}: {error}")))?;
    Ok(Object {
        name: name.to_string(),
        kind: verified.kind,
        envelope,
    })
}

impl Object {
    pub fn payload(&self) -> &[u8] {
        let start = self
            .envelope
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(0, |at| at + 1);
        &self.envelope[start..]
    }

    pub fn value(&self) -> Result<Value> {
        serde_json::from_slice(self.payload())
            .map_err(|error| integrity(format!("object {} is not JSON: {error}", self.name)))
    }
}

fn required(name: &str) -> Edge {
    Edge {
        name: name.to_string(),
        need: Need::Required,
    }
}

fn promised<'a>(value: &'a Value, keys: &'a [&str]) -> impl Iterator<Item = Edge> + 'a {
    hashes(value, keys).map(|edge| Edge {
        need: Need::Promised,
        ..edge
    })
}

fn hashes<'a>(value: &'a Value, keys: &'a [&str]) -> impl Iterator<Item = Edge> + 'a {
    keys.iter()
        .filter_map(|key| value[*key].as_str())
        .filter(|name| is_hash(name))
        .map(required)
}

fn listed<'a>(value: &'a Value, key: &str) -> impl Iterator<Item = &'a str> {
    value[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn malformed(object: &Object, detail: impl std::fmt::Debug) -> crate::outcome::Failure {
    integrity(format!(
        "object {} is not a {} body: {detail:?}",
        object.name,
        object.kind.as_wire()
    ))
}

fn snapshot_edges(object: &Object, value: Value) -> Result<Vec<Edge>> {
    if value.get("states").is_some() {
        let states = value["states"].as_array().cloned().unwrap_or_default();
        return Ok(states
            .iter()
            .flat_map(|state| hashes(state, &["state"]))
            .chain(hashes(&value, &["event"]))
            .chain(listed(&value, "parents").map(required))
            .chain(listed(&value, "migrations").map(required))
            .collect());
    }
    let snapshot: Snapshot =
        serde_json::from_value(value).map_err(|error| malformed(object, error))?;
    Ok(snapshot
        .parents
        .iter()
        .chain(
            snapshot
                .root
                .values()
                .flat_map(|entry| [&entry.module_state, &entry.event_head]),
        )
        .map(|name| required(name))
        .collect())
}

fn module_state_edges(object: &Object, value: Value) -> Result<Vec<Edge>> {
    let attributed = |name: &str| Edge {
        name: name.to_string(),
        need: Need::Attribution,
    };
    if value.get("outputTree").is_some() {
        return Ok(hashes(&value, &["outputTree", "prompt"])
            .chain(promised(&value, &["surfaceHash"]))
            .chain(
                ["record", "promptHash"]
                    .iter()
                    .filter_map(|key| value["attribution"][*key].as_str())
                    .filter(|name| is_hash(name))
                    .map(attributed),
            )
            .collect());
    }
    let state = validate_module_state(value).map_err(|error| malformed(object, error))?;
    let mut edges = vec![required(&state.prompt_blob), required(&state.block_index)];
    edges.extend(
        [&state.mapl, &state.ir]
            .into_iter()
            .flatten()
            .map(|name| required(name)),
    );
    for artifacts in state.targets.values() {
        edges.push(required(&artifacts.generated_tree));
        edges.extend(artifacts.attribution.iter().map(|name| attributed(name)));
    }
    Ok(edges)
}

fn event_payload_hashes(payload: &EventPayload) -> Vec<&String> {
    match payload {
        EventPayload::Gen(fields) => vec![&fields.task_bundle],
        EventPayload::Reword(fields) => vec![&fields.bundle],
        EventPayload::Reconcile(fields) => vec![&fields.amendment_bundle],
        EventPayload::Derivation(fields) => fields.diagnostic.iter().collect(),
        EventPayload::Legacy(fields) => vec![&fields.original_line],
        EventPayload::Move(_) | EventPayload::Audit(_) | EventPayload::Revert(_) => Vec::new(),
    }
}

fn event_edges(object: &Object, value: Value) -> Result<Vec<Edge>> {
    if value.get("content").is_some() {
        return Ok(hashes(&value, &["content"])
            .chain(listed(&value, "parents").map(required))
            .collect());
    }
    let event = validate_event(value).map_err(|error| malformed(object, error))?;
    let states = [&event.state_before, &event.state_after]
        .into_iter()
        .flatten();
    Ok(event
        .parents
        .iter()
        .chain(states.filter_map(|state| match state {
            StateRef::State(name) => Some(name),
            StateRef::Unknown => None,
        }))
        .chain(event_payload_hashes(&event.payload))
        .map(|name| required(name))
        .collect())
}

fn tree_edges(object: &Object, value: Value) -> Result<Vec<Edge>> {
    let tree = validate_tree(value).map_err(|error| malformed(object, error))?;
    Ok(tree
        .entries
        .iter()
        .map(|entry| Edge {
            name: entry.hash.clone(),
            need: if entry.kind == EntryKind::File {
                Need::Promised
            } else {
                Need::Required
            },
        })
        .collect())
}

fn transition_edges(value: &Value) -> Vec<Edge> {
    hashes(value, &["newState", "prompt"])
        .chain(promised(value, &["surface", "receipt"]))
        .collect()
}

fn proposal_required(value: &Value) -> Vec<Edge> {
    hashes(value, &["base", "basePrompt", "resultPrompt"]).collect()
}

pub fn walked_by_server(object: &Object) -> Result<Vec<String>> {
    let (found, record) = match object.kind {
        ObjectKind::Proposal => (proposal_required(&object.value()?), None),
        ObjectKind::ModuleState => (edges(object)?, Some(object.value()?)),
        _ => (edges(object)?, None),
    };
    Ok(found
        .into_iter()
        .filter(|edge| edge.need == Need::Required)
        .chain(
            record
                .iter()
                .flat_map(|value| hashes(&value["attribution"], &["record"])),
        )
        .map(|edge| edge.name)
        .collect())
}

pub fn edges(object: &Object) -> Result<Vec<Edge>> {
    match object.kind {
        ObjectKind::Snapshot => snapshot_edges(object, object.value()?),
        ObjectKind::ModuleState => module_state_edges(object, object.value()?),
        ObjectKind::Event => event_edges(object, object.value()?),
        ObjectKind::Tree => tree_edges(object, object.value()?),
        ObjectKind::Transition => Ok(transition_edges(&object.value()?)),
        _ => Ok(Vec::new()),
    }
}
