use std::collections::{BTreeMap, BTreeSet};

use napl_store::store_hash::ObjectKind;
use serde_json::{json, Map, Value};

use crate::closure::{head_of, is_ancestor, local_loader, relate, walk, Closure, Gaps, Relation};
use crate::contract::require_current;
use crate::filter::{scan, Filter};
use crate::landings::{landings, Landings};
use crate::objects::{Object, MAX_OBJECT_BYTES};
use crate::outcome::{
    object, prerequisite, Failure, Result, EXIT_MOVED, EXIT_RESOURCE_LIMIT, EXIT_SECRET,
};
use crate::proposals::{plan, Plan, Proposal};
use crate::pull::{fetch, hold_publication, publish};
use crate::records::{self, Records};
use crate::remote::{cas_body, missing_body, CasOutcome, Remote};
use crate::workspace::Workspace;

const REASON: &str = "napl-sync push";
const MAX_HINTED: usize = 25_000;
const DEFAULT_BRANCHES: [&str; 2] = ["branches/main", "branches/master"];

fn moved(relation: Relation, local: &str, current: Option<&str>) -> Failure {
    let outcome = match relation {
        Relation::Behind => "behind",
        Relation::Diverged => "diverged",
        Relation::Same | Relation::Ahead => "conflict",
    };
    Failure::new(
        outcome,
        EXIT_MOVED,
        "the hosted branch moved; integrate it through git and push again",
    )
    .with("local", json!(local))
    .with("remote", json!(current))
    .with("relation", json!(relation.as_str()))
}

struct Branch {
    name: String,
    ref_name: String,
    head: String,
}

fn settle(
    workspace: &Workspace,
    remote: &Remote<'_>,
    branch: &Branch,
    current: Option<&str>,
    dry_run: bool,
) -> Result<Relation> {
    let store = workspace.store();
    let fetched = match current {
        Some(value) => Some(fetch(remote, &store, value)?),
        None => None,
    };
    let _publication = (!dry_run).then(|| hold_publication(&store)).transpose()?;
    let relation = match &fetched {
        Some(fetched) if dry_run => {
            let extra: BTreeMap<&str, &Object> = fetched
                .closure
                .objects
                .iter()
                .map(|found| (found.name.as_str(), found))
                .collect();
            let mut local = local_loader(&store);
            relate(
                Some(&branch.head),
                current,
                &mut |name| match extra.get(name) {
                    Some(found) => Ok(Some(found.envelope.clone())),
                    None => local(name),
                },
            )?
        }
        _ => {
            if let Some(fetched) = &fetched {
                publish(&store, fetched)?;
            }
            relate(Some(&branch.head), current, &mut local_loader(&store))?
        }
    };
    if !dry_run && relation != Relation::Ahead {
        workspace.write_sync_state(&branch.name, Some(&branch.head), current, relation.as_str())?;
    }
    Ok(relation)
}

fn module_names(closure: &Closure) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    let mut states = BTreeMap::new();
    for found in &closure.objects {
        let Ok(value) = found.value() else { continue };
        match found.kind {
            ObjectKind::Snapshot => {
                for (module, entry) in value["root"].as_object().into_iter().flatten() {
                    if let Some(state) = entry["moduleState"].as_str() {
                        states.insert(state.to_string(), module.clone());
                    }
                }
            }
            ObjectKind::ModuleState => {
                if let (Some(module), Some(prompt)) =
                    (value["module"].as_str(), value["prompt"].as_str())
                {
                    names.insert(prompt.to_string(), module.to_string());
                }
            }
            _ => {}
        }
    }
    for found in closure
        .objects
        .iter()
        .filter(|found| states.contains_key(&found.name))
    {
        if let Ok(value) = found.value() {
            if let Some(prompt) = value["promptBlob"].as_str() {
                names.insert(prompt.to_string(), states[&found.name].clone());
            }
        }
    }
    names
}

fn finding(filter: &Filter, found: &Object, modules: &BTreeMap<String, String>) -> Option<Value> {
    let rules = scan(filter, found.payload());
    (!rules.is_empty()).then(|| {
        let mut entry = json!({"object": found.name, "kind": found.kind.as_wire(), "rules": rules});
        if let Some(module) = modules.get(&found.name) {
            entry["module"] = json!(module);
        }
        entry
    })
}

