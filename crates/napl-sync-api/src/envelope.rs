use crate::wire::{
    decision_invalid, envelope_invalid, is_hash, kind_not_syncable, resource_limit, too_many_edges,
    SyncError, MAX_EDGES, MAX_OBJECT_BYTES,
};
use napl_store::store_hash::{verify_object, ObjectKind};
use napl_store::store_objects::{
    validate_event, validate_module_state, EventPayload, ModuleState, Snapshot, StateRef,
};
use napl_store::store_tree::{validate_tree, EntryKind};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const ROLE_PARENT: &str = "parent";
pub const ROLE_ROOT: &str = "root";
pub const ROLE_BASE: &str = "base";
pub const ROLE_EVENT_PARENT: &str = "event-parent";
pub const ROLE_STATE: &str = "state";
pub const ROLE_CONTENT: &str = "content";
pub const ROLE_EVENT: &str = "event";
pub const ROLE_CODE: &str = "code";
pub const ROLE_PROMPT: &str = "prompt";
pub const ROLE_LANDING: &str = "landing";
pub const ROLE_PROPOSAL: &str = "proposal";
pub const ROLE_DECISION: &str = "decision";

const REFUSED_TOKENS: [&str; 5] = [
    "line-map",
    "claim-lines",
    "verdict-detail",
    "surface",
    "receipt",
];
const SYNCABLE_TOKENS: [&str; 13] = [
    "snapshot",
    "tree",
    "module-state",
    "event",
    "transition",
    "block-index",
    "target-def",
    "blob",
    "proposal",
    "decision",
    "provenance",
    "verdict",
    "migration",
];
const DECISION_SUBJECTS: [&str; 5] = ["proposal", "verdict", "conflict", "question", "policy"];
const DECISION_OUTCOMES: [&str; 8] = [
    "approved",
    "rejected",
    "edited",
    "update-spec",
    "update-code",
    "accept-divergence",
    "resolved",
    "answered",
];
const DECISION_SURFACES: [&str; 6] = [
    "tty",
    "elicitation",
    "ide",
    "pr-review",
    "auto-policy",
    "web",
];
const DECISION_MEMBERS: [&str; 8] = [
    "v",
    "subject",
    "outcome",
    "principal",
    "surface",
    "at",
    "durationMs",
    "note",
];
const MAX_SNAPSHOT_PARENTS: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    pub dst: String,
    pub role: &'static str,
    pub promisable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionRow {
    pub subject_kind: String,
    pub subject_id: String,
    pub outcome: String,
    pub declared_principal: String,
    pub surface: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptRef {
    pub id: String,
    pub hmac: Option<String>,
    pub harness: Option<String>,
    pub session: Option<String>,
    pub excerpt: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inspected {
    pub kind: ObjectKind,
    pub edges: Vec<Edge>,
    pub decision: Option<DecisionRow>,
    pub prompt_refs: Vec<PromptRef>,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn kind_token(bytes: &[u8]) -> Option<&str> {
    let newline = bytes.iter().position(|byte| *byte == b'\n')?;
    let header = std::str::from_utf8(&bytes[..newline]).ok()?;
    let fields: Vec<&str> = header.split(' ').collect();
    (fields.len() == 4).then(|| fields[1])
}

pub fn payload_of(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    &bytes[start..]
}

fn edge(dst: &str, role: &'static str, promisable: bool) -> Edge {
    Edge {
        dst: dst.to_string(),
        role,
        promisable,
    }
}

fn require_hash(candidate: &str, what: &str) -> Result<(), SyncError> {
    if is_hash(candidate) {
        Ok(())
    } else {
        Err(envelope_invalid(format!("{what} is not an object name")))
    }
}

fn hash_field(value: &Value, key: &str, what: &str) -> Result<String, SyncError> {
    let hash = value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| envelope_invalid(format!("{what} names no {key}")))?;
    require_hash(hash, what)?;
    Ok(hash.to_string())
}

fn optional_hash<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|hash| is_hash(hash))
}

fn hash_list<'a>(value: &'a Value, what: &str) -> Result<Vec<&'a str>, SyncError> {
    value
        .as_array()
        .ok_or_else(|| envelope_invalid(format!("{what} is named in a list")))?
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .filter(|name| is_hash(name))
                .ok_or_else(|| envelope_invalid(format!("{what} is not an object name")))
        })
        .collect()
}

