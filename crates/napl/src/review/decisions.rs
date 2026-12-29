use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use napl_store::hash::content_hash;
use napl_store::store_hash::{object_name, ObjectKind};
use serde_json::{json, Value};

use super::policy::{
    default_policy, load_policy_file, parse_held_policy, PolicyFailure, POLICY_FILE,
};
use super::queue::satisfied;
use crate::canon::{canonical_bytes, is_object_name};
use crate::disk::{self, Store};
use crate::error::Result;
use crate::event_store::clock;
use crate::kinds::{self, ModuleKind};
use crate::proposals::{write_record, Proposal};
use crate::store_view::{get_blob, get_json};

pub const ABSENT: &str = "absent";
pub const POLICY_RECORD: &str = "policy";
const REMOVALS: [&str; 2] = ["remove-sentence", "remove-section"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subject {
    pub kind: &'static str,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Judge {
    pub effective: Value,
    pub auto: bool,
}

pub fn proposal_subject(proposal: &Proposal) -> Subject {
    Subject {
        kind: "proposal",
        id: proposal.object.clone(),
    }
}

pub fn decision_json(
    subject: &Subject,
    outcome: &str,
    principal: &str,
    surface: &str,
    duration_ms: Option<u64>,
) -> Value {
    let mut decision = json!({
        "v": 1,
        "subject": {"kind": subject.kind, "id": subject.id},
        "outcome": outcome,
        "principal": principal,
        "surface": surface,
        "at": clock::rfc3339(clock::now_millis()),
    });
    if let Some(duration) = duration_ms {
        decision["durationMs"] = json!(duration);
    }
    decision
}

fn concerns(decision: &Value, kind: &str, id: &str) -> bool {
    decision["subject"]["kind"].as_str() == Some(kind)
        && decision["subject"]["id"].as_str() == Some(id)
}

pub fn approved_principals(decisions: &[Value], kind: &str, id: &str) -> BTreeSet<String> {
    decisions
        .iter()
        .filter(|decision| concerns(decision, kind, id))
        .filter(|decision| decision["outcome"].as_str() == Some("approved"))
        .filter(|decision| decision["surface"].as_str() != Some("auto-policy"))
        .filter_map(|decision| decision["principal"].as_str().map(str::to_string))
        .collect()
}

pub fn auto_refusal(effective: &Value, draft: &Value) -> Option<String> {
    let guards = &effective["autoGuards"];
    let base = draft["baseText"].as_str().unwrap_or_default();
    let result = draft["result"]["text"].as_str().unwrap_or_default();
    let diff = crate::amend::sentence_diff(base, result);
    let limit = guards["maxChangedSentences"].as_u64().unwrap_or(0);
    if diff.changed() as u64 > limit {
        return Some(format!(
            "{} sentences change and the policy lands at most {limit}",
            diff.changed()
        ));
    }
    let kind = match kinds::kind_of(result) {
        Ok(ModuleKind::Generated) => "generated",
        Ok(ModuleKind::Anchored) => "anchored",
        Ok(ModuleKind::Spec) => "spec",
        Err(err) => return Some(err.detail),
    };
    let forbidden = guards["forbidKinds"]
        .as_array()
        .is_some_and(|kinds| kinds.contains(&json!(kind)));
    if forbidden {
        return Some(format!(
            "the policy never lands a {kind} module without review"
        ));
    }
    let removes = match draft["ops"].as_array() {
        Some(ops) => ops.iter().any(|op| {
            op["op"]
                .as_str()
                .is_some_and(|name| REMOVALS.contains(&name))
        }),
        None => diff.removed.len() > diff.added.len(),
    };
    (removes && guards["forbidRemove"].as_bool() != Some(false)).then(|| {
        "the amendment removes prose and the policy never lands a removal without review"
            .to_string()
    })
}

pub fn judged_approved(
    judge: &Judge,
    decisions: &[(String, Value)],
    object: &str,
    draft: &Value,
) -> bool {
    let values: Vec<Value> = decisions
        .iter()
        .map(|(_, decision)| decision.clone())
        .collect();
    if satisfied(&judge.effective, &values, "proposal", object) {
        return true;
    }
    let by_policy = values.iter().any(|decision| {
        concerns(decision, "proposal", object)
            && decision["outcome"].as_str() == Some("approved")
            && decision["surface"].as_str() == Some("auto-policy")
    });
    judge.auto && by_policy && auto_refusal(&judge.effective, draft).is_none()
}

pub struct PolicyRecord {
    pub governing: String,
    pub decisions: Vec<(String, Value)>,
}

fn record_path(store: &Store) -> PathBuf {
    store.root.join(POLICY_RECORD)
}

fn record_words(store: &Store) -> Vec<String> {
    std::fs::read(record_path(store))
        .map(|bytes| {
            String::from_utf8_lossy(&bytes)
                .split_whitespace()
                .filter(|word| *word == ABSENT || is_object_name(word))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn policy_objects(store: &Store) -> Vec<String> {
    record_words(store)
        .into_iter()
        .filter(|word| is_object_name(word))
        .collect()
}

pub fn policy_record(store: &Store) -> PolicyRecord {
    let words = record_words(store);
    PolicyRecord {
        governing: words.first().cloned().unwrap_or_else(|| ABSENT.to_string()),
        decisions: words
            .into_iter()
            .skip(1)
            .filter_map(|name| {
                let decision = get_json(store, &name, ObjectKind::Decision).ok()?;
                Some((name, decision))
            })
            .collect(),
    }
}

fn governing_policy(store: &Store, record: &PolicyRecord) -> Value {
    get_blob(store, &record.governing)
        .ok()
        .and_then(|bytes| parse_held_policy(&bytes).ok())
        .unwrap_or_else(default_policy)
}

fn working_policy(workspace: &Path) -> Option<Vec<u8>> {
    std::fs::read(workspace.join(POLICY_FILE)).ok()
}

pub fn policy_subject(bytes: Option<&[u8]>) -> Subject {
    Subject {
        kind: "policy",
        id: bytes.map_or_else(
            || ABSENT.to_string(),
            |bytes| content_hash(&String::from_utf8_lossy(bytes)),
        ),
    }
}

pub fn undecided_policy(workspace: &Path) -> Option<Subject> {
    undecided_bytes(workspace, working_policy(workspace).as_deref())
}

pub fn undecided_bytes(workspace: &Path, bytes: Option<&[u8]>) -> Option<Subject> {
    let current = bytes.map_or_else(
        || ABSENT.to_string(),
        |bytes| object_name(ObjectKind::Blob, bytes),
    );
    let record = policy_record(&disk::open(workspace));
    (record.governing != current).then(|| policy_subject(bytes))
}

pub fn policy_decisions(workspace: &Path) -> Vec<Value> {
    policy_record(&disk::open(workspace))
        .decisions
        .into_iter()
        .map(|(_, decision)| decision)
        .collect()
}

pub fn record_policy_decision(
    workspace: &Path,
    subject: &Subject,
    decision: &Value,
) -> Result<(String, bool)> {
    let store = disk::init(workspace)?;
    let publication = disk::hold_publication(&store)?;
    let guard = disk::take_lock(&store, POLICY_RECORD)?;
    let recorded = locked_policy_decision(&store, workspace, subject, decision);
    disk::release_lock(guard)?;
    let recorded = recorded?;
    drop(publication);
    crate::porcelain::repack_if_loose(&store)?;
    Ok(recorded)
}

fn locked_policy_decision(
    store: &Store,
    workspace: &Path,
    subject: &Subject,
    decision: &Value,
) -> Result<(String, bool)> {
    let bytes = canonical_bytes(decision);
    let name = disk::publish(store, ObjectKind::Decision, &bytes, "policy")?;
    let mut record = policy_record(store);
    record.decisions.push((name.clone(), decision.clone()));
    let values: Vec<Value> = record
        .decisions
        .iter()
        .map(|(_, value)| value.clone())
        .collect();
    let governing = governing_policy(store, &record);
    let done = satisfied(&governing, &values, "policy", &subject.id);
    let text = working_policy(workspace);
    let mut words = vec![record.governing.clone()];
    if done && policy_subject(text.as_deref()) == *subject {
        words = vec![match &text {
            Some(bytes) => disk::publish(store, ObjectKind::Blob, bytes, "policy")?,
            None => ABSENT.to_string(),
        }];
        record
            .decisions
            .retain(|(_, value)| concerns(value, "policy", &subject.id));
    }
    words.extend(record.decisions.iter().map(|(name, _)| name.clone()));
    write_record(store, &record_path(store), &words)?;
    Ok((name, done))
}

pub fn judge(workspace: &Path) -> std::result::Result<Judge, PolicyFailure> {
    let (effective, _) = load_policy_file(workspace)?;
    let auto = effective["mode"].as_str() == Some("auto") && undecided_policy(workspace).is_none();
    Ok(Judge { effective, auto })
}
