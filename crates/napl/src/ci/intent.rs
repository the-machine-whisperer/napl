use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{json, Value};

use super::diff::{touched, Touched};
use crate::disk::{self, Store};
use crate::drift::{cut_to_diff, report, repository_prefix};
use crate::error::Result;
use crate::proposals::{self, Proposal};
use crate::review::{
    module_changes, new_transitions, parse_policy, provenance_records, Governing, Judge,
    ModuleChange, Since,
};
use crate::store_view::ObjectSource as _;

const UNCOVERED: &str = "uncovered-change";
const PAIRED_AT: usize = 500;

fn words(sentence: &str) -> Vec<String> {
    sentence
        .to_lowercase()
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

fn similarity(left: &str, right: &str) -> usize {
    let (left, mut right) = (words(left), words(right));
    let total = left.len() + right.len();
    let mut common: usize = 0;
    for word in &left {
        if let Some(at) = right.iter().position(|other| other == word) {
            right.swap_remove(at);
            common += 1;
        }
    }
    (common * 2000).checked_div(total).unwrap_or(0)
}

fn paired(removed: &[String], added: &[String]) -> BTreeMap<usize, usize> {
    let mut candidates: Vec<(usize, usize, usize)> = removed
        .iter()
        .enumerate()
        .flat_map(|(old, before)| {
            added
                .iter()
                .enumerate()
                .map(move |(new, after)| (similarity(before, after), old, new))
        })
        .filter(|(score, _, _)| *score >= PAIRED_AT)
        .collect();
    candidates.sort_by_key(|(score, old, new)| (usize::MAX - score, *old, *new));
    let mut pairs = BTreeMap::new();
    let mut taken = BTreeSet::new();
    for (_, old, new) in candidates {
        if !pairs.contains_key(&old) && taken.insert(new) {
            pairs.insert(old, new);
        }
    }
    pairs
}

#[derive(Default)]
struct Sentences {
    added: Vec<Value>,
    changed: Vec<Value>,
    removed: Vec<Value>,
}

fn sentence_changes(changed: &[ModuleChange]) -> Sentences {
    let mut changes = Sentences::default();
    for change in changed {
        let pairs = paired(&change.removed, &change.added);
        let used: BTreeSet<usize> = pairs.values().copied().collect();
        for (at, sentence) in change.removed.iter().enumerate() {
            match pairs.get(&at) {
                Some(new) => changes.changed.push(
                    json!({"module": change.module, "before": sentence, "after": change.added[*new]}),
                ),
                None => changes
                    .removed
                    .push(json!({"module": change.module, "sentence": sentence})),
            }
        }
        changes.added.extend(
            change
                .added
                .iter()
                .enumerate()
                .filter(|(at, _)| !used.contains(at))
                .map(|(_, sentence)| json!({"module": change.module, "sentence": sentence})),
        );
    }
    changes
}

fn uncovered_hunks(workspace: &Path, diff: &str) -> Result<Value> {
    let findings = report(workspace)?["findings"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    Ok(Value::Array(
        cut_to_diff(workspace, findings, diff)
            .into_iter()
            .filter(|finding| finding["type"] == UNCOVERED)
            .map(|finding| {
                let mut hunk = json!({"module": finding["module"], "path": finding["path"]});
                if let Some(lines) = finding.get("lines") {
                    hunk["lines"] = lines.clone();
                }
                hunk
            })
            .collect(),
    ))
}

fn judge_of(governing: Option<&Governing>) -> Result<Judge> {
    let effective = match governing {
        Some(governing) => governing.effective.clone(),
        None => parse_policy(br#"{"v":1}"#).unwrap_or_default(),
    };
    Ok(Judge {
        auto: effective["mode"].as_str() == Some("auto"),
        effective,
    })
}

fn pending(
    workspace: &Path,
    governing: Option<&Governing>,
    changed: Option<&Touched>,
) -> Result<Vec<Proposal>> {
    Ok(
        proposals::load_judged(workspace, &judge_of(governing)?, None)?
            .into_iter()
            .filter(|proposal| proposal.shared && proposal.is_open())
            .filter(|proposal| {
                changed.is_none_or(|changed| changed.proposals.contains(&proposal.id))
            })
            .collect(),
    )
}

fn prompt_refs(store: &Store, transitions: &[(String, Value)], waiting: &[Proposal]) -> Vec<Value> {
    let mut refs: BTreeMap<String, Value> = BTreeMap::new();
    let mut keep = |listed: &Value| {
        for reference in listed.as_array().into_iter().flatten() {
            if let Some(id) = reference["id"].as_str() {
                refs.entry(id.to_string())
                    .or_insert_with(|| reference.clone());
            }
        }
    };
    for (transition, _) in transitions {
        for record in provenance_records(store, transition) {
            keep(&record["promptRefs"]);
        }
    }
    for proposal in waiting {
        keep(&proposal.draft["promptRefs"]);
    }
    refs.into_values().collect()
}

pub fn intent_diff(
    workspace: &Path,
    since: &Since,
    diff: Option<&str>,
    governing: Option<&Governing>,
) -> Result<Value> {
    let store = disk::open(workspace);
    let base = match since {
        Since::Absent => None,
        Since::Snapshot(hash) => Some(hash.as_str()),
    };
    let transitions = new_transitions(&store, since)?;
    let head = store.head()?;
    let changes = sentence_changes(&module_changes(&store, base, head.as_deref())?);
    let changed = diff.map(|diff| touched(diff, &repository_prefix(workspace)));
    let waiting = pending(workspace, governing, changed.as_ref())?;
    let uncovered = match diff {
        Some(diff) => uncovered_hunks(workspace, diff)?,
        None => Value::Null,
    };
    let policy_changed = changed
        .as_ref()
        .map(|changed| changed.policy)
        .or_else(|| governing.map(|governing| governing.head_changed));
    Ok(json!({
        "sentencesAdded": changes.added,
        "sentencesChanged": changes.changed,
        "sentencesRemoved": changes.removed,
        "uncoveredHunks": uncovered,
        "promptRefs": prompt_refs(&store, &transitions, &waiting),
        "undispositioned": Value::Null,
        "pendingProposals": waiting
            .iter()
            .map(|proposal| json!({"id": proposal.id, "module": proposal.module, "state": proposal.state}))
            .collect::<Vec<Value>>(),
        "policyChanged": policy_changed,
    }))
}
