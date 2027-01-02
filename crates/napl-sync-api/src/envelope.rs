use crate::wire::{
    body_not_syncable, decision_invalid, envelope_invalid, is_hash, kind_not_syncable,
    member_not_syncable, resource_limit, too_many_edges, SyncError, CAS_MEMBERS, MAX_EDGES,
    MAX_OBJECT_BYTES,
};
use napl::objects::{
    event_json, module_state_json, snapshot_json, transition_json, AttributionState, Footprint,
    Lineage, ModuleState as CompiledState, Transition,
};
use napl::target::{builtin_target, target_def_json};
use napl_store::store_blocks::{AtomRecord, BlockIndex, SubSpanRecord};
use napl_store::store_hash::{canonical_json, verify_object, ObjectKind};
use napl_store::store_kinds::validate_payload;
use napl_store::store_objects::{
    validate_event, validate_module_state, AttemptUsage, AuditFields, DerivationFields, Event,
    EventPayload, GenFields, LegacyFields, ModuleState, MoveFields, Provenance, ReconcileFields,
    RevertFields, RewordFields, RootEntry, Snapshot, StateRef, StoreObjectError, TargetArtifacts,
    TokenUsage,
};
use napl_store::store_tree::{validate_tree, EntryKind, StoreTreeError, Tree, TreeEntry};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::LazyLock;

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
const FREE_TEXT_KINDS: [&str; 3] = ["proposal", "decision", "provenance"];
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

fn header_kind(bytes: &[u8]) -> Option<&str> {
    let newline = bytes.iter().position(|byte| *byte == b'\n')?;
    let words = bytes[..newline].strip_prefix(b"napl-store ")?;
    std::str::from_utf8(words.split(|byte| *byte == b' ').next()?).ok()
}

pub fn payload_of(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    &bytes[start..]
}

fn unsyncable_token(bytes: &[u8]) -> Option<&str> {
    header_kind(bytes).filter(|token| !SYNCABLE_TOKENS.contains(token))
}

fn is_json_object(payload: &[u8]) -> bool {
    payload.trim_ascii_start().starts_with(b"{")
        && serde_json::from_slice::<IgnoredAny>(payload).is_ok()
}

/// The kind of an envelope that has to hold a JSON object with no free text in
/// it and holds something else.
fn bodiless_token(bytes: &[u8]) -> Option<&str> {
    header_kind(bytes).filter(|token| {
        *token != "blob" && !FREE_TEXT_KINDS.contains(token) && !is_json_object(payload_of(bytes))
    })
}

pub fn reads_as_prompt(envelope: &[u8]) -> bool {
    let payload = payload_of(envelope);
    payload.is_empty()
        || std::str::from_utf8(payload)
            .is_ok_and(|text| napl::source::parse_source("prompt.napl", text).is_ok())
}

type Asked = fn(Map<String, Value>) -> bool;