fn compiled_snapshot_edges(value: &Value) -> Result<Vec<Edge>, SyncError> {
    let mut edges = vec![edge(
        &hash_field(value, "event", "a snapshot")?,
        ROLE_EVENT,
        false,
    )];
    let states = value
        .get("states")
        .and_then(Value::as_array)
        .ok_or_else(|| envelope_invalid("a snapshot holds a states list"))?;
    for entry in states {
        if ["module", "target"]
            .iter()
            .any(|key| text_of(entry, key).is_none_or(str::is_empty))
        {
            return Err(envelope_invalid(
                "a snapshot state names its module and target",
            ));
        }
        edges.push(edge(
            &hash_field(entry, "state", "a snapshot state")?,
            ROLE_ROOT,
            false,
        ));
    }
    if let Some(parents) = value.get("parents") {
        let parents = hash_list(parents, "a snapshot parent")?;
        if parents.len() > MAX_SNAPSHOT_PARENTS {
            return Err(envelope_invalid("a snapshot has 0 to 2 parents"));
        }
        edges.extend(
            parents
                .into_iter()
                .map(|parent| edge(parent, ROLE_PARENT, false)),
        );
    }
    if let Some(migrations) = value.get("migrations") {
        edges.extend(
            hash_list(migrations, "a snapshot migration")?
                .into_iter()
                .map(|migration| edge(migration, ROLE_CONTENT, false)),
        );
    }
    Ok(edges)
}

fn compiled_state_edges(value: &Value) -> Result<Vec<Edge>, SyncError> {
    if text_of(value, "module").is_none_or(str::is_empty)
        || text_of(value, "target").is_none_or(str::is_empty)
    {
        return Err(envelope_invalid(
            "a module-state names its module and target",
        ));
    }
    let mut edges = vec![edge(
        &hash_field(value, "outputTree", "a module-state")?,
        ROLE_CONTENT,
        false,
    )];
    if let Some(prompt) = optional_hash(value, "prompt") {
        edges.push(edge(prompt, ROLE_CONTENT, false));
    }
    if let Some(record) = value.get("attribution").filter(|record| record.is_object()) {
        edges.push(edge(
            &hash_field(record, "record", "an attribution")?,
            ROLE_CONTENT,
            false,
        ));
        edges.push(edge(
            &hash_field(record, "promptHash", "an attribution")?,
            ROLE_CONTENT,
            true,
        ));
    }
    if let Some(surface) = optional_hash(value, "surfaceHash") {
        edges.push(edge(surface, ROLE_CONTENT, true));
    }
    Ok(edges)
}

fn compiled_event_edges(value: &Value) -> Result<Vec<Edge>, SyncError> {
    let mut edges = vec![edge(
        &hash_field(value, "content", "an event")?,
        ROLE_CONTENT,
        false,
    )];
    let parents = value
        .get("parents")
        .and_then(Value::as_array)
        .ok_or_else(|| envelope_invalid("an event holds a parents list"))?;
    for parent in parents {
        let parent = parent
            .as_str()
            .ok_or_else(|| envelope_invalid("an event parent is a hash"))?;
        require_hash(parent, "an event parent")?;
        edges.push(edge(parent, ROLE_EVENT_PARENT, false));
    }
    Ok(edges)
}

fn transition_edges(value: &Value) -> Vec<Edge> {
    let mut edges = Vec::new();
    if let Some(state) = optional_hash(value, "newState") {
        edges.push(edge(state, ROLE_STATE, false));
    }
    if let Some(prompt) = optional_hash(value, "prompt") {
        edges.push(edge(prompt, ROLE_CONTENT, false));
    }
    if let Some(surface) = optional_hash(value, "surface") {
        edges.push(edge(surface, ROLE_CONTENT, true));
    }
    edges
}

fn prompt_refs(value: &Value) -> Vec<PromptRef> {
    let field = |entry: &Value, key: &str| text_of(entry, key).map(str::to_string);
    value
        .get("promptRefs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            Some(PromptRef {
                id: field(entry, "id")?,
                hmac: field(entry, "hmac"),
                harness: field(entry, "harness"),
                session: field(entry, "session"),
                excerpt: field(entry, "excerpt"),
            })
        })
        .collect()
}