fn text_finding(filter: &Filter, label: &str, text: &str) -> Option<Value> {
    let rules = filter(text);
    (!rules.is_empty()).then(|| json!({"object": label, "kind": "request", "rules": rules}))
}

fn blocked(findings: Vec<Value>) -> Result<()> {
    if findings.is_empty() {
        return Ok(());
    }
    let named: Vec<String> = findings
        .iter()
        .map(|entry| {
            let module = entry["module"]
                .as_str()
                .map(|name| format!(" (module {name})"))
                .unwrap_or_default();
            format!("{}{module}", entry["object"].as_str().unwrap_or_default())
        })
        .collect();
    Err(Failure::new(
        "secret-detected",
        EXIT_SECRET,
        format!(
            "the secret filter matched {}; nothing was sent",
            named.join(", ")
        ),
    )
    .with("findings", Value::Array(findings)))
}

fn within_limit(found: &Object) -> Result<()> {
    if found.envelope.len() <= MAX_OBJECT_BYTES {
        return Ok(());
    }
    Err(Failure::new(
        "resource-limit",
        EXIT_RESOURCE_LIMIT,
        format!(
            "object {} is larger than the {MAX_OBJECT_BYTES} byte limit",
            found.name
        ),
    )
    .with("object", json!(found.name)))
}

fn promised_by(closure: &Closure, holds: impl Fn(&str) -> bool) -> BTreeSet<String> {
    closure
        .promised
        .iter()
        .filter(|(holder, _)| holds(holder))
        .flat_map(|(_, names)| names.clone())
        .collect()
}

fn forbidden(failure: &Failure) -> bool {
    failure.extra.get("serverOutcome") == Some(&json!("forbidden"))
}

fn send_record(remote: &Remote<'_>, object: &Object, own: &BTreeSet<String>) -> Result<bool> {
    let relayed = object.kind == ObjectKind::Decision && !own.contains(&object.name);
    let put = if relayed {
        remote.relay(object)
    } else {
        remote.put(object)
    };
    match put {
        Err(failure) if forbidden(&failure) => Ok(false),
        put => put.map(|()| true),
    }
}

fn proposal_ref(id: &str) -> String {
    format!("proposals/{id}")
}

fn pending_uploads<'a>(plan: &'a Plan, refs: &BTreeMap<String, String>) -> Vec<&'a Proposal> {
    plan.pending
        .iter()
        .filter(|proposal| refs.get(&proposal_ref(&proposal.id)) != Some(&proposal.object.name))
        .collect()
}

fn push_proposal(
    remote: &Remote<'_>,
    proposal: &Proposal,
    hosted: Option<String>,
    promised: &[String],
) -> Result<&'static str> {
    for object in proposal.prompts.iter().chain([&proposal.object]) {
        match remote.put(object) {
            Err(failure) if forbidden(&failure) => {
                return Ok("decision-only");
            }
            put => put?,
        }
    }
    let ref_name = proposal_ref(&proposal.id);
    let next = proposal.object.name.clone();
    let decisions: Vec<String> = proposal
        .decisions
        .iter()
        .map(|decision| decision.name.clone())
        .collect();
    let closure: Vec<String> = std::iter::once(next.clone())
        .chain(decisions.clone())
        .collect();
    let mut expected = hosted;
    for _ in 0..2 {
        let body = cas_body(
            expected.as_deref(),
            Some(&next),
            &closure,
            promised,
            &decisions,
            REASON,
            None,
        );
        match remote.cas(&ref_name, &body)? {
            CasOutcome::Moved => return Ok("pushed"),
            CasOutcome::Conflict { current } if current.as_ref() == Some(&next) => {
                return Ok("up-to-date")
            }
            CasOutcome::Conflict { current } => expected = current,
        }
    }
    Ok("abandoned")
}