pub(crate) enum Shape {
    Leaf,
    Members(BTreeMap<String, Shape>),
    Named(Box<Shape>),
    Tagged(&'static str, BTreeMap<&'static str, Shape>),
    Asked(Asked, BTreeMap<&'static str, Shape>),
}

static LEAF: Shape = Shape::Leaf;

pub(crate) fn knows_every_member(value: &Value, shape: &Shape) -> bool {
    let map = match value {
        Value::Array(items) => return items.iter().all(|item| knows_every_member(item, shape)),
        Value::Object(map) => map,
        _ => return true,
    };
    let within = |members: &BTreeMap<String, Shape>| {
        map.iter().all(|(key, item)| {
            members
                .get(key)
                .is_some_and(|shape| knows_every_member(item, shape))
        })
    };
    match shape {
        Shape::Leaf => map.is_empty(),
        Shape::Members(members) => within(members),
        Shape::Named(shape) => map.values().all(|item| knows_every_member(item, shape)),
        Shape::Tagged(tag, variants) => {
            let named = map.get(*tag).and_then(Value::as_str);
            match named.and_then(|named| variants.get(named)) {
                Some(Shape::Members(members)) => within(members),
                _ => map.keys().all(|key| key == tag),
            }
        }
        Shape::Asked(asked, nested) => {
            let empty = map.keys().map(|key| (key.clone(), Value::Null)).collect();
            asked(empty)
                && map.iter().all(|(key, item)| {
                    knows_every_member(item, nested.get(key.as_str()).unwrap_or(&LEAF))
                })
        }
    }
}

pub(crate) fn members<const N: usize>(named: [(&str, Shape); N]) -> Shape {
    Shape::Members(
        named
            .into_iter()
            .map(|(name, shape)| (name.to_string(), shape))
            .collect(),
    )
}

fn leaves<const N: usize>(names: [&str; N]) -> Shape {
    members(names.map(|name| (name, Shape::Leaf)))
}

fn shape_of(value: &Value) -> Shape {
    match value {
        Value::Object(map) => Shape::Members(
            map.iter()
                .map(|(key, item)| (key.clone(), shape_of(item)))
                .collect(),
        ),
        Value::Array(items) => items.iter().map(shape_of).fold(Shape::Leaf, joined),
        _ => Shape::Leaf,
    }
}

fn joined(one: Shape, other: Shape) -> Shape {
    match (one, other) {
        (Shape::Members(mut one), Shape::Members(other)) => {
            for (key, shape) in other {
                let held = one.remove(&key).unwrap_or(Shape::Leaf);
                one.insert(key, joined(held, shape));
            }
            Shape::Members(one)
        }
        (Shape::Leaf, shape) | (shape, _) => shape,
    }
}

fn with_members(mut shape: Shape, more: Shape) -> Shape {
    if let (Shape::Members(held), Shape::Members(added)) = (&mut shape, more) {
        held.extend(added);
    }
    shape
}

struct Written {
    snapshot: Shape,
    state: Shape,
    event: Shape,
    transition: Shape,
    target: Shape,
}

static WRITTEN: LazyLock<Written> = LazyLock::new(|| {
    let text = || "x".to_string();
    let texts = || vec![text()];
    let state = CompiledState {
        module: text(),
        target: text(),
        input_key: Some(text()),
        slice_hash: Some(text()),
        surface_hash: text(),
        output_tree: text(),
        attribution: Some(AttributionState {
            record: text(),
            prompt_hash: text(),
            stale: false,
        }),
        prompt: Some(text()),
        prompt_path: Some(text()),
    };
    let transition = Transition {
        module: text(),
        target: text(),
        input_key: text(),
        base_state_key: text(),
        new_state: text(),
        receipt: text(),
        surface: text(),
        footprint: Footprint {
            read_set: texts(),
            write_set: texts(),
            derived_projections: texts(),
            install_paths: texts(),
        },
        kind: Some(text()),
        prompt: Some(text()),
    };
    let lineage = Lineage {
        parents: texts(),
        migrations: texts(),
    };
    let states = BTreeMap::from([((text(), text()), text())]);
    let target = ["rust", "typescript"]
        .iter()
        .filter_map(|name| builtin_target(name).ok())
        .map(|target| shape_of(&target_def_json(&target)))
        .fold(Shape::Leaf, joined);
    let landed = members([
        ("claims", leaves(["sentence", "path", "lines"])),
        (
            "coverage",
            Shape::Named(Box::new(members([
                ("fileHash", Shape::Leaf),
                ("lineMap", Shape::Leaf),
                ("unexplained", leaves(["lines", "deleted"])),
            ]))),
        ),
        ("satisfies", Shape::Named(Box::new(Shape::Leaf))),
    ]);
    Written {
        snapshot: shape_of(&snapshot_json(&text(), &states, &lineage)),
        state: with_members(shape_of(&module_state_json(&state)), landed),
        event: shape_of(&event_json(&text(), &texts())),
        transition: shape_of(&transition_json(&transition)),
        target,
    }
});

fn record_knows(kind: ObjectKind, record: Value) -> bool {
    !matches!(
        validate_payload(kind, &canonical_json(&record)),
        Err(why) if why.starts_with("unknown member ")
    )
}

const NAMED: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn proposal_knows(held: Map<String, Value>) -> bool {
    record_knows(ObjectKind::Proposal, Value::Object(held))
}

fn decision_knows(held: Map<String, Value>) -> bool {
    record_knows(ObjectKind::Decision, Value::Object(held))
}

fn subject_knows(held: Map<String, Value>) -> bool {
    record_knows(ObjectKind::Decision, json!({"v": 1, "subject": held}))
}

fn provenance_knows(held: Map<String, Value>) -> bool {
    record_knows(ObjectKind::Provenance, Value::Object(held))
}

fn principal_knows(held: Map<String, Value>) -> bool {
    record_knows(
        ObjectKind::Provenance,
        json!({"v": 1, "transition": NAMED, "principal": held}),
    )
}

fn agent_knows(held: Map<String, Value>) -> bool {
    record_knows(
        ObjectKind::Provenance,
        json!({"v": 1, "transition": NAMED, "principal": {"local": "a"}, "agent": held}),
    )
}

fn verdict_knows(held: Map<String, Value>) -> bool {
    record_knows(ObjectKind::Verdict, Value::Object(held))
}

fn judge_knows(held: Map<String, Value>) -> bool {
    record_knows(
        ObjectKind::Verdict,
        json!({"v": 1, "sentence": "m#a/b", "verdict": "unclear", "judge": held}),
    )
}

fn migration_knows(held: Map<String, Value>) -> bool {
    record_knows(ObjectKind::Migration, Value::Object(held))
}

fn equivalence_knows(held: Map<String, Value>) -> bool {
    record_knows(
        ObjectKind::Migration,
        json!({"from": 4, "to": 5, "base": NAMED, "equivalences": [held]}),
    )
}

fn claim_shape() -> Shape {
    members([
        ("direction", Shape::Leaf),
        ("lines", Shape::Leaf),
        ("path", Shape::Leaf),
        ("sentence", leaves(["promptLines"])),
    ])
}

fn reference_shape() -> Shape {
    leaves([
        "id", "hmac", "harness", "session", "turn", "parent", "excerpt",
    ])
}

fn op_shape() -> Shape {
    Shape::Tagged(
        "op",
        BTreeMap::from([
            ("add-sentence", leaves(["op", "section", "after", "text"])),
            ("modify-sentence", leaves(["op", "sentence", "text"])),
            ("remove-sentence", leaves(["op", "sentence"])),
            (
                "add-section",
                leaves(["op", "after", "title", "anchor", "level", "sentences"]),
            ),
            ("rename-section", leaves(["op", "section", "title"])),
            ("remove-section", leaves(["op", "section"])),
        ]),
    )
}

struct Records {
    proposal: Shape,
    decision: Shape,
    provenance: Shape,
    verdict: Shape,
    migration: Shape,
}

static RECORDS: LazyLock<Records> = LazyLock::new(|| {
    let asked = |knows: Asked| Shape::Asked(knows, BTreeMap::new());
    let by_path = || Shape::Named(Box::new(Shape::Leaf));
    Records {
        proposal: Shape::Asked(
            proposal_knows,
            BTreeMap::from([
                ("ops", op_shape()),
                ("attribution", claim_shape()),
                ("promptRefs", reference_shape()),
                ("claimFiles", by_path()),
                ("claimLines", by_path()),
            ]),
        ),
        decision: Shape::Asked(
            decision_knows,
            BTreeMap::from([
                ("subject", asked(subject_knows)),
                ("principal", leaves(["local", "hosted"])),
            ]),
        ),
        provenance: Shape::Asked(
            provenance_knows,
            BTreeMap::from([
                ("principal", asked(principal_knows)),
                ("agent", asked(agent_knows)),
                ("promptRefs", reference_shape()),
            ]),
        ),
        verdict: Shape::Asked(
            verdict_knows,
            BTreeMap::from([("judge", asked(judge_knows))]),
        ),
        migration: Shape::Asked(
            migration_knows,
            BTreeMap::from([("equivalences", asked(equivalence_knows))]),
        ),
    }
});

/// Whether the type has a member of every name held, asked one name at a time so
/// that a wrong value of one does not hide another.
fn typed<T: DeserializeOwned>(held: Map<String, Value>) -> bool {
    held.into_iter().all(|(name, _)| {
        let one = Value::Object(Map::from_iter([(name, Value::Null)]));
        !matches!(
            serde_json::from_value::<T>(one),
            Err(why) if why.to_string().starts_with("unknown field ")
        )
    })
}

fn listed<const N: usize>(asked: Asked, nested: [(&'static str, Shape); N]) -> Shape {
    Shape::Asked(asked, BTreeMap::from(nested))
}

fn provenance_shape() -> Shape {
    listed(
        typed::<Provenance>,
        [("tokens", listed(typed::<TokenUsage>, []))],
    )
}

fn payload_shape() -> Shape {
    let usage = listed(
        typed::<AttemptUsage>,
        [("tokens", listed(typed::<TokenUsage>, []))],
    );
    let of = |fields: Shape| members([("kind", Shape::Leaf), ("fields", fields)]);
    Shape::Tagged(
        "kind",
        BTreeMap::from([
            (
                "gen",
                of(listed(
                    typed::<GenFields>,
                    [("provenance", provenance_shape()), ("usage", usage)],
                )),
            ),
            ("reword", of(listed(typed::<RewordFields>, []))),
            ("reconcile", of(listed(typed::<ReconcileFields>, []))),
            ("move", of(listed(typed::<MoveFields>, []))),
            (
                "derivation",
                of(listed(
                    typed::<DerivationFields>,
                    [("provenance", provenance_shape())],
                )),
            ),
            ("audit", of(listed(typed::<AuditFields>, []))),
            ("revert", of(listed(typed::<RevertFields>, []))),
            ("legacy", of(listed(typed::<LegacyFields>, []))),
        ]),
    )
}

struct Strict {
    snapshot: Shape,
    state: Shape,
    event: Shape,
    tree: Shape,
    blocks: Shape,
}

static STRICT: LazyLock<Strict> = LazyLock::new(|| {
    let named = |asked: Asked| Shape::Named(Box::new(listed(asked, [])));
    Strict {
        snapshot: listed(typed::<Snapshot>, [("root", named(typed::<RootEntry>))]),
        state: listed(
            typed::<ModuleState>,
            [("targets", named(typed::<TargetArtifacts>))],
        ),
        event: listed(typed::<Event>, [("payload", payload_shape())]),
        tree: listed(typed::<Tree>, [("entries", listed(typed::<TreeEntry>, []))]),
        blocks: listed(
            typed::<BlockIndex>,
            [
                ("atoms", listed(typed::<AtomRecord>, [])),
                ("subSpans", listed(typed::<SubSpanRecord>, [])),
            ],
        ),
    }
});

fn shape_for(kind: ObjectKind, value: &Value) -> Option<&'static Shape> {
    let written = |held: &str, shape: &'static Shape, strict: &'static Shape| {
        Some(value.get(held).map_or(strict, |_| shape))
    };
    match kind {
        ObjectKind::Snapshot => written("states", &WRITTEN.snapshot, &STRICT.snapshot),
        ObjectKind::ModuleState => written("outputTree", &WRITTEN.state, &STRICT.state),
        ObjectKind::Event => written("content", &WRITTEN.event, &STRICT.event),
        ObjectKind::Tree => Some(&STRICT.tree),
        ObjectKind::BlockIndex => Some(&STRICT.blocks),
        ObjectKind::Transition => Some(&WRITTEN.transition),
        ObjectKind::TargetDef => Some(&WRITTEN.target),
        ObjectKind::Proposal => Some(&RECORDS.proposal),
        ObjectKind::Decision => Some(&RECORDS.decision),
        ObjectKind::Provenance => Some(&RECORDS.provenance),
        ObjectKind::Verdict => Some(&RECORDS.verdict),
        ObjectKind::Migration => Some(&RECORDS.migration),
        _ => None,
    }
}

static SWAP: LazyLock<Shape> = LazyLock::new(|| {
    let records = members([("records", Shape::Named(Box::new(Shape::Leaf)))]);
    with_members(
        members(CAS_MEMBERS.map(|name| (name, Shape::Leaf))),
        records,
    )
});

pub(crate) fn swap_members_known(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return true;
    };
    let files = value.get("records").and_then(Value::as_object);
    knows_every_member(&value, &SWAP)
        && files.is_none_or(|files| files.keys().all(|path| crate::records::safe_path(path)))
}

fn rule_knows(document: Value) -> bool {
    !matches!(
        crate::policy::parse(&document),
        Err(invalid) if invalid.detail.starts_with("unknown field ")
    )
}

fn policy_knows(held: Map<String, Value>) -> bool {
    rule_knows(Value::Object(held))
}

fn review_knows(held: Map<String, Value>) -> bool {
    rule_knows(json!({"v": 1, "review": held}))
}

fn guards_know(held: Map<String, Value>) -> bool {
    rule_knows(json!({"v": 1, "autoGuards": held}))
}

fn drift_knows(held: Map<String, Value>) -> bool {
    rule_knows(json!({"v": 1, "drift": held}))
}

fn ci_knows(held: Map<String, Value>) -> bool {
    rule_knows(json!({"v": 1, "ci": held}))
}

fn pending_knows(held: Map<String, Value>) -> bool {
    rule_knows(json!({"v": 1, "ci": {"pendingProposals": held}}))
}

static POLICY_SET: LazyLock<Shape> = LazyLock::new(|| {
    let asked = |knows: Asked| Shape::Asked(knows, BTreeMap::new());
    let ci = Shape::Asked(
        ci_knows,
        BTreeMap::from([("pendingProposals", asked(pending_knows))]),
    );
    let document = Shape::Asked(
        policy_knows,
        BTreeMap::from([
            ("review", asked(review_knows)),
            ("autoGuards", asked(guards_know)),
            ("drift", asked(drift_knows)),
            ("ci", ci),
        ]),
    );
    members([
        ("v", Shape::Leaf),
        ("policy", document),
        ("protectedRefs", Shape::Leaf),
        ("retentionDays", Shape::Leaf),
    ])
});

pub(crate) fn policy_members_known(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return true;
    };
    knows_every_member(&value, &POLICY_SET)
        && value.pointer("/policy/rawSync") != Some(&Value::Bool(true))
}