fn snapshot_edges(value: Value) -> Result<Vec<Edge>, SyncError> {
    if value.get("states").is_some() {
        return compiled_snapshot_edges(&value);
    }
    let snapshot: Snapshot = serde_json::from_value(value)
        .map_err(|error| envelope_invalid(format!("not a snapshot body: {error}")))?;
    if snapshot.parents.len() > MAX_SNAPSHOT_PARENTS {
        return Err(envelope_invalid("a snapshot has 0 to 2 parents"));
    }
    let mut edges = Vec::new();
    for parent in &snapshot.parents {
        require_hash(parent, "a snapshot parent")?;
        edges.push(edge(parent, ROLE_PARENT, false));
    }
    for (module, entry) in &snapshot.root {
        if module.is_empty() {
            return Err(envelope_invalid("a snapshot root key is empty"));
        }
        require_hash(&entry.module_state, "a root moduleState")?;
        require_hash(&entry.event_head, "a root eventHead")?;
        edges.push(edge(&entry.module_state, ROLE_ROOT, false));
        edges.push(edge(&entry.event_head, ROLE_ROOT, false));
    }
    Ok(edges)
}

fn module_state_edges(state: &ModuleState) -> Vec<Edge> {
    let mut edges = vec![
        edge(&state.prompt_blob, ROLE_CONTENT, false),
        edge(&state.block_index, ROLE_CONTENT, false),
    ];
    for optional in [&state.mapl, &state.ir].into_iter().flatten() {
        edges.push(edge(optional, ROLE_CONTENT, false));
    }
    for artifacts in state.targets.values() {
        edges.push(edge(&artifacts.generated_tree, ROLE_CONTENT, false));
        if let Some(attribution) = &artifacts.attribution {
            edges.push(edge(attribution, ROLE_CONTENT, true));
        }
    }
    edges
}

fn payload_hashes(payload: &EventPayload) -> Vec<&String> {
    match payload {
        EventPayload::Gen(fields) => vec![&fields.task_bundle],
        EventPayload::Reword(fields) => vec![&fields.bundle],
        EventPayload::Reconcile(fields) => vec![&fields.amendment_bundle],
        EventPayload::Derivation(fields) => fields.diagnostic.iter().collect(),
        EventPayload::Legacy(fields) => vec![&fields.original_line],
        EventPayload::Move(_) | EventPayload::Audit(_) | EventPayload::Revert(_) => Vec::new(),
    }
}

fn event_edges(value: Value) -> Result<Vec<Edge>, SyncError> {
    if value.get("content").is_some() {
        return compiled_event_edges(&value);
    }
    let event = validate_event(value)
        .map_err(|error| envelope_invalid(format!("not an event body: {error:?}")))?;
    let mut edges: Vec<Edge> = event
        .parents
        .iter()
        .map(|parent| edge(parent, ROLE_EVENT_PARENT, false))
        .collect();
    for state in [&event.state_before, &event.state_after]
        .into_iter()
        .flatten()
    {
        if let StateRef::State(name) = state {
            edges.push(edge(name, ROLE_STATE, false));
        }
    }
    for hash in payload_hashes(&event.payload) {
        edges.push(edge(hash, ROLE_CONTENT, false));
    }
    Ok(edges)
}

fn tree_edges(value: Value) -> Result<Vec<Edge>, SyncError> {
    let tree = validate_tree(value)
        .map_err(|error| envelope_invalid(format!("not a tree body: {error:?}")))?;
    Ok(tree
        .entries
        .iter()
        .map(|entry| {
            let file = entry.kind == EntryKind::File;
            edge(
                &entry.hash,
                if file { ROLE_CODE } else { ROLE_CONTENT },
                file,
            )
        })
        .collect())
}

fn proposal_edges(value: &Value) -> Result<Vec<Edge>, SyncError> {
    let mut edges = match value.get("base") {
        Some(Value::Null) => Vec::new(),
        Some(Value::String(base)) => {
            require_hash(base, "a proposal base")?;
            vec![edge(base, ROLE_BASE, false)]
        }
        _ => return Err(envelope_invalid("a proposal names its base snapshot")),
    };
    for key in ["basePrompt", "resultPrompt"] {
        if let Some(prompt) = value.get(key).filter(|prompt| !prompt.is_null()) {
            let prompt = prompt
                .as_str()
                .filter(|prompt| is_hash(prompt))
                .ok_or_else(|| {
                    envelope_invalid(format!("a proposal {key} is not an object name"))
                })?;
            edges.push(edge(prompt, ROLE_PROMPT, false));
        }
    }
    Ok(edges)
}

