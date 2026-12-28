//! `napl remove`: the end of a module's tenancy, through the guarded door.
//!
//! Removal is the mirror of a commit and takes the same path: it derives
//! everything before any lock, then holds the module lock and the pointer lock
//! for one bounded critical section that publishes a snapshot without the
//! module's state and applies a fixed list of install steps. What it publishes
//! is an absence, so there is no candidate to ingest, no surface to extract, and
//! no receipt to reproduce; everything else is the commit path unchanged,
//! including which projections it may touch: exactly the leaving module's own
//! crate, never a crate whose states did not move.
//!
//! It removes tenancy and never history. The store is append-only: every prior
//! snapshot still names the module's states, and every read verb answers about
//! them exactly as it did before.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use napl_store::store_hash::ObjectKind;
use napl_store::store_tree::{TreeChange, FILE_MODE};
use napl_store::store_txn_core::{plan_install_steps, CommitMarker};
use serde_json::{json, Value};

use crate::commit::{recover, under_locks, CommitReport};
use crate::compile::{base_output_files, head_states};
use crate::disk::{self, Store};
use crate::error::{error, error_payload, OutcomeCode, Result};
use crate::objects::{
    event_hash, event_json, lineage_over, ownership_write_key, read_module_state, snapshot_hash,
    snapshot_json, state_write_key, transition_hash, transition_json, Footprint, ModuleState,
    Transition,
};
use crate::store_view::{get_blob, has_object, ObjectSource};
use crate::target::{
    builtin_target, crate_root_of, is_manifest_path, projection_owned_paths, TargetDef,
};
use crate::transaction::{
    change_path, held_by_others, leave_crate, takes_held, Change, PendingObject,
};
use crate::workspace::{apply_step, discover_sources};

/// The transition kind a removal records, so history never confuses the end of a
/// tenancy with a commit that installed something.
pub const MODULE_REMOVED: &str = "module-removed";

/// End a module's tenancy: publish a snapshot without its state, delete the
/// files it owned, re-derive the entry projection that named it, and close its
/// attribution record.
pub fn remove_module(workspace: &Path, target_name: &str, module: &str) -> CommitReport {
    match run(workspace, target_name, module) {
        Ok(payload) => CommitReport {
            outcome: OutcomeCode::Success,
            payload,
        },
        Err(err) => CommitReport {
            outcome: err.code,
            payload: error_payload(&err, false, false),
        },
    }
}