fn unreadable_body(token: &str, why: &str, detail: impl std::fmt::Display) -> SyncError {
    let never_sent = [
        "unknown field `",
        "unknown payload key `",
        "unknown payload kind `",
        "invalid type: map,",
    ];
    if never_sent.iter().any(|start| why.starts_with(start)) {
        member_not_syncable(token)
    } else {
        envelope_invalid(format!("not a {token} body: {detail}"))
    }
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
        .map_err(|error| unreadable_body("snapshot", &error.to_string(), &error))?;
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

fn why_of(error: &StoreObjectError) -> &str {
    match error {
        StoreObjectError::Malformed(why) => why,
        _ => "",
    }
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
        .map_err(|error| unreadable_body("event", why_of(&error), format!("{error:?}")))?;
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
    let tree = validate_tree(value).map_err(|error| {
        let why = match &error {
            StoreTreeError::Malformed(why) => why.as_str(),
            _ => "",
        };
        unreadable_body("tree", why, format!("{error:?}"))
    })?;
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
    if !value.is_object() {
        return Err(decision_invalid("a decision body is an object"));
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
    if let Some(token) = unsyncable_token(bytes) {
        return Err(kind_not_syncable(token));
    }
    if sha256_hex(bytes) != name {
        return Err(envelope_invalid("the bytes do not hash to the name"));
    }
    if let Some(token) = bodiless_token(bytes) {
        return Err(body_not_syncable(token));
    }
    let verified =
        verify_object(name, bytes).map_err(|error| envelope_invalid(error.to_string()))?;
    let token = verified.kind.as_wire();
    let value: Value = if verified.kind == ObjectKind::Blob {
        Value::Null
    } else {
        serde_json::from_slice(&verified.payload)
            .map_err(|error| envelope_invalid(error.to_string()))?
    };
    if shape_for(verified.kind, &value).is_some_and(|shape| !knows_every_member(&value, shape)) {
        return Err(member_not_syncable(token));
    }
    let mut decision = None;
    let mut refs = Vec::new();
    let edges = match verified.kind {
        ObjectKind::Snapshot => snapshot_edges(value)?,
        ObjectKind::ModuleState if value.get("outputTree").is_some() => {
            compiled_state_edges(&value)?
        }
        ObjectKind::ModuleState => {
            let state = validate_module_state(value).map_err(|error| {
                unreadable_body("module-state", why_of(&error), format!("{error:?}"))
            })?;
            module_state_edges(&state)
        }
        ObjectKind::Event => event_edges(value)?,
        ObjectKind::Tree => tree_edges(value)?,
        ObjectKind::BlockIndex => {
            serde_json::from_value::<BlockIndex>(value)
                .map_err(|error| unreadable_body("block-index", &error.to_string(), &error))?;
            Vec::new()
        }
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
        for token in [
            "line-map",
            "claim-lines",
            "verdict-detail",
            "surface",
            "receipt",
            "transcript",
        ] {
            let bytes = format!("napl-store {token} v1 3\nabc").into_bytes();
            let refused = inspect(&sha256_hex(&bytes), &bytes).expect_err(token);
            assert_eq!(
                (refused.status, refused.outcome),
                (422, "kind-not-syncable")
            );
            let named = if token == "transcript" {
                "unknown"
            } else {
                token
            };
            assert_eq!(refused.extra["kind"], named);
        }
    }

    #[test]
    fn a_proposal_names_its_base_and_holds_no_unknown_member() {
        let mut body = json!({"v": 1, "base": h('4'), "module": "rig", "ops": []});
        let (name, bytes) = frame(ObjectKind::Proposal, &body);
        let inspected = inspect(&name, &bytes).expect("a proposal");
        assert_eq!(inspected.edges, vec![edge(&h('4'), ROLE_BASE, false)]);
        body["extra"] = json!(true);
        let (name, bytes) = frame(ObjectKind::Proposal, &body);
        assert_eq!(
            inspect(&name, &bytes).expect_err("unknown").outcome,
            "member-not-syncable"
        );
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
        for (bad, outcome) in [
            (json!({"outcome": "maybe"}), "decision-invalid"),
            (json!({"surface": "fax"}), "decision-invalid"),
            (json!({"unknown": 1}), "member-not-syncable"),
        ] {
            let (name, bytes) = decision(bad);
            assert_eq!(
                inspect(&name, &bytes).expect_err("invalid").outcome,
                outcome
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
