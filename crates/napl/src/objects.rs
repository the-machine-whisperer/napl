//! The compiler's semantic object model: module state, transitions, events,
//! snapshots.
//!
//! These shapes ride the object kinds `napl-store` already frames and names; the
//! store owns the envelope and the hash, this module owns the payload. They are
//! not `napl_store::store_objects`' records: those model the gen-era journal,
//! where a module state is keyed by a prompt blob and a block index and an event
//! carries an ordinal, a timestamp, and an engine. The deterministic compiler has
//! none of those — no clock, no engine, and no ordinal in any identity — so it
//! records its own payloads rather than fabricating fields to satisfy a shape it
//! does not mean.
//!
//! Every identifier here is a content hash. Events carry their parents, so
//! history is a causal graph rather than a numbered list; a display ordinal may
//! be computed when printing, but it never enters an identity.

use std::collections::{BTreeMap, BTreeSet};

use napl_store::store_hash::ObjectKind;
use serde_json::{json, Value};

use crate::canon::json_hash;
use crate::error::{error, OutcomeCode, Result};
use crate::store_view::{get_json, ObjectSource};
use crate::surface::empty_surface_hash;

/// The attribution a committed module state carries: the content identity of
/// its record, the prompt body hash it was proven against, and whether it was
/// installed unproven through the escape hatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributionState {
    pub record: String,
    pub prompt_hash: String,
    pub stale: bool,
}

/// The committed owned-output state of one module under one target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleState {
    pub module: String,
    pub target: String,
    pub input_key: Option<String>,
    pub slice_hash: Option<String>,
    pub surface_hash: String,
    pub output_tree: String,
    /// The module's attribution, present once one has ridden a commit. Absent
    /// states serialize without the key, so a state that predates attribution
    /// keeps its identity byte for byte.
    pub attribution: Option<AttributionState>,
    /// The module's prompt object: the blob of its WHOLE prompt file, frontmatter
    /// and docs fences included. The attribution's `promptHash` names the semantic
    /// body, the bytes every identity derivation consumes; this names the bytes an
    /// author wrote and a renderer displays, and it is the baseline a docs record
    /// proves itself against, which is why it is the whole file and not the body
    /// alone. A docs-only edit moves this and nothing else. Absent states
    /// serialize without the key, so a state recorded before the prompt object
    /// existed keeps its identity byte for byte.
    pub prompt: Option<String>,
    /// Where that prompt file stood when the state landed, workspace-relative,
    /// for every kind of module. A reader without the working tree places the
    /// prompt by it. Absent states serialize without the key, so a state recorded
    /// before the path was keeps its identity byte for byte.
    pub prompt_path: Option<String>,
}

/// The canonical JSON body of a module-state object.
///
/// The attribution key is emitted only when present: an absent attribution
/// leaves the body exactly as it was before attribution existed, so every state
/// committed under the old shape keeps its recorded identity.
pub fn module_state_json(state: &ModuleState) -> Value {
    let mut body = serde_json::Map::new();
    body.insert(
        "contractVersion".into(),
        json!(crate::version::CONTRACT_VERSION),
    );
    body.insert("inputKey".into(), json!(state.input_key));
    body.insert("module".into(), json!(state.module));
    body.insert("outputTree".into(), json!(state.output_tree));
    body.insert("sliceHash".into(), json!(state.slice_hash));
    body.insert("surfaceHash".into(), json!(state.surface_hash));
    body.insert("target".into(), json!(state.target));
    if let Some(prompt) = &state.prompt {
        body.insert("prompt".into(), json!(prompt));
    }
    if let Some(path) = &state.prompt_path {
        body.insert("promptPath".into(), json!(path));
    }
    if let Some(attribution) = &state.attribution {
        body.insert(
            "attribution".into(),
            json!({
                "promptHash": attribution.prompt_hash,
                "record": attribution.record,
                "stale": attribution.stale,
            }),
        );
    }
    Value::Object(body)
}

/// The `baseStateKey` of a module: the identity of its committed output state.
pub fn module_state_hash(state: &ModuleState) -> String {
    json_hash(ObjectKind::ModuleState, &module_state_json(state))
}

/// The state a module has before anything has been committed for it.
pub fn empty_module_state(module: &str, target: &str, empty_tree: &str) -> ModuleState {
    ModuleState {
        module: module.to_string(),
        target: target.to_string(),
        input_key: None,
        slice_hash: None,
        surface_hash: empty_surface_hash(module, target),
        output_tree: empty_tree.to_string(),
        attribution: None,
        prompt: None,
        prompt_path: None,
    }
}