fn provenance_edges(value: &Value) -> Result<Vec<Edge>, SyncError> {
    let mut edges = vec![edge(
        &hash_field(value, "transition", "a provenance")?,
        ROLE_LANDING,
        true,
    )];
    for (key, role) in [("proposals", ROLE_PROPOSAL), ("decisions", ROLE_DECISION)] {
        if let Some(listed) = value.get(key) {
            edges.extend(
                hash_list(listed, "a provenance reference")?
                    .into_iter()
                    .map(|name| edge(name, role, true)),
            );
        }
    }
    if let Some(decision) = optional_hash(value, "decision") {
        edges.push(edge(decision, ROLE_DECISION, true));
    }
    Ok(edges)
}

fn text_of<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn decision_row(value: &Value) -> Result<DecisionRow, SyncError> {
    let object = value
        .as_object()
        .ok_or_else(|| decision_invalid("a decision body is an object"))?;
    if let Some(unknown) = object
        .keys()
        .find(|key| !DECISION_MEMBERS.contains(&key.as_str()))
    {
        return Err(decision_invalid(format!(
            "unknown decision member `{unknown}`"
        )));
    }
    if value.get("v") != Some(&Value::from(1)) {
        return Err(decision_invalid("a decision carries v: 1"));
    }
    let subject = value.get("subject").unwrap_or(&Value::Null);
    let subject_kind = text_of(subject, "kind").filter(|kind| DECISION_SUBJECTS.contains(kind));
    let subject_id = text_of(subject, "id").filter(|id| !id.is_empty());
    let outcome = text_of(value, "outcome").filter(|outcome| DECISION_OUTCOMES.contains(outcome));
    let surface = text_of(value, "surface").filter(|surface| DECISION_SURFACES.contains(surface));
    let principal = value
        .get("principal")
        .filter(|principal| !principal.is_null());
    let at = text_of(value, "at");
    match (subject_kind, subject_id, outcome, surface, principal, at) {
        (Some(kind), Some(id), Some(outcome), Some(surface), Some(principal), Some(_)) => {
            Ok(DecisionRow {
                surface: surface.to_string(),
                subject_kind: kind.to_string(),
                subject_id: id.to_string(),
                outcome: outcome.to_string(),
                declared_principal: principal
                    .as_str()
                    .map_or_else(|| principal.to_string(), str::to_string),
            })
        }
        _ => Err(decision_invalid(
            "the body does not parse as an I-07 decision",
        )),
    }
}

