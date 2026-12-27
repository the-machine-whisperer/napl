use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use napl::proposals as local;
use napl::review;
use napl_store::store_hash::ObjectKind;
use serde_json::Value;

use crate::closure::{walk, Gaps, Load};
use crate::objects::{self, Object};
use crate::outcome::Result;
use crate::workspace::Workspace;

pub const REF_DIR: &str = "proposals";
pub const PROVENANCE_DIR: &str = "provenance";

#[derive(Debug, Clone, PartialEq)]
pub struct Proposal {
    pub id: String,
    pub object: Object,
    pub decisions: Vec<Object>,
    pub prompts: Vec<Object>,
    pub base: String,
}

#[derive(Debug, Default)]
pub struct Plan {
    pub pending: Vec<Proposal>,
    pub own: Vec<Object>,
    pub landed: Vec<String>,
    pub rejected: Vec<String>,
    pub skipped: Vec<(String, &'static str)>,
}

pub fn record_files(dir: &Path) -> Vec<(String, Vec<String>)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(String, Vec<String>)> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_str()?.to_string();
            let text = fs::read_to_string(entry.path()).ok()?;
            let hashes = text
                .split_whitespace()
                .filter(|word| objects::is_hash(word))
                .map(str::to_string)
                .collect();
            Some((name, hashes))
        })
        .collect();
    found.sort();
    found
}

pub fn prompts_of(proposal: &Object) -> Result<Vec<String>> {
    let value = proposal.value()?;
    Ok(["basePrompt", "resultPrompt"]
        .iter()
        .filter_map(|key| value[*key].as_str())
        .filter(|name| objects::is_hash(name))
        .map(str::to_string)
        .collect())
}

fn object_of(name: &str, kind: ObjectKind, load: &mut Load<'_>) -> Result<Option<Object>> {
    let Some(bytes) = load(name)? else {
        return Ok(None);
    };
    let object = objects::parse(name, bytes)?;
    Ok((object.kind == kind).then_some(object))
}

fn landed_ids(store: &Path, load: &mut Load<'_>) -> Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    let provenances = record_files(&store.join(PROVENANCE_DIR))
        .into_iter()
        .flat_map(|(_, names)| names);
    for name in provenances {
        let Some(provenance) = object_of(&name, ObjectKind::Provenance, load)? else {
            continue;
        };
        let listed = provenance.value()?["proposals"].clone();
        for proposal in listed
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if let Some(object) = object_of(proposal, ObjectKind::Proposal, load)? {
                ids.extend(object.value()?["id"].as_str().map(str::to_string));
            }
        }
    }
    Ok(ids)
}

fn reading(root: &Path) -> std::result::Result<Vec<local::Proposal>, &'static str> {
    let mut judge = review::judge(root).map_err(|_| "policy-invalid")?;
    judge.auto = false;
    local::load_judged(root, &judge, None).map_err(|_| "proposals-unreadable")
}

fn approves(decision: &Object, proposal: &str) -> Result<bool> {
    let value = decision.value()?;
    Ok(value["subject"]["kind"] == "proposal"
        && value["subject"]["id"] == proposal
        && value["outcome"] == "approved"
        && value["surface"] != "auto-policy")
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn plan(workspace: &Workspace, load: &mut Load<'_>) -> Result<Plan> {
    let store = workspace.store();
    let landed = landed_ids(&store, load)?;
    let mut plan = Plan {
        landed: landed.iter().filter(|id| valid_id(id)).cloned().collect(),
        ..Plan::default()
    };
    let own = workspace.own_decisions();
    let known = reading(&workspace.root);
    plan.rejected = known
        .iter()
        .flatten()
        .filter(|proposal| proposal.state == local::REJECTED)
        .filter(|proposal| valid_id(&proposal.id) && !landed.contains(&proposal.id))
        .map(|proposal| proposal.id.clone())
        .collect();
    for (id, names) in record_files(&store.join(REF_DIR)) {
        if !valid_id(&id) || landed.contains(&id) {
            continue;
        }
        let mut object = None;
        let mut decisions = Vec::new();
        for name in &names {
            let Some(bytes) = load(name)? else { continue };
            let found = objects::parse(name, bytes)?;
            match found.kind {
                ObjectKind::Proposal if object.is_none() => object = Some(found),
                ObjectKind::Decision => decisions.push(found),
                _ => {}
            }
        }
        plan.own.extend(
            decisions
                .iter()
                .filter(|decision| own.contains(&decision.name))
                .cloned(),
        );
        let Some(object) = object else {
            plan.skipped.push((id, "proposal-missing"));
            continue;
        };
        let known = match &known {
            Ok(known) => known,
            Err(reason) => {
                plan.skipped.push((id, reason));
                continue;
            }
        };
        let approved = known
            .iter()
            .any(|found| found.id == id && found.object == object.name && found.approved);
        if !approved {
            continue;
        }
        let mut approvals = Vec::new();
        for decision in decisions {
            if approves(&decision, &object.name)? {
                approvals.push(decision);
            }
        }
        let value = object.value()?;
        let Some(base) = value["base"]
            .as_str()
            .filter(|base| walk(&[base.to_string()], load, Gaps::Fail).is_ok())
        else {
            plan.skipped.push((id, "base-not-committed"));
            continue;
        };
        let mut prompts = Vec::new();
        for name in prompts_of(&object)? {
            prompts.extend(object_of(&name, ObjectKind::Blob, load)?);
        }
        plan.pending.push(Proposal {
            id,
            object,
            decisions: approvals,
            prompts,
            base: base.to_string(),
        });
    }
    Ok(plan)
}