/// Read a module-state object back out of the store.
pub fn read_module_state(source: &dyn ObjectSource, hash: &str) -> Result<ModuleState> {
    let value = get_json(source, hash, ObjectKind::ModuleState)?;
    let field = |name: &str| -> Result<String> {
        value[name].as_str().map(str::to_string).ok_or_else(|| {
            error(
                OutcomeCode::StoreIntegrity,
                format!("module-state {hash} has no {name}"),
            )
        })
    };
    let attribution = value.get("attribution").and_then(|record| {
        Some(AttributionState {
            record: record["record"].as_str()?.to_string(),
            prompt_hash: record["promptHash"].as_str()?.to_string(),
            stale: record["stale"].as_bool().unwrap_or(false),
        })
    });
    Ok(ModuleState {
        module: field("module")?,
        target: field("target")?,
        input_key: value["inputKey"].as_str().map(str::to_string),
        slice_hash: value["sliceHash"].as_str().map(str::to_string),
        surface_hash: field("surfaceHash")?,
        output_tree: field("outputTree")?,
        attribution,
        prompt: value["prompt"].as_str().map(str::to_string),
        prompt_path: value["promptPath"].as_str().map(str::to_string),
    })
}

/// The three-part footprint of an operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Footprint {
    /// Content identities consumed.
    pub read_set: Vec<String>,
    /// Owned records changed; the only conflict-bearing part.
    pub write_set: Vec<String>,
    /// Derived projections, recomputed from the merged head and never carried.
    pub derived_projections: Vec<String>,
    /// Physical install paths.
    pub install_paths: Vec<String>,
}

/// The semantic write key for a module's committed state.
pub fn state_write_key(target: &str, module: &str) -> String {
    format!("module-state:{target}/{}", crate::paths::encode_name(module))
}

/// The semantic write key claiming physical ownership of an install root.
pub fn ownership_write_key(root: &str) -> String {
    format!("owned:{root}")
}

/// A derived transition, ready to be recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transition {
    pub module: String,
    pub target: String,
    pub input_key: String,
    pub base_state_key: String,
    pub new_state: String,
    /// The receipt's *semantic* identity: the receipt with its reported block
    /// stripped, so telemetry can never move a transition's identity. A docs-only
    /// transition installs no candidate and therefore drafts no receipt, and
    /// leaves this empty rather than naming an object that does not exist.
    pub receipt: String,
    pub surface: String,
    pub footprint: Footprint,
    /// What kind of transition this is, when it is not the ordinary install of a
    /// candidate. `docs-only` is the one spelling: prose moved inside the
    /// module's docs fences and nothing derived moved with it. An ordinary
    /// transition carries no kind and serializes exactly as it always did.
    pub kind: Option<String>,
    /// The prompt object this transition re-pointed the module at, present on a
    /// docs-only transition and absent otherwise.
    pub prompt: Option<String>,
}

/// The transition kind a docs record installs: prose moved, nothing else did.
pub const DOCS_ONLY: &str = "docs-only";

/// The canonical JSON body of a transition object.
///
/// `kind` and `prompt` are emitted only when present, and `receipt` only when a
/// receipt exists, so every transition recorded before docs records existed keeps
/// its identity byte for byte.
pub fn transition_json(transition: &Transition) -> Value {
    let mut body = serde_json::Map::new();
    body.insert("baseStateKey".into(), json!(transition.base_state_key));
    body.insert(
        "contractVersion".into(),
        json!(crate::version::CONTRACT_VERSION),
    );
    body.insert(
        "derivedProjections".into(),
        json!(transition.footprint.derived_projections),
    );
    body.insert("inputKey".into(), json!(transition.input_key));
    body.insert(
        "installPaths".into(),
        json!(transition.footprint.install_paths),
    );
    if let Some(kind) = &transition.kind {
        body.insert("kind".into(), json!(kind));
    }
    body.insert("module".into(), json!(transition.module));
    body.insert("newState".into(), json!(transition.new_state));
    if let Some(prompt) = &transition.prompt {
        body.insert("prompt".into(), json!(prompt));
    }
    body.insert("readSet".into(), json!(transition.footprint.read_set));
    if !transition.receipt.is_empty() {
        body.insert("receipt".into(), json!(transition.receipt));
    }
    body.insert("surface".into(), json!(transition.surface));
    body.insert("target".into(), json!(transition.target));
    body.insert("writeSet".into(), json!(transition.footprint.write_set));
    Value::Object(body)
}

/// The content identity of a transition.
pub fn transition_hash(transition: &Transition) -> String {
    json_hash(ObjectKind::Transition, &transition_json(transition))
}

/// The canonical JSON body of an event: content plus sorted parents.
pub fn event_json(content: &str, parents: &[String]) -> Value {
    let mut sorted: Vec<String> = parents.to_vec();
    sorted.sort();
    sorted.dedup();
    json!({ "content": content, "parents": sorted })
}

/// Event identity: the hash of the content hash and its sorted parent hashes.
pub fn event_hash(content: &str, parents: &[String]) -> String {
    json_hash(ObjectKind::Event, &event_json(content, parents))
}

/// Where a snapshot stands in the history: the snapshots it follows, and the
/// migrations its branch has been through.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Lineage {
    pub parents: Vec<String>,
    pub migrations: Vec<String>,
}