fn run(workspace: &Path, target_name: &str, module: &str) -> Result<Value> {
    let target = builtin_target(target_name)?;
    let store = disk::init(workspace)?;
    recover(&store)?;

    let head = store.head()?;
    let states = head_states(&store, head.as_deref())?;
    let key = (target.name.clone(), module.to_string());
    let Some(state_key) = states.get(&key).cloned() else {
        if let Some(payload) = crate::kinds::end_tenancy(workspace, &store, module)? {
            return Ok(payload);
        }
        return Err(error(
            OutcomeCode::MappingIntegrity,
            format!(
                "module {module:?} has no committed state for target {:?}, so there is no tenancy to end",
                target.name
            ),
        ));
    };

    let dependents = dependents_of(&store, workspace, &states, &target, module)?;
    if !dependents.is_empty() {
        return Err(error(
            OutcomeCode::InvalidCandidate,
            format!(
                "module {module:?} is depended on by {}, and a removal never leaves a committed module pointing at an absence; remove the dependents first",
                dependents.join(", ")
            ),
        ));
    }

    let state = read_module_state(&store, &state_key)?;
    let held = held_by_others(&store, &states, &key)?;
    let mut owned: BTreeMap<String, String> =
        base_output_files(&store, &state)?.into_iter().collect();
    let leaving = crate_root(&owned, &target);
    owned.retain(|path, _| !held.contains_key(path));
    let drifted = drifted_paths(workspace, &owned)?;
    if !drifted.is_empty() {
        return Err(error(
            OutcomeCode::BaseOutputChanged,
            format!(
                "module {module:?} has drifted from its committed state at {}, and what a removal removes is the committed module and never unseen edits",
                drifted.join(", ")
            ),
        ));
    }

    let plan = plan_changes(&target, leaving.as_deref(), module, &state, &owned);

    let transition = Transition {
        module: module.to_string(),
        target: target.name.clone(),
        input_key: state.input_key.clone().unwrap_or_default(),
        base_state_key: state_key.clone(),
        new_state: String::new(),
        receipt: String::new(),
        surface: String::new(),
        footprint: Footprint {
            read_set: vec![format!("base-state:{state_key}")],
            write_set: leaving
                .iter()
                .map(|root| ownership_write_key(root))
                .chain([state_write_key(&target.name, module)])
                .collect(),
            derived_projections: plan.projections.clone(),
            install_paths: plan.touched.clone(),
        },
        kind: Some(MODULE_REMOVED.to_string()),
        prompt: None,
    };
    let transition_id = transition_hash(&transition);
    let publication = disk::hold_publication(&store)?;
    publish_all(
        &store,
        &[json_pending(
            ObjectKind::Transition,
            &transition_json(&transition),
        )],
        &transition_id,
    )?;

    let mut payload = install(
        &store,
        workspace,
        &target,
        module,
        &state_key,
        &transition_id,
        leaving.as_deref(),
        &plan,
    )?;
    drop(publication);
    crate::porcelain::repack_if_loose(&store)?.record(&mut payload);
    Ok(payload)
}

