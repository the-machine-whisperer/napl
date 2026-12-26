//! What the canonical document holds beside code and history: proposals,
//! decisions, prompt references, verdicts awaiting a direction and capture gap
//! counts.
//!
//! A document is read either locally, on a stdio surface, or for the network.
//! The network reading is built from published records alone: it serves no
//! unshared draft, no local decision, no prompt text, no transcript pointer, no
//! capture gap count and nothing of what `napl-sync` last saw, and every member
//! it copies is named here, so a field added to a record stays off the wire
//! until it is listed. A landed proposal reads from its provenance record there,
//! which every clone holds, never from the draft of the machine that wrote it.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use napl_store::store_hash::ObjectKind;
use serde_json::{json, Map, Value};
use utoipa::ToSchema;

use crate::canon::is_object_name;
use crate::disk::{self, Store};
use crate::event_store::links;
use crate::proposals::{self, Proposal};
use crate::store_view::{get_json, get_object};

const REF_MEMBERS: [&str; 6] = ["id", "hmac", "harness", "session", "turn", "parent"];
const DECISION_MEMBERS: [&str; 6] = [
    "outcome",
    "principal",
    "surface",
    "at",
    "durationMs",
    "note",
];
const VERDICT_MEMBERS: [&str; 4] = ["sentence", "verdict", "module", "judge"];
const NO_RATIONALE: &str = "an amendment with no rationale";
const UNAVAILABLE: &str = "proposals are unavailable: the local records or the policy do not read";

/// The members of a document's `state` this module adds.
#[derive(ToSchema)]
#[schema(rename_all = "camelCase")]
pub struct NaplRecords {
    pub proposals: Vec<NaplProposal>,
    pub decisions: Vec<NaplDecision>,
    pub prompt_refs: Vec<NaplPromptRef>,
    pub capture_gaps: NaplCaptureGaps,
    pub drift_findings: Vec<NaplDriftFinding>,
    pub awaiting_direction: Vec<NaplVerdict>,
    pub proposals_refused: Option<String>,
    pub sync: Option<NaplSync>,
}

/// One proposal a reader may see.
#[derive(ToSchema)]
#[schema(rename_all = "camelCase")]
pub struct NaplProposal {
    pub id: String,
    pub module: String,
    pub state: String,
    pub shared: bool,
    pub object: String,
    pub summary: String,
    pub prompt_refs: Vec<String>,
    pub decisions: Vec<String>,
}

/// What a decision is about.
#[derive(ToSchema)]
pub struct NaplSubject {
    pub kind: String,
    pub id: String,
}

/// One recorded decision.
#[derive(ToSchema)]
#[schema(rename_all = "camelCase")]
pub struct NaplDecision {
    pub id: String,
    pub subject: NaplSubject,
    pub outcome: Option<String>,
    pub principal: Option<String>,
    pub surface: Option<String>,
    pub at: Option<String>,
    pub duration_ms: Option<u64>,
    pub note: Option<String>,
}

/// One prompt reference, which names a prompt and never holds its text.
#[derive(ToSchema)]
pub struct NaplPromptRef {
    pub id: String,
    pub hmac: Option<String>,
    pub harness: Option<String>,
    pub session: Option<String>,
    pub turn: Option<String>,
    pub parent: Option<String>,
    pub proposals: Vec<String>,
    pub transitions: Vec<String>,
}

/// Capture gaps counted by reason.
#[derive(ToSchema)]
#[schema(rename_all = "camelCase")]
pub struct NaplCaptureGaps {
    pub total: u64,
    pub by_reason: BTreeMap<String, u64>,
}

/// One D0 or D1 drift finding.
#[derive(ToSchema)]
pub struct NaplDriftFinding {
    pub id: String,
    pub level: String,
    #[schema(rename = "type")]
    pub kind: String,
    pub module: String,
    pub path: Option<String>,
    pub lines: Option<Vec<u32>>,
    pub sentence: Option<String>,
}

/// One verdict waiting for a person to choose a direction.
#[derive(ToSchema)]
pub struct NaplVerdict {
    pub sentence: String,
    pub verdict: String,
    pub module: String,
    pub judge: Value,
}

/// The hosted head `napl-sync` last saw.
#[derive(ToSchema)]
pub struct NaplSync {
    pub branch: Option<String>,
    pub local: Option<String>,
    pub remote: Option<String>,
    pub relation: Option<String>,
}

/// Who reads the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audience {
    /// The command line and the other stdio surfaces.
    Local,
    /// Anything that leaves over a socket.
    Shared,
}

#[derive(Default)]
struct Cited {
    members: Map<String, Value>,
    proposals: BTreeSet<String>,
    transitions: BTreeSet<String>,
}

#[derive(Default)]
struct References {
    by_id: BTreeMap<String, Cited>,
}

