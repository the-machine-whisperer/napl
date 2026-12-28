use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{json, Value};

use super::diff::{touched, Touched};
use crate::disk::{self, Store};
use crate::drift::{cut_to_diff, report, repository_prefix};
use crate::error::Result;
use crate::kinds;
use crate::landing::standing_claims;
use crate::proposals::{self, Proposal};
use crate::reconcile::{self, claims_only, Basis, Module};
use crate::review::{
    hand_edits, module_changes, new_transitions, outside_covers, parse_policy, provenance_records,
    Governing, Judge, ModuleChange, Since,
};
use crate::store_view::ObjectSource as _;
use crate::workspace::discover_sources;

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

pub(crate) fn paired(removed: &[String], added: &[String]) -> BTreeMap<usize, usize> {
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

pub type Unchanged = BTreeMap<usize, Vec<String>>;

fn hunk_order(hunk: &Value) -> (String, String, u64) {
    (
        hunk["module"].as_str().unwrap_or_default().to_string(),
        hunk["path"].as_str().unwrap_or_default().to_string(),
        hunk["lines"][0].as_u64().unwrap_or_default(),
    )
}

fn uncovered_hunks(
    workspace: &Path,
    diff: &str,
    modules: &[Module],
    shared: &[Proposal],
) -> Result<Vec<Value>> {
    let store = disk::open(workspace);
    let basis = Basis::new(&store, store.head()?.as_deref(), shared)?;
    let anchored: BTreeSet<&str> = modules
        .iter()
        .map(|module| module.source.module.as_str())
        .collect();
    let mut findings: Vec<Value> = report(workspace)?["findings"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|finding| {
            finding["type"] == UNCOVERED
                && finding["module"]
                    .as_str()
                    .is_none_or(|module| !anchored.contains(module))
        })
        .collect();
    findings.extend(reconcile::changes(&basis, modules)?.iter().map(|change| {
        let mut finding = change.to_json();
        finding["type"] = json!(UNCOVERED);
        finding
    }));
    let mut hunks: Vec<Value> = cut_to_diff(workspace, findings, diff)
        .iter()
        .map(hunk_of)
        .collect();
    hunks.sort_by_key(hunk_order);
    Ok(hunks)
}

fn hunk_of(finding: &Value) -> Value {
    let mut hunk = json!({"module": finding["module"], "path": finding["path"]});
    for member in ["lines", "deleted", "proposal"] {
        if let Some(value) = finding.get(member) {
            hunk[member] = value.clone();
        }
    }
    hunk
}

fn reaches(claim: &Value, hunk: &Value) -> bool {
    let line = |value: &Value, at: usize| value["lines"][at].as_u64();
    let after_the_gap = u64::from(hunk.get("deleted").is_some());
    claim["path"] == hunk["path"]
        && line(claim, 0)
            .is_none_or(|first| line(hunk, 1).is_none_or(|last| first <= last + after_the_gap))
        && line(claim, 1).is_none_or(|last| line(hunk, 0).is_none_or(|first| first <= last))
}

fn claimed_sentences(proposal: &Proposal, module: &Module, hunk: &Value) -> Result<Vec<String>> {
    let statements = kinds::statements(&module.source.path, &proposal.result)?;
    let claimed: BTreeSet<String> = standing_claims(proposal, &module.files)?
        .iter()
        .filter(|claim| reaches(claim, hunk))
        .filter_map(|claim| claim["sentence"].as_str())
        .filter_map(|id| statements.iter().find(|statement| statement.id == id))
        .map(|statement| statement.text.clone())
        .collect();
    Ok(claimed.into_iter().collect())
}

fn unchanged_hunks(hunks: &[Value], modules: &[Module], shared: &[Proposal]) -> Result<Unchanged> {
    let mut unchanged = Unchanged::new();
    for (at, hunk) in hunks.iter().enumerate() {
        let Some(proposal) = shared
            .iter()
            .find(|proposal| hunk["proposal"] == proposal.id.as_str() && claims_only(proposal))
        else {
            continue;
        };
        if let Some(module) = modules
            .iter()
            .find(|module| module.source.module == proposal.module)
        {
            unchanged.insert(at, claimed_sentences(proposal, module, hunk)?);
        }
    }
    Ok(unchanged)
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

fn shared_open(workspace: &Path, governing: Option<&Governing>) -> Result<Vec<Proposal>> {
    Ok(
        proposals::load_judged(workspace, &judge_of(governing)?, None)?
            .into_iter()
            .filter(|proposal| proposal.shared && proposal.is_open())
            .collect(),
    )
}

fn prompt_refs(
    store: &Store,
    transitions: &[(String, Value)],
    waiting: &[&Proposal],
) -> Vec<Value> {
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
) -> Result<(Value, Unchanged, bool)> {
    let store = disk::open(workspace);
    let base = match since {
        Since::Absent => None,
        Since::Snapshot(hash) => Some(hash.as_str()),
    };
    let transitions = new_transitions(&store, since)?;
    let head = store.head()?;
    let changes = sentence_changes(&module_changes(&store, base, head.as_deref())?);
    let changed: Option<Touched> = diff.map(|diff| touched(diff, &repository_prefix(workspace)));
    let shared = shared_open(workspace, governing)?;
    let waiting: Vec<&Proposal> = shared
        .iter()
        .filter(|proposal| {
            changed
                .as_ref()
                .is_none_or(|changed| changed.proposals.contains(&proposal.id))
        })
        .collect();
    let (mut uncovered, mut unchanged, mut outside) = (Value::Null, Unchanged::new(), Value::Null);
    if let (Some(diff), Some(changed)) = (diff, &changed) {
        let modules = reconcile::working_tree(workspace)?;
        let hunks = uncovered_hunks(workspace, diff, &modules, &shared)?;
        unchanged = unchanged_hunks(&hunks, &modules, &shared)?;
        uncovered = Value::Array(hunks);
        outside = json!(outside_covers(
            workspace,
            &discover_sources(workspace)?,
            &changed.paths,
            |path| {
                let full = workspace.join(path);
                if !full.is_file() {
                    return Ok(None);
                }
                std::fs::read(&full)
                    .map(Some)
                    .map_err(|err| disk::io(&full, &err))
            },
        )?);
    }
    let policy_changed = changed
        .as_ref()
        .map(|changed| changed.policy)
        .or_else(|| governing.map(|governing| governing.head_changed));
    let mut body = json!({
        "sentencesAdded": changes.added,
        "sentencesChanged": changes.changed,
        "sentencesRemoved": changes.removed,
        "uncoveredHunks": uncovered,
        "outsideCovers": outside,
        "promptRefs": prompt_refs(&store, &transitions, &waiting),
        "undispositioned": Value::Null,
        "pendingProposals": waiting
            .iter()
            .map(|proposal| json!({"id": proposal.id, "module": proposal.module, "state": proposal.state}))
            .collect::<Vec<Value>>(),
        "policyChanged": policy_changed,
    });
    if let Some(governing) = governing.filter(|governing| !governing.warnings.is_empty()) {
        body["warnings"] = json!(governing.warnings);
    }
    let hand_edited = hand_edits(workspace, || Ok(shared.clone()));
    let compared = hand_edited.is_some();
    if let Some(found) = hand_edited {
        for (member, files) in [
            ("unexplainedSpecs", found.unexplained),
            ("newSpecs", found.new),
        ] {
            if !files.is_empty() {
                body[member] = Value::Array(files);
            }
        }
    }
    Ok((body, unchanged, compared))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deletion_keeps_its_count_and_is_reached_by_a_claim_on_either_side_of_the_gap() {
        let change = reconcile::Change {
            module: "m".to_string(),
            path: "a.py".to_string(),
            lines: (4, 4),
            deleted: 2,
            sentences: Vec::new(),
            proposal: Some("p".to_string()),
        };
        let hunk = hunk_of(&change.to_json());
        assert_eq!(
            hunk,
            json!({"module": "m", "path": "a.py", "lines": [4, 4], "deleted": 2, "proposal": "p"})
        );
        let claim = |lines: [u32; 2]| json!({"path": "a.py", "lines": lines});
        assert!(reaches(&claim([5, 7]), &hunk) && reaches(&claim([1, 4]), &hunk));
        assert!(!reaches(&claim([6, 7]), &hunk) && !reaches(&claim([1, 3]), &hunk));
        let kept = hunk_of(&json!({"module": "m", "path": "a.py", "lines": [4, 4]}));
        assert!(kept.get("deleted").is_none() && !reaches(&claim([5, 7]), &kept));
    }
}
