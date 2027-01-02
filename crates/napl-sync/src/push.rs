use std::collections::{BTreeMap, BTreeSet};

use napl_store::store_hash::ObjectKind;
use serde_json::{json, Map, Value};

use crate::closure::{head_of, is_ancestor, local_loader, relate, walk, Closure, Gaps, Relation};
use crate::contract::require_current;
use crate::filter::{scan, Filter};
use crate::http::Payload;
use crate::known::{knowledge, AtHand, Evidence};
use crate::landings::{landings, Landings};
use crate::objects::{Object, MAX_OBJECT_BYTES};
use crate::outcome::{
    object, prerequisite, Failure, Result, EXIT_MOVED, EXIT_RESOURCE_LIMIT, EXIT_SECRET,
};
use crate::proposals::{plan, Plan, Proposal};
use crate::pull::{fetch, hold_publication, publish};
use crate::records::{self, Records};
use crate::remote::{cas_body, missing_body, CasOutcome, Listing, Parcel, Remote};
use crate::repair::Repair;
use crate::upload::{forbidden, Uploads};
use crate::workspace::Workspace;

const REASON: &str = "napl-sync push";
const MAX_HINTED: usize = 25_000;
const DEFAULT_BRANCHES: [&str; 2] = ["branches/main", "branches/master"];

type Swap<'a> = dyn FnMut(&str, &Payload) -> Result<CasOutcome> + 'a;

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

pub(crate) fn finding(
    filter: &Filter,
    found: &Object,
    modules: &BTreeMap<String, String>,
) -> Option<Value> {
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
    refusal(findings, "nothing was sent")
}

pub(crate) fn refusal(findings: Vec<Value>, unsent: &str) -> Result<()> {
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
        format!("the secret filter matched {}; {unsent}", named.join(", ")),
    )
    .with("findings", Value::Array(findings)))
}