impl References {
    fn note(&mut self, reference: &Value, proposal: Option<&str>, transition: Option<&str>) {
        let Some(id) = reference["id"].as_str() else {
            return;
        };
        let held = self.by_id.entry(id.to_string()).or_default();
        for member in REF_MEMBERS {
            if let Some(value) = reference.get(member).filter(|value| !value.is_null()) {
                held.members.insert(member.to_string(), value.clone());
            }
        }
        held.proposals.extend(proposal.map(str::to_string));
        held.transitions.extend(transition.map(str::to_string));
    }

    fn into_json(self) -> Vec<Value> {
        self.by_id
            .into_values()
            .map(|mut cited| {
                cited
                    .members
                    .insert("proposals".to_string(), json!(cited.proposals));
                cited
                    .members
                    .insert("transitions".to_string(), json!(cited.transitions));
                Value::Object(cited.members)
            })
            .collect()
    }
}

/// Every provenance record of a workspace, by transition.
pub fn provenance(store: &Store) -> Vec<(String, Value)> {
    let Ok(entries) = std::fs::read_dir(store.root.join(proposals::PROVENANCE_DIR)) else {
        return Vec::new();
    };
    let mut files: Vec<String> = entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect();
    files.sort();
    files
        .into_iter()
        .flat_map(|file| {
            let words =
                std::fs::read_to_string(store.root.join(proposals::PROVENANCE_DIR).join(&file))
                    .unwrap_or_default();
            words
                .split_whitespace()
                .filter(|word| is_object_name(word))
                .filter_map(|word| get_json(store, word, ObjectKind::Provenance).ok())
                .map(move |record| (file.clone(), record))
                .collect::<Vec<(String, Value)>>()
        })
        .collect()
}

fn names(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_string))
        .collect()
}

fn ids(references: &Value) -> Vec<String> {
    references
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|reference| reference["id"].as_str().map(str::to_string))
        .collect()
}

fn rationale(payload: &Value) -> String {
    payload["rationale"]
        .as_str()
        .unwrap_or(NO_RATIONALE)
        .to_string()
}

/// One proposal as the document lists it.
struct Listing<'a> {
    id: &'a str,
    module: &'a str,
    state: &'a str,
    published: bool,
    object: &'a str,
    summary: String,
    prompt_refs: Vec<String>,
    decisions: Vec<String>,
}

impl Listing<'_> {
    fn into_json(self) -> Value {
        json!({
            "id": self.id,
            "module": self.module,
            "state": self.state,
            "shared": self.published,
            "object": self.object,
            "summary": self.summary,
            "promptRefs": self.prompt_refs,
            "decisions": self.decisions,
        })
    }
}

fn known_proposal(
    store: &Store,
    proposal: &Proposal,
    landed: &BTreeSet<String>,
    audience: Audience,
    references: &mut References,
) -> Option<Value> {
    let published = proposal.shared || landed.contains(&proposal.object);
    if audience == Audience::Shared && !published {
        return None;
    }
    let (summary, carried) = match audience {
        Audience::Local => (proposal.summary(), proposal.draft["promptRefs"].clone()),
        Audience::Shared => {
            let payload = get_json(store, &proposal.object, ObjectKind::Proposal).ok()?;
            (rationale(&payload), payload["promptRefs"].clone())
        }
    };
    for reference in carried.as_array().into_iter().flatten() {
        references.note(reference, Some(&proposal.id), None);
    }
    Some(
        Listing {
            id: &proposal.id,
            module: &proposal.module,
            state: proposal.state,
            published,
            object: &proposal.object,
            summary,
            prompt_refs: ids(&carried),
            decisions: proposal.decision_names(),
        }
        .into_json(),
    )
}

fn landed_proposal(
    store: &Store,
    object: &str,
    record: &Value,
    references: &mut References,
) -> Option<Value> {
    let payload = get_json(store, object, ObjectKind::Proposal).ok()?;
    let id = payload["id"].as_str()?;
    let decisions = names(&record["decisions"])
        .into_iter()
        .filter(|name| {
            get_json(store, name, ObjectKind::Decision)
                .is_ok_and(|decision| decision["subject"]["id"].as_str() == Some(object))
        })
        .collect();
    for reference in payload["promptRefs"].as_array().into_iter().flatten() {
        references.note(reference, Some(id), None);
    }
    Some(
        Listing {
            id,
            module: payload["module"].as_str().unwrap_or_default(),
            state: proposals::LANDED,
            published: true,
            object,
            summary: rationale(&payload),
            prompt_refs: ids(&payload["promptRefs"]),
            decisions,
        }
        .into_json(),
    )
}