fn sync_proposals(
    remote: &Remote<'_>,
    plan: &Plan,
    refs: &BTreeMap<String, String>,
    promised: &[String],
) -> Result<Vec<Value>> {
    let mut done = Vec::new();
    for proposal in &plan.pending {
        let ref_name = proposal_ref(&proposal.id);
        let hosted = refs.get(&ref_name).cloned();
        let result = if hosted.as_ref() == Some(&proposal.object.name) {
            "up-to-date"
        } else {
            push_proposal(remote, proposal, hosted, promised)?
        };
        done.push(json!({"id": proposal.id, "ref": ref_name, "result": result}));
    }
    for (ids, rejected) in [(&plan.landed, false), (&plan.rejected, true)] {
        for id in ids {
            let ref_name = proposal_ref(id);
            let Some(value) = refs.get(&ref_name) else {
                continue;
            };
            let body = cas_body(Some(value), None, &[], &[], &[], REASON, None);
            let result = match remote.cas(&ref_name, &body) {
                Ok(CasOutcome::Moved) => "removed",
                Ok(CasOutcome::Conflict { .. }) => "abandoned",
                Err(failure) if rejected && forbidden(&failure) => "forbidden",
                Err(failure) => return Err(failure),
            };
            done.push(json!({"id": id, "ref": ref_name, "result": result}));
        }
    }
    Ok(done)
}

fn skipped(plan: &Plan) -> Vec<Value> {
    plan.skipped
        .iter()
        .map(|(id, reason)| json!({"id": id, "reason": reason}))
        .collect()
}