/// Every committed module that declares a dependency on the one leaving.
///
/// The declaration that counts is the committed one, read off each state's own
/// prompt object, never the prompt file on disk: an uncommitted edit dropping a
/// `deps:` entry, or a deleted prompt file, would otherwise talk a removal past
/// the very refusal that protects the module still pointing at it. A state
/// recorded before prompt objects existed carries none, and only there does the
/// working tree answer, because committed truth is silent rather than wrong.
fn dependents_of(
    store: &Store,
    workspace: &Path,
    states: &BTreeMap<(String, String), String>,
    target: &TargetDef,
    module: &str,
) -> Result<Vec<String>> {
    let sources = discover_sources(workspace)?;
    let mut out: Vec<String> = Vec::new();
    for ((state_target, tenant), state_key) in states {
        if state_target != &target.name || tenant == module {
            continue;
        }
        let state = read_module_state(store, state_key)?;
        let declared = committed_deps(store, &state, tenant)?
            .or_else(|| {
                sources
                    .iter()
                    .find(|source| &source.module == tenant)
                    .map(|source| source.deps.clone())
            })
            .unwrap_or_default();
        if declared.iter().any(|dep| dep == module) {
            out.push(tenant.clone());
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// The dependencies a committed state's own prompt declares, or `None` when the
/// state names no prompt object and the store therefore holds no answer.
fn committed_deps(store: &Store, state: &ModuleState, module: &str) -> Result<Option<Vec<String>>> {
    let Some(object) = &state.prompt else {
        return Ok(None);
    };
    if !has_object(store, object) {
        return Ok(None);
    }
    let Ok(text) = crate::staging::committed_prompt(store, object, module) else {
        return Ok(None);
    };
    Ok(
        crate::source::parse_source(&format!("{module}.napl"), &text)
            .ok()
            .map(|parsed| parsed.deps),
    )
}

/// The owned paths whose working-tree bytes no longer match what was committed.
fn drifted_paths(workspace: &Path, owned: &BTreeMap<String, String>) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for (path, blob) in owned {
        let bytes = std::fs::read(workspace.join(path)).ok();
        if crate::attribution::code_drifted(Some(blob.as_str()), bytes.as_deref()) {
            out.push(path.clone());
        }
    }
    Ok(out)
}

/// The crate root the removed module's files sat under, read off the bytes
/// themselves through the target's own source directory. A module that gave its
/// files away holds none, and so leaves no crate.
fn crate_root(owned: &BTreeMap<String, String>, target: &TargetDef) -> Option<String> {
    owned
        .keys()
        .find_map(|path| crate_root_of(path, &target.source_dir))
}

/// What the removal knows before any lock is taken: which of the module's own
/// files leave, those another module holds staying, and which projection paths
/// its crate owns.
///
/// What those projections will *contain* is deliberately not here. Deriving an
/// entry file from states read outside the lock is exactly the parity break the
/// commit path does not have: another module could land in the same crate
/// between the derivation and the swap, and the snapshot would then name a
/// tenant the installed entry file never heard of. The content is derived inside
/// the critical section, from the states the lock read.
struct RemovalPlan {
    /// The module's own files, leaving.
    changes: Vec<TreeChange>,
    /// Every path the install touches, deletions and the entry file alike, for
    /// the footprint and the payload to report without either restating the
    /// other.
    touched: Vec<String>,
    /// The projection paths the leaving crate owns, which are a function of the
    /// target and the placement root and never of any state.
    projections: Vec<String>,
}

/// Derive what leaves: the module's own files, and its attribution record where
/// one was ever recorded.
fn plan_changes(
    target: &TargetDef,
    leaving: Option<&str>,
    module: &str,
    state: &ModuleState,
    owned: &BTreeMap<String, String>,
) -> RemovalPlan {
    let projections = leaving.map_or_else(Vec::new, |root| projection_owned_paths(target, root));
    let mut changes: Vec<TreeChange> = Vec::new();
    for (path, hash) in owned {
        if projections.iter().any(|p| p == path) || is_manifest_path(target, path) {
            continue;
        }
        changes.push(TreeChange::Removed {
            path: path.clone(),
            hash: hash.clone(),
            mode: FILE_MODE,
        });
    }
    if state.attribution.is_some() {
        changes.push(TreeChange::Removed {
            path: crate::attribution::view_path(module),
            hash: String::new(),
            mode: FILE_MODE,
        });
    }

    let mut touched: Vec<String> = changes.iter().map(|c| change_path(c).to_string()).collect();
    touched.extend(projections.iter().cloned());
    touched.sort();
    touched.dedup();

    RemovalPlan {
        changes,
        touched,
        projections,
    }
}

#[allow(clippy::too_many_arguments)]
fn install(
    store: &Store,
    workspace: &Path,
    target: &TargetDef,
    module: &str,
    state_key: &str,
    transition_id: &str,
    leaving: Option<&str>,
    plan: &RemovalPlan,
) -> Result<Value> {
    let mut removed = under_locks(store, &target.name, module, || {
        locked_remove(
            store,
            workspace,
            target,
            module,
            state_key,
            transition_id,
            leaving,
            plan,
        )
    })?;
    crate::interop::agents_block::refresh_after_landing(workspace, &mut removed);
    Ok(removed)
}

#[allow(clippy::too_many_arguments)]
fn locked_remove(
    store: &Store,
    workspace: &Path,
    target: &TargetDef,
    module: &str,
    state_key: &str,
    transition_id: &str,
    leaving: Option<&str>,
    plan: &RemovalPlan,
) -> Result<Value> {
    let head = store.head()?;
    let mut states = head_states(store, head.as_deref())?;
    let key = (target.name.clone(), module.to_string());
    if states.get(&key).map(String::as_str) != Some(state_key) {
        return Err(error(
            OutcomeCode::WriteConflict,
            format!("module {module:?} moved under this removal; re-run `napl remove {module}`"),
        ));
    }
    states.remove(&key);

    let parents: Vec<String> = match head.as_deref() {
        Some(snapshot) => vec![crate::objects::snapshot_event(store, snapshot)?],
        None => Vec::new(),
    };
    let event = event_hash(transition_id, &parents);
    let lineage = lineage_over(store, &Vec::from_iter(head.as_deref()))?;
    let snapshot = snapshot_hash(&event, &states, &lineage);

    let mut objects = vec![
        json_pending(ObjectKind::Event, &event_json(transition_id, &parents)),
        json_pending(
            ObjectKind::Snapshot,
            &snapshot_json(&event, &states, &lineage),
        ),
    ];

    let held = held_by_others(store, &states, &key)?;
    let mut changes: Vec<TreeChange> = plan
        .changes
        .iter()
        .filter(|change| !takes_held(change, &held))
        .cloned()
        .collect();
    let retired: Vec<String> = changes
        .iter()
        .filter_map(|change| match change {
            TreeChange::Removed { path, .. } => Some(path.clone()),
            _ => None,
        })
        .collect();
    let mut vacated = None;
    if let Some(root) = leaving {
        let departed = leave_crate(
            workspace,
            store,
            target,
            &states,
            root,
            &Change {
                written: &BTreeSet::new(),
                retired: &retired,
            },
        )?;
        changes.extend(departed.entry);
        objects.extend(departed.object);
        vacated = departed.emptied.then(|| root.to_string());
    }
    publish_all(store, &objects, transition_id)?;

    let steps = plan_install_steps(&changes);
    let marker = CommitMarker {
        domain: module.to_string(),
        owner: transition_id.to_string(),
        snapshot: snapshot.clone(),
        steps: steps.clone(),
    };
    disk::write_marker(store, &marker)?;
    disk::compare_and_set_head(store, head.as_deref(), &snapshot)?;
    for step in &steps {
        apply_step(workspace, step, &|hash| get_blob(store, hash))?;
    }
    disk::delete_marker(store, &snapshot)?;

    let deleted: Vec<String> = changes
        .iter()
        .filter_map(|change| match change {
            TreeChange::Removed { path, .. } => Some(path.clone()),
            _ => None,
        })
        .collect();

    Ok(json!({
        "blobsPublished": true,
        "contractVersion": crate::version::CONTRACT_VERSION,
        "deleted": deleted,
        "derivedProjections": plan.projections,
        "head": snapshot,
        "historyRetained": {
            "detail": "removal ends a tenancy and never history: every prior snapshot still names this module's states, and every read verb answers about them unchanged",
            "lastState": state_key,
        },
        "kind": MODULE_REMOVED,
        "module": module,
        "outcome": "success",
        "provenancePublished": true,
        "readyToDelete": ready_to_delete(workspace, module, vacated),
        "semanticStatePublished": true,
        "target": target.name,
        "transition": transition_id,
    }))
}

/// What the user still owns after a removal, reported and never touched: the
/// module's prompt file, the manifest that may now carry a dependency nothing
/// needs, and, when the removal emptied a crate, the crate directory itself.
fn ready_to_delete(workspace: &Path, module: &str, vacated: Option<String>) -> Value {
    let prompt = crate::workspace::discover_sources(workspace)
        .ok()
        .and_then(|sources| {
            sources
                .iter()
                .find(|source| source.module == module)
                .map(|source| source.path.clone())
        });
    json!({
        "crate": vacated,
        "detail": "these are yours, like every manifest: removal reports them and touches neither",
        "manifest": "review the crate manifest for a dependency only the removed module needed",
        "prompt": prompt,
    })
}

fn publish_all(store: &Store, objects: &[PendingObject], owner: &str) -> Result<()> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for object in objects {
        if !seen.insert(object.name.as_str()) {
            continue;
        }
        disk::publish(store, object.kind, &object.payload, owner)?;
    }
    Ok(())
}

fn json_pending(kind: ObjectKind, value: &Value) -> PendingObject {
    let (name, payload) = crate::canon::hash_json(kind, value);
    PendingObject {
        name,
        kind,
        payload,
    }
}
