use std::collections::BTreeSet;

use napl_store::store_hash::ObjectKind;
use serde_json::Value;

use crate::closure::{Closure, Load};
use crate::objects::{is_hash, parse, Object};
use crate::outcome::Result;
use crate::proposals::{prompts_of, record_files, PROVENANCE_DIR};
use crate::workspace::Workspace;

#[derive(Debug, Default)]
pub struct Landings {
    pub decisions: Vec<Object>,
    pub records: Vec<Object>,
    pub carried: BTreeSet<String>,
}

fn listed(value: &Value, key: &str) -> Vec<String> {
    value[key]
        .as_array()
        .into_iter()
        .flatten()
        .chain(
            [&value["decision"]]
                .into_iter()
                .filter(|_| key == "decisions"),
        )
        .filter_map(Value::as_str)
        .filter(|name| is_hash(name))
        .map(str::to_string)
        .collect()
}

fn held(
    names: Vec<String>,
    kind: ObjectKind,
    seen: &mut BTreeSet<String>,
    load: &mut Load<'_>,
) -> Result<Vec<Object>> {
    let mut found = Vec::new();
    for name in names {
        if !seen.insert(name.clone()) {
            continue;
        }
        if let Some(bytes) = load(&name)? {
            let object = parse(&name, bytes)?;
            if object.kind == kind {
                found.push(object);
            }
        }
    }
    Ok(found)
}

pub fn landings(
    workspace: &Workspace,
    closure: &Closure,
    held_by_ref: &BTreeSet<String>,
    known: &BTreeSet<String>,
    load: &mut Load<'_>,
) -> Result<Landings> {
    let mut out = Landings::default();
    let mut seen = BTreeSet::new();
    for (transition, names) in record_files(&workspace.store().join(PROVENANCE_DIR)) {
        if held_by_ref.contains(&transition) || !closure.names.contains(&transition) {
            continue;
        }
        for provenance in held(names, ObjectKind::Provenance, &mut seen, load)? {
            let value = provenance.value()?;
            let decisions = listed(&value, "decisions");
            let decisions = held(decisions, ObjectKind::Decision, &mut seen, load)?;
            if known.contains(&transition) {
                out.carried
                    .extend(decisions.iter().map(|decision| decision.name.clone()));
            }
            out.decisions.extend(decisions);
            let proposals = listed(&value, "proposals");
            for proposal in held(proposals, ObjectKind::Proposal, &mut seen, load)? {
                let prompts = prompts_of(&proposal)?;
                out.records
                    .extend(held(prompts, ObjectKind::Blob, &mut seen, load)?);
                out.records.push(proposal);
            }
            out.records.push(provenance);
        }
    }
    Ok(out)
}