pub fn inspect(name: &str, bytes: &[u8]) -> Result<Inspected, SyncError> {
    if bytes.len() > MAX_OBJECT_BYTES {
        return Err(resource_limit(bytes.len()));
    }
    if sha256_hex(bytes) != name {
        return Err(envelope_invalid("the bytes do not hash to the name"));
    }
    if let Some(token) = kind_token(bytes).filter(|token| REFUSED_TOKENS.contains(token)) {
        return Err(kind_not_syncable(token));
    }
    let verified =
        verify_object(name, bytes).map_err(|error| envelope_invalid(error.to_string()))?;
    let token = verified.kind.as_wire();
    if !SYNCABLE_TOKENS.contains(&token) {
        return Err(kind_not_syncable(token));
    }
    let value: Value = if verified.kind == ObjectKind::Blob {
        Value::Null
    } else {
        serde_json::from_slice(&verified.payload)
            .map_err(|error| envelope_invalid(error.to_string()))?
    };
    let mut decision = None;
    let mut refs = Vec::new();
    let edges = match verified.kind {
        ObjectKind::Snapshot => snapshot_edges(value)?,
        ObjectKind::ModuleState if value.get("outputTree").is_some() => {
            compiled_state_edges(&value)?
        }
        ObjectKind::ModuleState => {
            let state = validate_module_state(value)
                .map_err(|error| envelope_invalid(format!("not a module-state body: {error:?}")))?;
            module_state_edges(&state)
        }
        ObjectKind::Event => event_edges(value)?,
        ObjectKind::Tree => tree_edges(value)?,
        ObjectKind::Proposal => {
            refs = prompt_refs(&value);
            proposal_edges(&value)?
        }
        ObjectKind::Transition => transition_edges(&value),
        ObjectKind::Decision => {
            decision = Some(decision_row(&value)?);
            Vec::new()
        }
        _ if token == "provenance" => provenance_edges(&value)?,
        _ if token == "verdict" => optional_hash(&value, "detail")
            .map(|detail| edge(detail, ROLE_CONTENT, true))
            .into_iter()
            .collect(),
        _ if token == "migration" => optional_hash(&value, "base")
            .map(|base| edge(base, ROLE_BASE, true))
            .into_iter()
            .collect(),
        _ => Vec::new(),
    };
    let named = edges.len() + refs.len();
    if named > MAX_EDGES {
        return Err(too_many_edges(named));
    }
    Ok(Inspected {
        kind: verified.kind,
        edges,
        decision,
        prompt_refs: refs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use napl_store::store_hash::{canonical_json, envelope_bytes, object_name};
    use serde_json::json;

    fn frame(kind: ObjectKind, body: &Value) -> (String, Vec<u8>) {
        let payload = canonical_json(body);
        (object_name(kind, &payload), envelope_bytes(kind, &payload))
    }

    fn h(digit: char) -> String {
        digit.to_string().repeat(64)
    }

    fn snapshot(parents: Vec<String>) -> (String, Vec<u8>) {
        let root = json!({"m": {"moduleState": h('1'), "eventHead": h('2')}});
        frame(
            ObjectKind::Snapshot,
            &json!({"parents": parents, "seq": 1, "root": root}),
        )
    }

    fn decision(extra: Value) -> (String, Vec<u8>) {
        let mut body = json!({
            "v": 1,
            "subject": {"kind": "proposal", "id": h('3')},
            "outcome": "approved",
            "principal": {"local": "dev"},
            "surface": "auto-policy",
            "at": "2026-12-19T00:00:00Z"
        });
        if let (Some(target), Some(source)) = (body.as_object_mut(), extra.as_object()) {
            for (key, value) in source {
                target.insert(key.clone(), value.clone());
            }
        }
        frame(ObjectKind::Decision, &body)
    }

    #[test]
    fn a_snapshot_with_zero_one_or_two_parents_is_accepted_and_three_is_refused() {
        for count in 0..=2 {
            let parents: Vec<String> = (0..count).map(|i| h(char::from(b'a' + i as u8))).collect();
            let (name, bytes) = snapshot(parents);
            let inspected = inspect(&name, &bytes).expect("0..2 parents are accepted");
            assert_eq!(inspected.kind, ObjectKind::Snapshot);
            assert_eq!(inspected.edges.len(), count + 2);
        }
        let (name, bytes) = snapshot(vec![h('a'), h('b'), h('c')]);
        let refused = inspect(&name, &bytes).expect_err("3 parents are refused");
        assert_eq!((refused.status, refused.outcome), (422, "envelope-invalid"));
    }

    #[test]
    fn bytes_that_do_not_hash_to_the_name_are_envelope_invalid() {
        let (_, bytes) = snapshot(Vec::new());
        let refused = inspect(&h('0'), &bytes).expect_err("wrong name");
        assert_eq!(refused.outcome, "envelope-invalid");
    }

    #[test]
    fn the_refused_kinds_are_kind_not_syncable_before_any_parsing() {
        for token in REFUSED_TOKENS {
            let bytes = format!("napl-store {token} v1 3\nabc").into_bytes();
            let refused = inspect(&sha256_hex(&bytes), &bytes).expect_err(token);
            assert_eq!(
                (refused.status, refused.outcome),
                (422, "kind-not-syncable")
            );
            assert_eq!(refused.extra["kind"], token);
        }
    }

    #[test]
    fn a_proposal_with_unknown_members_is_accepted_when_it_names_its_base() {
        let body = json!({"v": 1, "base": h('4'), "module": "rig", "ops": [], "parents": [h('5')], "extra": true});
        let (name, bytes) = frame(ObjectKind::Proposal, &body);
        let inspected = inspect(&name, &bytes).expect("unknown members are accepted");
        assert_eq!(inspected.edges, vec![edge(&h('4'), ROLE_BASE, false)]);
        let (name, bytes) = frame(ObjectKind::Proposal, &json!({"v": 1}));
        assert_eq!(
            inspect(&name, &bytes).expect_err("no base").outcome,
            "envelope-invalid"
        );
    }

    #[test]
    fn a_provenance_names_its_landing_its_proposals_and_its_decisions() {
        let body = json!({"v": 1, "transition": h('1'), "principal": {"local": "a"}, "agent": {"harness": null},
            "promptRefs": [], "proposals": [h('2')], "decisions": [h('3')]});
        let (name, bytes) = frame(ObjectKind::Provenance, &body);
        assert_eq!(
            inspect(&name, &bytes).expect("a provenance").edges,
            vec![
                edge(&h('1'), ROLE_LANDING, true),
                edge(&h('2'), ROLE_PROPOSAL, true),
                edge(&h('3'), ROLE_DECISION, true)
            ]
        );
        let (name, bytes) = frame(
            ObjectKind::Provenance,
            &json!({"v": 1, "proposals": [h('2')]}),
        );
        assert_eq!(
            inspect(&name, &bytes).expect_err("no transition").outcome,
            "envelope-invalid"
        );
    }

    #[test]
    fn a_decision_is_parsed_as_i07_and_indexed_by_subject_and_outcome() {
        let (name, bytes) = decision(json!({"note": "n", "durationMs": 5}));
        let row = inspect(&name, &bytes)
            .expect("valid decision")
            .decision
            .expect("a row");
        assert_eq!(
            (row.subject_kind.as_str(), row.subject_id.as_str()),
            ("proposal", h('3').as_str())
        );
        assert_eq!(row.outcome, "approved");
        for bad in [
            json!({"outcome": "maybe"}),
            json!({"surface": "fax"}),
            json!({"unknown": 1}),
        ] {
            let (name, bytes) = decision(bad);
            assert_eq!(
                inspect(&name, &bytes).expect_err("invalid").outcome,
                "decision-invalid"
            );
        }
    }

    #[test]
    fn a_tree_marks_file_entries_promisable_and_directory_entries_not() {
        let entries = json!([
            {"name": "a", "kind": "file", "hash": h('6'), "mode": 33188},
            {"name": "d", "kind": "dir", "hash": h('7'), "mode": 16384}
        ]);
        let (name, bytes) = frame(ObjectKind::Tree, &json!({"entries": entries}));
        let inspected = inspect(&name, &bytes).expect("a tree");
        assert_eq!(
            inspected.edges,
            vec![
                edge(&h('6'), ROLE_CODE, true),
                edge(&h('7'), ROLE_CONTENT, false)
            ]
        );
    }

    #[test]
    fn the_compiled_store_shapes_yield_their_edges() {
        let snapshot = json!({"contractVersion": napl::version::CONTRACT_VERSION, "event": h('1'), "states": [{"module": "m", "state": h('2'), "target": "rust"}]});
        let (name, bytes) = frame(ObjectKind::Snapshot, &snapshot);
        let edges = inspect(&name, &bytes).expect("a compiled snapshot").edges;
        assert_eq!(
            edges,
            vec![
                edge(&h('1'), ROLE_EVENT, false),
                edge(&h('2'), ROLE_ROOT, false)
            ]
        );
        let state = json!({"module": "m", "target": "rust", "outputTree": h('3'), "prompt": h('4'), "surfaceHash": h('5'), "attribution": {"record": h('6'), "promptHash": h('7'), "stale": false}});
        let (name, bytes) = frame(ObjectKind::ModuleState, &state);
        assert_eq!(
            inspect(&name, &bytes)
                .expect("a compiled state")
                .edges
                .len(),
            5
        );
        let (name, bytes) = frame(
            ObjectKind::Event,
            &json!({"content": h('8'), "parents": [h('9')]}),
        );
        assert_eq!(
            inspect(&name, &bytes).expect("a compiled event").edges,
            vec![
                edge(&h('8'), ROLE_CONTENT, false),
                edge(&h('9'), ROLE_EVENT_PARENT, false)
            ]
        );
        let (name, bytes) = frame(
            ObjectKind::Transition,
            &json!({"newState": "", "surface": h('a'), "receipt": h('b')}),
        );
        assert_eq!(
            inspect(&name, &bytes).expect("a transition").edges,
            vec![edge(&h('a'), ROLE_CONTENT, true)]
        );
    }

    #[test]
    fn a_blob_has_no_edges_and_may_be_arbitrary_bytes() {
        let bytes = envelope_bytes(ObjectKind::Blob, b"\xff\x00not json");
        let inspected = inspect(&sha256_hex(&bytes), &bytes).expect("a blob");
        assert!(inspected.edges.is_empty());
    }
}