pub(crate) fn within_limit(found: &Object) -> Result<()> {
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

pub(crate) fn relayed(object: &Object, own: &BTreeSet<String>) -> bool {
    object.kind == ObjectKind::Decision && !own.contains(&object.name)
}

fn send_record(uploads: &Uploads<'_, '_>, object: &Object, own: &BTreeSet<String>) -> Result<bool> {
    match uploads.send(object, relayed(object, own)) {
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
    uploads: &Uploads<'_, '_>,
    swap: &mut Swap<'_>,
    proposal: &Proposal,
    hosted: Option<String>,
    promised: &[String],
) -> Result<&'static str> {
    for object in proposal.prompts.iter().chain([&proposal.object]) {
        match uploads.send(object, false) {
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
        match swap(&ref_name, &body)? {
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
    uploads: &Uploads<'_, '_>,
    swap: &mut Swap<'_>,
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
            push_proposal(uploads, swap, proposal, hosted, promised)?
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
            let result = match swap(&ref_name, &body) {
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
    recheck: bool,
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
    let Listing { refs, batch } = remote.refs()?;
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
    let roots: Vec<String> = (moving || recheck)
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
        .filter(|found| recheck || !known.contains(&found.name))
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
    let recorded: Vec<&Object> = if changed_records || recheck {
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
                recheck
                    || (!known.contains(&found.name)
                        && !listed.values().any(|names| names.contains(&found.name)))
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
    let remembered = workspace.verified().remove(&remote_key).unwrap_or_default();
    let mut missing = BTreeSet::new();
    let mut unheld: Vec<String> = Vec::new();
    let mut upload: Vec<&Object> = Vec::new();
    let mut mirrored_uploads: Vec<&Object> = Vec::new();
    let mut learned: Option<(BTreeSet<String>, Vec<String>)> = None;
    if !closure.objects.is_empty() || !recorded.is_empty() || changed_records {
        let at_hand: AtHand<'_> = closure
            .objects
            .iter()
            .chain(&landings.records)
            .chain(&held.objects)
            .map(|found| (found.name.as_str(), found))
            .collect();
        let listed_names: BTreeSet<String> = listed.values().flatten().cloned().collect();
        let nothing = BTreeSet::new();
        let server = knowledge(
            Evidence {
                hosted: refs.values().filter(|_| !recheck).cloned().collect(),
                listed: listed_names.iter().filter(|_| !recheck).cloned().collect(),
                remembered: if recheck { &nothing } else { &remembered },
                roots: roots.clone(),
                filed: mirrored.values().flatten().cloned().collect(),
            },
            &at_hand,
            &mut local_loader(&store),
        )?;
        let mut after = server.swapped;
        after.extend(listed_names);
        let candidates = promised_by(&closure, |holder| !server.reached.contains(holder));
        let objects = || {
            closure
                .objects
                .iter()
                .chain(&landings.records)
                .chain(recorded.iter().copied())
        };
        let mut asked = BTreeSet::new();
        let query: Vec<String> = objects()
            .map(|found| &found.name)
            .filter(|name| !server.held.contains(*name))
            .chain(
                candidates
                    .iter()
                    .filter(|name| !server.reached.contains(*name)),
            )
            .filter(|name| asked.insert(*name))
            .cloned()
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
        missing = remote.missing(&query)?;
        let confirmed = objects()
            .map(|found| &found.name)
            .filter(|name| asked.contains(*name) && !missing.contains(*name))
            .cloned()
            .collect();
        learned = Some((after, confirmed));
        unheld = candidates
            .into_iter()
            .filter(|name| missing.contains(name))
            .take(MAX_HINTED)
            .collect();
        upload = closure
            .objects
            .iter()
            .filter(|found| missing.contains(&found.name))
            .collect();
        mirrored_uploads = recorded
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
    }
    let uploading: BTreeSet<&str> = upload.iter().map(|found| found.name.as_str()).collect();
    let landing_uploads: Vec<&Object> = landings
        .records
        .iter()
        .filter(|record| {
            missing.contains(&record.name) && !uploading.contains(record.name.as_str())
        })
        .collect();
    let proposed: Vec<&Object> = pending
        .iter()
        .flat_map(|proposal| proposal.prompts.iter().chain([&proposal.object]))
        .collect();
    decided
        .values()
        .chain(&upload)
        .chain(&mirrored_uploads)
        .chain(&landing_uploads)
        .chain(&proposed)
        .try_for_each(|found| within_limit(found))?;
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
    let mut names: Vec<String> = upload.iter().map(|found| found.name.clone()).collect();
    if names.len() > MAX_HINTED {
        names.clear();
    }
    if !names.contains(&branch.head) {
        names.push(branch.head.clone());
    }
    let swap = |listed: Option<&Records>| {
        cas_body(
            hosted.as_deref(),
            Some(&branch.head),
            &names,
            &declare,
            &approving,
            REASON,
            listed,
        )
    };
    let records_alone = || {
        cas_body(
            Some(&branch.head),
            Some(&branch.head),
            &[],
            &[],
            &[],
            REASON,
            Some(&mirrored),
        )
    };
    let first_swap = match (moving, changed_records) {
        (true, _) => Some(swap(changed_records.then_some(&mirrored))),
        (false, true) => Some(records_alone()),
        (false, false) => None,
    };
    if let Some(body) = &first_swap {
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
    let parcels: Vec<Parcel<'_>> = decided
        .values()
        .chain(&mirrored_uploads)
        .map(|found| (*found, relayed(found, &own)))
        .chain(
            upload
                .iter()
                .chain(&landing_uploads)
                .chain(&proposed)
                .map(|found| (*found, false)),
        )
        .map(|(object, relayed)| Parcel { object, relayed })
        .collect();
    let uploads = Uploads::ahead(remote, batch, parcels)?;
    let refused = uploads.lost().and_then(|()| {
        decided
            .values()
            .try_for_each(|decision| uploads.send(decision, relayed(decision, &own)))
    });
    let newly: Vec<String> = decided
        .keys()
        .filter(|name| own.contains(**name) && uploads.accepted(name))
        .map(|name| (*name).to_string())
        .collect();
    if !newly.is_empty() {
        attested.extend(newly);
        workspace.write_attested(&remote_key, attested)?;
    }
    refused?;
    let repair = Repair {
        remote,
        batch,
        filter,
        own: &own,
        modules: &modules,
        store: &store,
        head: &branch.head,
        closure: &closure,
        beside: landings
            .records
            .iter()
            .chain(&landings.decisions)
            .chain(&held.objects)
            .chain(&plan.own)
            .chain(plan.pending.iter().flat_map(|proposal| {
                proposal
                    .prompts
                    .iter()
                    .chain([&proposal.object])
                    .chain(&proposal.decisions)
            }))
            .collect(),
    };
    let mut resent = BTreeSet::new();
    let mut swap_mending = |name: &str, body: &Payload| repair.swap(name, body, &mut resent);
    let mut uploaded = 0;
    let mut uploaded_bytes = 0;
    let mut declared = 0;
    let mut mirroring = changed_records;
    let mut sent: BTreeSet<&str> = BTreeSet::new();
    for object in &mirrored_uploads {
        if !send_record(&uploads, object, &own)? {
            mirroring = false;
            break;
        }
        sent.insert(object.name.as_str());
    }
    for found in &upload {
        uploads.send(found, false)?;
        uploaded += 1;
        uploaded_bytes += found.envelope.len();
    }
    for record in landing_uploads
        .iter()
        .filter(|record| !sent.contains(record.name.as_str()))
    {
        uploads.send(record, false)?;
    }
    if moving {
        declared = declare.len();
        let body = swap(mirroring.then_some(&mirrored));
        match swap_mending(&branch.ref_name, &body)? {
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
        match swap_mending(&branch.ref_name, &records_alone()) {
            Ok(CasOutcome::Moved) => {}
            Ok(CasOutcome::Conflict { .. }) => mirroring = false,
            Err(failure) if forbidden(&failure) => mirroring = false,
            Err(failure) => return Err(failure),
        }
    }
    workspace.write_sync_state(&branch.name, Some(&branch.head), Some(&branch.head), "same")?;
    let proposals = sync_proposals(&uploads, &mut swap_mending, &plan, &refs, &unheld)
        .map_err(|failure| failure.with("branchMoved", json!(moving)))?;
    for found in closure
        .objects
        .iter()
        .filter(|found| resent.contains(&found.name) && !uploading.contains(found.name.as_str()))
    {
        uploaded += 1;
        uploaded_bytes += found.envelope.len();
    }
    let rechecked = recheck && (uploaded > 0 || !sent.is_empty());
    if let Some((after, confirmed)) = learned {
        let mut verified = remembered.clone();
        verified.retain(|name| !missing.contains(name));
        verified.extend(confirmed);
        verified.extend(uploads.into_accepted());
        verified.extend(resent);
        verified.retain(|name| !after.contains(name));
        if verified != remembered {
            workspace.write_verified(&remote_key, verified)?;
        }
    }
    let changed = moving
        || rechecked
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