pub fn push(
    workspace: &Workspace,
    remote: &Remote<'_>,
    filter: &Filter,
    dry_run: bool,
) -> Result<(&'static str, Map<String, Value>)> {
    let name = workspace.branch()?;
    let store = workspace.store();
    let head = head_of(&store)?
        .ok_or_else(|| prerequisite("head", "there is no committed snapshot to push"))?;
    require_current(&head, &mut local_loader(&store))?;
    let branch = Branch {
        ref_name: format!("branches/{name}"),
        name,
        head,
    };
    let refs = remote.refs()?;
    let hosted = refs.get(&branch.ref_name).cloned();
    let behind_or_unknown = match &hosted {
        Some(current) if *current != branch.head => {
            !is_ancestor(current, &branch.head, &mut local_loader(&store))?
        }
        _ => false,
    };
    if behind_or_unknown {
        let relation = settle(workspace, remote, &branch, hosted.as_deref(), dry_run)?;
        if relation != Relation::Ahead {
            return Err(moved(relation, &branch.head, hosted.as_deref()));
        }
    }
    let moving = hosted.as_deref() != Some(branch.head.as_str());
    let plan = plan(workspace, &mut local_loader(&store))?;
    let listed = match &hosted {
        Some(_) => remote.ref_state(&branch.ref_name)?.1,
        None => Records::new(),
    };
    let held = records::local(workspace, &plan, &mut local_loader(&store))?;
    let mirrored = records::merged(&held, &listed);
    let changed_records = mirrored != listed && records::mirrorable(&mirrored);
    let pending = pending_uploads(&plan, &refs);
    let roots: Vec<String> = moving
        .then(|| branch.head.clone())
        .into_iter()
        .chain(pending.iter().map(|proposal| proposal.base.clone()))
        .collect();
    let closure = if roots.is_empty() {
        Closure::default()
    } else {
        walk(&roots, &mut local_loader(&store), Gaps::Fail)?
    };
    let known = if roots.is_empty() {
        BTreeSet::new()
    } else {
        let hosted_heads: Vec<String> = refs
            .iter()
            .filter(|(name, _)| name.starts_with("branches/"))
            .map(|(_, value)| value.clone())
            .collect();
        walk(&hosted_heads, &mut local_loader(&store), Gaps::Skip)?.names
    };
    let fresh: BTreeSet<&str> = closure
        .objects
        .iter()
        .filter(|found| !known.contains(&found.name))
        .map(|found| found.name.as_str())
        .collect();
    let landings = if moving {
        let held_by_ref: Vec<String> = match &hosted {
            Some(value) => vec![value.clone()],
            None => DEFAULT_BRANCHES
                .iter()
                .filter_map(|name| refs.get(*name).cloned())
                .collect(),
        };
        let held_by_ref = walk(&held_by_ref, &mut local_loader(&store), Gaps::Skip)?.names;
        landings(
            workspace,
            &closure,
            &held_by_ref,
            &known,
            &mut local_loader(&store),
        )?
    } else {
        Landings::default()
    };
    let remote_key = format!("{}/{}", remote.session.server, remote.project);
    let mut attested = workspace.attested().remove(&remote_key).unwrap_or_default();
    let own = workspace.own_decisions();
    let mut decided: BTreeMap<&str, &Object> = BTreeMap::new();
    for decision in plan
        .own
        .iter()
        .chain(&landings.decisions)
        .chain(pending.iter().flat_map(|proposal| &proposal.decisions))
    {
        let relayed_before =
            landings.carried.contains(&decision.name) && !own.contains(&decision.name);
        if !relayed_before && !attested.contains(&decision.name) {
            decided.insert(&decision.name, decision);
        }
    }
    let recorded: Vec<&Object> = if changed_records {
        held.objects.iter().collect()
    } else {
        Vec::new()
    };
    for decision in recorded.iter().filter(|object| {
        object.kind == ObjectKind::Decision
            && own.contains(&object.name)
            && !attested.contains(&object.name)
    }) {
        decided.insert(&decision.name, decision);
    }
    let modules = module_names(&closure);
    let mut findings: Vec<Value> = closure
        .objects
        .iter()
        .filter(|found| fresh.contains(found.name.as_str()))
        .filter_map(|found| finding(filter, found, &modules))
        .collect();
    findings.extend(
        pending
            .iter()
            .flat_map(|proposal| proposal.prompts.iter().chain([&proposal.object]))
            .chain(&landings.records)
            .chain(decided.values().copied())
            .chain(recorded.iter().copied().filter(|found| {
                !known.contains(&found.name)
                    && !listed.values().any(|names| names.contains(&found.name))
            }))
            .filter_map(|found| finding(filter, found, &modules)),
    );
    findings.extend(text_finding(filter, &branch.ref_name, &branch.ref_name));
    findings.extend(text_finding(filter, "reason", REASON));
    blocked(findings)?;
    if dry_run {
        let bytes: usize = closure
            .objects
            .iter()
            .filter(|found| fresh.contains(found.name.as_str()))
            .map(|found| found.envelope.len())
            .sum();
        let body = object(json!({
            "branch": branch.name,
            "ref": branch.ref_name,
            "from": hosted,
            "to": branch.head,
            "objects": fresh.len(),
            "bytes": bytes,
            "promised": promised_by(&closure, |name| fresh.contains(name)).len(),
            "proposals": pending.iter().map(|proposal| json!({"id": proposal.id, "value": proposal.object.name})).collect::<Vec<Value>>(),
            "skipped": skipped(&plan),
            "records": changed_records,
        }));
        return Ok(("dry-run", body));
    }
    let mut uploaded = 0;
    let mut uploaded_bytes = 0;
    let mut declared = 0;
    let mut unheld: Vec<String> = Vec::new();
    for (name, decision) in &decided {
        if own.contains(*name) {
            remote.put(decision)?;
            attested.insert((*name).to_string());
        } else {
            remote.relay(decision)?;
        }
    }
    if decided.keys().any(|name| own.contains(*name)) {
        workspace.write_attested(&remote_key, attested)?;
    }
    let mut mirroring = changed_records;
    if !closure.objects.is_empty() || changed_records {
        let candidates = promised_by(&closure, |_| true);
        let query: Vec<String> = closure
            .objects
            .iter()
            .map(|found| found.name.clone())
            .chain(candidates.iter().cloned())
            .chain(landings.records.iter().map(|record| record.name.clone()))
            .chain(recorded.iter().map(|object| object.name.clone()))
            .collect();
        blocked(
            text_finding(
                filter,
                "objects:missing",
                &String::from_utf8_lossy(&missing_body(&query).bytes),
            )
            .into_iter()
            .collect(),
        )?;
        let missing = remote.missing(&query)?;
        unheld = candidates
            .into_iter()
            .filter(|name| missing.contains(name))
            .take(MAX_HINTED)
            .collect();
        let upload: Vec<&Object> = closure
            .objects
            .iter()
            .filter(|found| missing.contains(&found.name))
            .collect();
        let mirrored_uploads: Vec<&Object> = recorded
            .iter()
            .copied()
            .filter(|object| {
                missing.contains(&object.name) && !decided.contains_key(object.name.as_str())
            })
            .collect();
        blocked(
            upload
                .iter()
                .chain(&mirrored_uploads)
                .filter(|found| !fresh.contains(found.name.as_str()))
                .filter_map(|found| finding(filter, found, &modules))
                .collect(),
        )?;
        upload
            .iter()
            .chain(&mirrored_uploads)
            .try_for_each(|found| within_limit(found))?;
        let uploading: BTreeSet<&str> = upload.iter().map(|found| found.name.as_str()).collect();
        let declare: Vec<String> = promised_by(&closure, |name| uploading.contains(name))
            .into_iter()
            .filter(|name| missing.contains(name))
            .take(MAX_HINTED)
            .collect();
        let approving: Vec<String> = landings
            .decisions
            .iter()
            .map(|decision| decision.name.clone())
            .take(MAX_HINTED)
            .collect();
        let mut sent: BTreeSet<&str> = BTreeSet::new();
        for object in &mirrored_uploads {
            if !send_record(remote, object, &own)? {
                mirroring = false;
                break;
            }
            sent.insert(object.name.as_str());
        }
        let swap = moving.then(|| {
            let mut names: Vec<String> = upload.iter().map(|found| found.name.clone()).collect();
            if names.len() > MAX_HINTED {
                names.clear();
            }
            if !names.contains(&branch.head) {
                names.push(branch.head.clone());
            }
            cas_body(
                hosted.as_deref(),
                Some(&branch.head),
                &names,
                &declare,
                &approving,
                REASON,
                mirroring.then_some(&mirrored),
            )
        });
        if let Some(body) = &swap {
            blocked(
                text_finding(
                    filter,
                    "compare-and-swap",
                    &String::from_utf8_lossy(&body.bytes),
                )
                .into_iter()
                .collect(),
            )?;
        }
        for found in &upload {
            remote.put(found)?;
            uploaded += 1;
            uploaded_bytes += found.envelope.len();
        }
        for record in landings.records.iter().filter(|record| {
            missing.contains(&record.name)
                && !uploading.contains(record.name.as_str())
                && !sent.contains(record.name.as_str())
        }) {
            remote.put(record)?;
        }
        if let Some(body) = swap {
            declared = declare.len();
            match remote.cas(&branch.ref_name, &body)? {
                CasOutcome::Moved => {}
                CasOutcome::Conflict { current } if current.as_ref() == Some(&branch.head) => {
                    mirroring = false;
                }
                CasOutcome::Conflict { current } => {
                    let relation = settle(workspace, remote, &branch, current.as_deref(), false)?;
                    return Err(moved(relation, &branch.head, current.as_deref()));
                }
            }
        } else if mirroring {
            let body = cas_body(
                Some(&branch.head),
                Some(&branch.head),
                &[],
                &[],
                &[],
                REASON,
                Some(&mirrored),
            );
            blocked(
                text_finding(
                    filter,
                    "compare-and-swap",
                    &String::from_utf8_lossy(&body.bytes),
                )
                .into_iter()
                .collect(),
            )?;
            match remote.cas(&branch.ref_name, &body) {
                Ok(CasOutcome::Moved) => {}
                Ok(CasOutcome::Conflict { .. }) => mirroring = false,
                Err(failure) if forbidden(&failure) => mirroring = false,
                Err(failure) => return Err(failure),
            }
        }
    }
    workspace.write_sync_state(&branch.name, Some(&branch.head), Some(&branch.head), "same")?;
    let proposals = sync_proposals(remote, &plan, &refs, &unheld)
        .map_err(|failure| failure.with("branchMoved", json!(moving)))?;
    let changed = moving
        || mirroring
        || proposals
            .iter()
            .any(|entry| entry["result"] == "pushed" || entry["result"] == "removed");
    let mut body = object(json!({
        "branch": branch.name,
        "ref": branch.ref_name,
        "from": hosted,
        "to": branch.head,
        "uploaded": uploaded,
        "uploadedBytes": uploaded_bytes,
        "promised": declared,
        "landings": landings.records.iter().filter(|record| record.kind == ObjectKind::Provenance).count(),
        "proposals": proposals,
        "skipped": skipped(&plan),
        "records": mirroring,
    }));
    if let Some(predicted) = remote.predicted_conflicts(&branch.name, &branch.head) {
        body.insert("predictedConflicts".to_string(), predicted);
    }
    Ok((if changed { "pushed" } else { "up-to-date" }, body))
}