fn served_decision(name: &str, decision: &Value) -> Value {
    let mut out = Map::new();
    out.insert("id".to_string(), json!(name));
    out.insert(
        "subject".to_string(),
        json!({"kind": decision["subject"]["kind"], "id": decision["subject"]["id"]}),
    );
    for member in DECISION_MEMBERS {
        if let Some(value) = decision.get(member).filter(|value| !value.is_null()) {
            out.insert(member.to_string(), value.clone());
        }
    }
    Value::Object(out)
}

fn stored_decision(store: &Store, name: &str) -> Option<Value> {
    let (kind, payload) = get_object(store, name).ok()?;
    (kind == ObjectKind::Decision).then(|| serde_json::from_slice(&payload).ok())?
}

fn capture_gap_counts(workspace: &Path, audience: Audience) -> Value {
    let gaps = match audience {
        Audience::Local => links::capture_gaps(workspace).unwrap_or_default(),
        Audience::Shared => Vec::new(),
    };
    let mut by_reason: BTreeMap<String, u64> = BTreeMap::new();
    for gap in &gaps {
        let reason = gap["reason"].as_str().unwrap_or("unknown").to_string();
        *by_reason.entry(reason).or_default() += 1;
    }
    json!({"total": gaps.len(), "byReason": by_reason})
}

fn awaiting(workspace: &Path) -> Vec<Value> {
    crate::verdicts::awaiting_direction(workspace)
        .unwrap_or_default()
        .iter()
        .map(|verdict| {
            VERDICT_MEMBERS
                .iter()
                .filter_map(|member| Some(((*member).to_string(), verdict.get(*member)?.clone())))
                .collect::<Map<String, Value>>()
                .into()
        })
        .collect()
}

/// Add the records to a document's `state`, replacing the proposals status
/// lists with the ones this audience may read.
pub fn attach(state: &mut Value, workspace: &Path, audience: Audience) {
    let Some(members) = state.as_object_mut() else {
        return;
    };
    members.remove("proposals");
    members.remove("proposalsRefused");

    let store = disk::open(workspace);
    let recorded = provenance(&store);
    let landed: BTreeSet<String> = recorded
        .iter()
        .flat_map(|(_, record)| names(&record["proposals"]))
        .collect();
    let mut references = References::default();
    let mut proposals: BTreeMap<String, Value> = BTreeMap::new();
    let mut decisions: BTreeMap<String, Value> = BTreeMap::new();

    match proposals::load(workspace, None) {
        Ok(loaded) => {
            for proposal in &loaded {
                if audience == Audience::Shared
                    && !proposal.shared
                    && landed.contains(&proposal.object)
                {
                    continue;
                }
                if proposal.shared {
                    for (name, decision) in &proposal.decisions {
                        decisions.insert(name.clone(), served_decision(name, decision));
                    }
                }
                let served = known_proposal(&store, proposal, &landed, audience, &mut references);
                if let Some(served) = served {
                    proposals.insert(proposal.object.clone(), served);
                }
            }
        }
        Err(err) => {
            let detail = match audience {
                Audience::Local => err.detail,
                Audience::Shared => UNAVAILABLE.to_string(),
            };
            members.insert("proposalsRefused".to_string(), json!(detail));
        }
    }

    for (transition, record) in &recorded {
        for object in names(&record["proposals"]) {
            if let Entry::Vacant(slot) = proposals.entry(object) {
                let served = landed_proposal(&store, slot.key(), record, &mut references);
                if let Some(served) = served {
                    slot.insert(served);
                }
            }
        }
        for name in names(&record["decisions"]) {
            if let Some(decision) = stored_decision(&store, &name) {
                decisions.insert(name.clone(), served_decision(&name, &decision));
            }
        }
        for reference in record["promptRefs"].as_array().into_iter().flatten() {
            references.note(reference, None, Some(transition));
        }
    }

    let policy = crate::review::policy_objects(&store);
    for name in &policy {
        if let Some(decision) = stored_decision(&store, name) {
            decisions.insert(name.clone(), served_decision(name, &decision));
        }
    }
    if audience == Audience::Local {
        for (name, decision) in proposals::local_decisions(workspace) {
            decisions.insert(name.clone(), served_decision(&name, &decision));
        }
    }

    let mut listed: Vec<Value> = proposals.into_values().collect();
    listed.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
    members.insert("proposals".to_string(), Value::Array(listed));
    members.insert(
        "decisions".to_string(),
        Value::Array(decisions.into_values().collect()),
    );
    members.insert(
        "promptRefs".to_string(),
        Value::Array(references.into_json()),
    );
    if audience == Audience::Shared {
        members.remove("sync");
    }
    members.insert(
        "captureGaps".to_string(),
        capture_gap_counts(workspace, audience),
    );
    members.insert(
        "awaitingDirection".to_string(),
        Value::Array(awaiting(workspace)),
    );
    members
        .entry("driftFindings".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
}