/// The lineage of a snapshot written over `parents`, none, one or two of them.
pub fn lineage_over(source: &dyn ObjectSource, parents: &[&str]) -> Result<Lineage> {
    let mut migrations: BTreeSet<String> = BTreeSet::new();
    for parent in parents {
        migrations.extend(snapshot_migrations(source, parent)?);
    }
    let named: BTreeSet<&str> = parents.iter().copied().collect();
    Ok(Lineage {
        parents: named.into_iter().map(str::to_string).collect(),
        migrations: migrations.into_iter().collect(),
    })
}

/// The migration records a snapshot carries, none for one from before contract 5.
pub fn snapshot_migrations(source: &dyn ObjectSource, snapshot: &str) -> Result<Vec<String>> {
    Ok(get_json(source, snapshot, ObjectKind::Snapshot)?["migrations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_string))
        .collect())
}

/// The canonical JSON body of a snapshot: the event that produced it, every
/// module state it names, and its lineage.
pub fn snapshot_json(
    event: &str,
    states: &BTreeMap<(String, String), String>,
    lineage: &Lineage,
) -> Value {
    let encoded: Vec<Value> = states
        .iter()
        .map(|((target, module), state)| json!({ "module": module, "state": state, "target": target }))
        .collect();
    let mut body = json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "event": event,
        "parents": lineage.parents,
        "states": encoded,
    });
    if !lineage.migrations.is_empty() {
        body["migrations"] = json!(lineage.migrations);
    }
    body
}

/// The content identity of a snapshot.
pub fn snapshot_hash(
    event: &str,
    states: &BTreeMap<(String, String), String>,
    lineage: &Lineage,
) -> String {
    json_hash(ObjectKind::Snapshot, &snapshot_json(event, states, lineage))
}

/// Read a snapshot's state table, keyed by `(target, module)`.
pub fn snapshot_states(
    source: &dyn ObjectSource,
    snapshot: &str,
) -> Result<BTreeMap<(String, String), String>> {
    let value = get_json(source, snapshot, ObjectKind::Snapshot)?;
    let entries = value["states"].as_array().ok_or_else(|| {
        error(
            OutcomeCode::StoreIntegrity,
            format!("snapshot {snapshot} has no states"),
        )
    })?;
    let mut out = BTreeMap::new();
    for entry in entries {
        let module = entry["module"].as_str().unwrap_or_default().to_string();
        let target = entry["target"].as_str().unwrap_or_default().to_string();
        let state = entry["state"].as_str().unwrap_or_default().to_string();
        if module.is_empty() || target.is_empty() || state.is_empty() {
            return Err(error(
                OutcomeCode::StoreIntegrity,
                format!("snapshot {snapshot} has a malformed state entry"),
            ));
        }
        out.insert((target, module), state);
    }
    Ok(out)
}

/// The event a snapshot was produced by.
pub fn snapshot_event(source: &dyn ObjectSource, snapshot: &str) -> Result<String> {
    get_json(source, snapshot, ObjectKind::Snapshot)?["event"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| {
            error(
                OutcomeCode::StoreIntegrity,
                format!("snapshot {snapshot} has no event"),
            )
        })
}

/// The committed member set of a target, in canonical order.
pub fn snapshot_members(
    states: &BTreeMap<(String, String), String>,
    target: &str,
) -> Vec<String> {
    let mut members: Vec<String> = states
        .keys()
        .filter(|(t, _)| t == target)
        .map(|(_, module)| module.clone())
        .collect();
    members.sort();
    members.dedup();
    members
}

/// Walk the causal event graph backwards from `event`, stopping at `until`.
///
/// Returns the visited events sorted by hash: causal order is a partial order,
/// so any total order used for presentation is chosen, never stored.
pub fn walk_events(
    source: &dyn ObjectSource,
    event: &str,
    until: Option<&str>,
) -> Result<Vec<String>> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue: Vec<String> = vec![event.to_string()];
    while let Some(current) = queue.pop() {
        if Some(current.as_str()) == until || !seen.insert(current.clone()) {
            continue;
        }
        let value = get_json(source, &current, ObjectKind::Event)?;
        if let Some(parents) = value["parents"].as_array() {
            for parent in parents.iter().filter_map(Value::as_str) {
                queue.push(parent.to_string());
            }
        }
    }
    Ok(seen.into_iter().collect())
}

/// The transition an event points at.
pub fn event_transition(source: &dyn ObjectSource, event: &str) -> Result<String> {
    get_json(source, event, ObjectKind::Event)?["content"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| {
            error(
                OutcomeCode::StoreIntegrity,
                format!("event {event} has no content"),
            )
        })
}

/// The write set recorded by a transition.
pub fn transition_write_set(
    source: &dyn ObjectSource,
    transition: &str,
) -> Result<BTreeSet<String>> {
    let value = get_json(source, transition, ObjectKind::Transition)?;
    let entries = value["writeSet"].as_array().ok_or_else(|| {
        error(
            OutcomeCode::StoreIntegrity,
            format!("transition {transition} has no writeSet"),
        )
    })?;
    Ok(entries
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect())
}
