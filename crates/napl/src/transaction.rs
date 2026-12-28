//! The commit transaction, up to but not including the syscalls.
//!
//! Everything the pipeline decides lives here: what the candidate is allowed to
//! contain, whether the receipt reproduces, what surface the candidate records,
//! what transition that derives, and which install steps materialize it. The
//! binary supplies the bytes and performs the writes; it makes no decision of
//! its own.
//!
//! The ordering is the contract's ordering, and it is what makes the critical
//! section bounded: ingest, verify, extract, derive, and plan all happen before
//! any lock is taken, so the locked region only rechecks the footprint and swaps
//! pointers, bounded by the transition's file count and hashing nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use napl_store::store_hash::ObjectKind;
use napl_store::store_tree::{diff_trees, Tree, TreeChange, FILE_MODE};
use napl_store::store_txn_core::{plan_install_steps, InstallStep};
use serde_json::{json, Value};

use crate::candidate::Candidate;
use crate::canon::{hash_json, is_object_name};
use crate::compile::{base_output_files, head_states, read_surface_items, slice_at, state_of};
use crate::error::{error, error_with, OutcomeCode, Result};
use crate::evidence::{evidence_report, validate_all};
use crate::objects::{
    event_hash, event_json, lineage_over, module_state_hash, module_state_json,
    ownership_write_key, read_module_state, snapshot_hash, snapshot_json, state_write_key,
    transition_hash, transition_json, AttributionState, Footprint, ModuleState, Transition,
};
use crate::paths::{is_under, join_root, normalize_path_key};
use crate::receipt::{receipt_json, receipt_semantic_hash, Receipt, RECEIPT_VERSION};
use crate::slice::CompileSlice;
use crate::source::SourceModule;
use crate::store_view::{flatten_tree, load_tree_objects, ObjectSource};
use crate::surface::{extract_surface, surface_hash, surface_json, SurfaceItem};
use crate::target::{
    crate_root_of, is_manifest_path, is_owned_path, project_lib, projection_owned_paths,
    target_def_hash, TargetDef,
};
use crate::workspace::vanished;

/// One object the transaction wants published, kind and payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingObject {
    pub name: String,
    pub kind: ObjectKind,
    pub payload: Vec<u8>,
}

/// Everything a commit derived, ready to be applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedCommit {
    pub transition: Transition,
    pub transition_id: String,
    pub new_state_key: String,
    pub surface_hash: String,
    pub surface_items: Vec<SurfaceItem>,
    /// The recorded receipt object, provenance included. Distinct from the
    /// transition's `receipt`, which names the semantic body alone.
    pub receipt_object: String,
    /// The verdict on every evidence item the receipt carried. Provenance: it is
    /// reported, and it changes nothing about what installs.
    pub evidence: Value,
    /// Blobs and provenance, published before the critical section.
    pub objects: Vec<PendingObject>,
    /// The attribution view to materialize and the record it points at, present
    /// when the commit carried an attribution update. The record blob is already
    /// among `objects`; the install writes the view from it.
    pub attribution_install: Option<(String, String)>,
    /// How the commit left the module's attribution: `fresh`, `stale`, or
    /// `absent`.
    pub attribution_status: String,
}

/// An attribution update that has already been proven and prepared for install.
///
/// The caller builds it once, validating the claims and computing the record
/// identity, so the transaction only has to record it and the install only has
/// to materialize it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltAttribution {
    pub state: AttributionState,
    pub yaml: Vec<u8>,
    pub view_path: String,
}

/// The state the accepted transition writes, plus how to materialize it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted {
    pub snapshot: String,
    pub event: String,
    pub steps: Vec<InstallStep>,
    /// The derived projections written or taken away: recomputed from the merged
    /// head, never reused.
    pub projections: Vec<String>,
    /// The crate this change moved the module out of and left empty.
    pub vacated: Option<String>,
    pub objects: Vec<PendingObject>,
    pub rebased: bool,
}

/// Check a candidate against its module's placement and allowed outputs.
pub fn check_candidate_shape(target: &TargetDef, root: &str, candidate: &Candidate) -> Result<()> {
    if candidate.manifest.is_empty() {
        return Err(error(OutcomeCode::InvalidCandidate, "candidate is empty"));
    }
    let projections = projection_owned_paths(target, root);
    for path in candidate.manifest.keys() {
        if is_manifest_path(target, path) {
            return Err(error(
                OutcomeCode::InvalidCandidate,
                format!("candidate path {path:?} is a user-owned manifest and cannot be a module output"),
            ));
        }
        if !is_under(path, root) {
            return Err(error(
                OutcomeCode::InvalidCandidate,
                format!("candidate path {path:?} is outside the placement root {root:?}"),
            ));
        }
        if projections.iter().any(|p| p == path) {
            return Err(error(
                OutcomeCode::InvalidCandidate,
                format!("candidate path {path:?} is a derived projection and cannot be owned"),
            ));
        }
        if !is_owned_path(target, root, path) {
            return Err(error(
                OutcomeCode::InvalidCandidate,
                format!("candidate path {path:?} is not an allowed output for the crate {root:?}"),
            ));
        }
    }
    Ok(())
}

/// The recorded states other than `own` that hold each committed path.
pub(crate) fn held_by_others(
    source: &dyn ObjectSource,
    states: &BTreeMap<(String, String), String>,
    own: &(String, String),
) -> Result<BTreeMap<String, Vec<(String, String)>>> {
    let mut out: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (key, state_key) in states {
        if key == own {
            continue;
        }
        let state = read_module_state(source, state_key)?;
        for (path, _hash) in base_output_files(source, &state)? {
            out.entry(path).or_default().push(key.clone());
        }
    }
    Ok(out)
}

/// A candidate path that other recorded modules hold and this module does not,
/// with each of them as its target and name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Taken {
    pub(crate) path: String,
    pub(crate) owners: Vec<(String, String)>,
}

/// The paths of a candidate that would give a file a second owner. A path this
/// module's committed state holds already is not one, however many hold it, and
/// two spellings that differ only in case name one file, as at ingest.
pub(crate) fn taken_paths<'a>(
    source: &dyn ObjectSource,
    states: &BTreeMap<(String, String), String>,
    own: &(String, String),
    paths: impl Iterator<Item = &'a String>,
) -> Result<Vec<Taken>> {
    let mine: BTreeSet<String> = match states.get(own) {
        Some(state_key) => base_output_files(source, &read_module_state(source, state_key)?)?
            .into_iter()
            .map(|(path, _)| normalize_path_key(&path))
            .collect(),
        None => BTreeSet::new(),
    };
    let mut held: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (path, owners) in held_by_others(source, states, own)? {
        held.entry(normalize_path_key(&path))
            .or_default()
            .extend(owners);
    }
    Ok(paths
        .filter_map(|path| {
            let key = normalize_path_key(path);
            let owners = held.get(&key).filter(|_| !mine.contains(&key))?;
            Some(Taken {
                path: path.clone(),
                owners: owners.clone(),
            })
        })
        .collect())
}

/// A module as a refusal names it to someone working on `target`.
pub(crate) fn owner_label(owner: &(String, String), target: &str) -> String {
    if owner.0 == target {
        format!("module {:?}", owner.1)
    } else {
        format!("module {:?} of target {}", owner.1, owner.0)
    }
}

/// The `--target` a command needs for a module of `target`, the default unsaid.
pub(crate) fn target_flag(target: &str) -> String {
    if target == "rust" {
        String::new()
    } else {
        format!(" --target {target}")
    }
}

/// The facts of a one-owner refusal.
pub(crate) fn taken_json(own: &(String, String), taken: &[Taken]) -> Value {
    json!({
        "heldPaths": taken
            .iter()
            .map(|one| json!({
                "heldBy": one
                    .owners
                    .iter()
                    .map(|(target, module)| json!({ "module": module, "target": target }))
                    .collect::<Vec<Value>>(),
                "path": one.path,
            }))
            .collect::<Vec<Value>>(),
        "module": own.1,
        "target": own.0,
    })
}

/// Refuse a candidate that would give a file a second owner, saying how to hand
/// it from one module to the other with the file kept.
pub(crate) fn check_one_owner<'a>(
    source: &dyn ObjectSource,
    states: &BTreeMap<(String, String), String>,
    target: &str,
    module: &str,
    paths: impl Iterator<Item = &'a String>,
) -> Result<()> {
    let own = (target.to_string(), module.to_string());
    let taken = taken_paths(source, states, &own, paths)?;
    if taken.is_empty() {
        return Ok(());
    }
    let mut listed: Vec<String> = Vec::new();
    let mut moved: BTreeMap<&(String, String), Vec<&str>> = BTreeMap::new();
    for one in &taken {
        let owners: Vec<String> = one
            .owners
            .iter()
            .map(|owner| owner_label(owner, target))
            .collect();
        listed.push(format!(
            "{:?} is held by {}",
            one.path,
            owners.join(" and ")
        ));
        for owner in &one.owners {
            moved.entry(owner).or_default().push(&one.path);
        }
    }
    let mut releases: Vec<String> = Vec::new();
    for (owner, paths) in moved {
        let held = match states.get(owner) {
            Some(state_key) => {
                base_output_files(source, &read_module_state(source, state_key)?)?.len()
            }
            None => 0,
        };
        let (name, flag) = (&owner.1, target_flag(&owner.0));
        releases.push(if held == paths.len() {
            format!("run `napl remove {name}{flag}`")
        } else {
            format!(
                "run `napl add {} --module {name}{flag}` and `napl commit`",
                paths.join(" ")
            )
        });
    }
    Err(error_with(
        OutcomeCode::InvalidCandidate,
        format!(
            "module {module:?} may not take a file another recorded module holds, since a file has one owner: {}. To hand over and keep the bytes, move each named file out of `src`, {}, move it back, and stage module {module:?} again. Where `add` lists claims on a moved file, answer them with --attribution, or pass --no-verify, which records that module with no claims",
            listed.join("; "),
            releases.join(", then ")
        ),
        taken_json(&own, &taken),
    ))
}

/// Verify a receipt against independently recomputed identities.
pub fn verify_receipt(
    source: &dyn ObjectSource,
    sources: &[SourceModule],
    receipt: &Receipt,
    candidate: &Candidate,
) -> Result<CompileSlice> {
    if receipt.receipt_version != RECEIPT_VERSION {
        return Err(error(
            OutcomeCode::UnsupportedVersion,
            format!(
                "receiptVersion {} is not supported",
                receipt.receipt_version
            ),
        ));
    }
    if receipt.candidate_tree_hash != candidate.tree_hash {
        return Err(error(
            OutcomeCode::InvalidReceipt,
            format!(
                "candidateTreeHash {} does not match the ingested candidate {}",
                receipt.candidate_tree_hash, candidate.tree_hash
            ),
        ));
    }
    if receipt.output_manifest != candidate.manifest {
        return Err(error(
            OutcomeCode::InvalidReceipt,
            "outputManifest does not match the ingested candidate",
        ));
    }
    if !is_object_name(&receipt.base_workspace_hash) {
        return Err(error(
            OutcomeCode::InvalidReceipt,
            "baseWorkspaceHash is not an object name",
        ));
    }
    let slice = slice_at(
        source,
        sources,
        &receipt.target,
        &receipt.module,
        receipt.base_store_snapshot.as_deref(),
    )?;
    let mismatch = |field: &str, claimed: &str, recomputed: &str| {
        error(
            OutcomeCode::InvalidReceipt,
            format!("{field} {claimed} does not reproduce at the receipt's bases (recomputed {recomputed})"),
        )
    };
    if slice.slice_hash != receipt.slice_hash {
        return Err(mismatch(
            "sliceHash",
            &receipt.slice_hash,
            &slice.slice_hash,
        ));
    }
    if slice.input_key != receipt.input_key {
        return Err(mismatch("inputKey", &receipt.input_key, &slice.input_key));
    }
    if slice.base_state_key != receipt.base_state_key {
        return Err(mismatch(
            "baseStateKey",
            &receipt.base_state_key,
            &slice.base_state_key,
        ));
    }
    Ok(slice)
}

/// Extract the candidate's surface and derive the whole transition.
pub fn derive_commit(
    target: &TargetDef,
    root: &str,
    receipt: &Receipt,
    candidate: &Candidate,
    built: Option<&BuiltAttribution>,
    prompt: Option<String>,
    prompt_path: Option<String>,
) -> Result<DerivedCommit> {
    crate::surface::parse_gate(target, root, &candidate.files)?;
    let items = extract_surface(target, root, &candidate.files)?;
    if items != extract_surface(target, root, &candidate.files)? {
        return Err(error(
            OutcomeCode::MappingIntegrity,
            "surface extraction is not reproducible for this candidate",
        ));
    }
    let surface_value = surface_json(&receipt.module, &target.name, &items);
    let recorded_surface = surface_hash(&receipt.module, &target.name, &items);

    let new_state = ModuleState {
        module: receipt.module.clone(),
        target: target.name.clone(),
        input_key: Some(receipt.input_key.clone()),
        slice_hash: Some(receipt.slice_hash.clone()),
        surface_hash: recorded_surface.clone(),
        output_tree: candidate.tree_hash.clone(),
        attribution: built.map(|b| b.state.clone()),
        prompt,
        prompt_path,
    };
    let new_state_key = module_state_hash(&new_state);

    let mut read_set = vec![
        format!("input-key:{}", receipt.input_key),
        format!("base-state:{}", receipt.base_state_key),
        format!("target-def:{}", target_def_hash(target)),
    ];
    read_set.sort();
    let footprint = Footprint {
        read_set,
        write_set: vec![
            ownership_write_key(root),
            state_write_key(&target.name, &receipt.module),
        ],
        derived_projections: projection_owned_paths(target, root),
        install_paths: candidate.manifest.keys().cloned().collect(),
    };
    let transition = Transition {
        module: receipt.module.clone(),
        target: target.name.clone(),
        input_key: receipt.input_key.clone(),
        base_state_key: receipt.base_state_key.clone(),
        new_state: new_state_key.clone(),
        receipt: receipt_semantic_hash(receipt),
        surface: recorded_surface.clone(),
        footprint,
        kind: None,
        prompt: None,
    };
    let transition_id = transition_hash(&transition);

    let mut objects: Vec<PendingObject> = Vec::new();
    for bytes in candidate.files.values() {
        objects.push(blob_object(bytes));
    }
    for tree in candidate.tree_objects.values() {
        objects.push(json_object(ObjectKind::Tree, &tree_value(tree)));
    }
    objects.push(json_object(ObjectKind::Surface, &surface_value));
    objects.push(json_object(
        ObjectKind::ModuleState,
        &module_state_json(&new_state),
    ));
    objects.push(json_object(ObjectKind::Receipt, &receipt_json(receipt)));
    objects.push(json_object(
        ObjectKind::Receipt,
        &crate::receipt::receipt_semantic_json(receipt),
    ));
    objects.push(json_object(
        ObjectKind::TargetDef,
        &crate::target::target_def_json(target),
    ));
    objects.push(json_object(
        ObjectKind::Transition,
        &transition_json(&transition),
    ));

    let attribution_install = built.map(|b| {
        objects.push(blob_object(&b.yaml));
        (b.view_path.clone(), b.state.record.clone())
    });
    let attribution_status = match built {
        Some(b) if b.state.stale => "stale",
        Some(_) => "fresh",
        None => "absent",
    }
    .to_string();

    Ok(DerivedCommit {
        transition,
        transition_id,
        new_state_key,
        surface_hash: recorded_surface,
        surface_items: items,
        receipt_object: crate::receipt::receipt_hash(receipt),
        evidence: evidence_report(&validate_all(&receipt.evidence)),
        objects,
        attribution_install,
        attribution_status,
    })
}

/// Derive the new snapshot, the install steps, and the re-derived projection.
///
/// Called with the winning head already resolved, so a rebase and a
/// straight-line install go through exactly the same derivation and the
/// projection can never be carried across.
#[allow(clippy::too_many_arguments)]
pub fn accept(
    workspace: &Path,
    source: &dyn ObjectSource,
    target: &TargetDef,
    root: &str,
    candidate: &Candidate,
    derived: &DerivedCommit,
    head: Option<&str>,
    base_snapshot: Option<&str>,
) -> Result<Accepted> {
    let mut states = head_states(source, head)?;
    let key = (target.name.clone(), derived.transition.module.clone());
    let previous = state_of(source, &states, target, &derived.transition.module)?.0;
    states.insert(key.clone(), derived.new_state_key.clone());

    let parents: Vec<String> = match head {
        Some(snapshot) => vec![crate::objects::snapshot_event(source, snapshot)?],
        None => Vec::new(),
    };
    let event = event_hash(&derived.transition_id, &parents);
    let lineage = lineage_over(source, &Vec::from_iter(head))?;
    let snapshot = snapshot_hash(&event, &states, &lineage);

    let mut objects = vec![
        json_object(
            ObjectKind::Event,
            &event_json(&derived.transition_id, &parents),
        ),
        json_object(
            ObjectKind::Snapshot,
            &snapshot_json(&event, &states, &lineage),
        ),
    ];

    let (crate_files, providers) = crate_module_facts(source, target, &states, root)?;
    let mut trees: BTreeMap<String, Tree> = BTreeMap::new();
    let previous_root = load_tree_objects(source, &previous.output_tree, &mut trees)
        .ok()
        .map(|()| previous.output_tree.clone());
    let held = held_by_others(source, &states, &key)?;
    let retired: Vec<String> = match &previous_root {
        Some(tree) => flatten_tree(source, tree)?
            .into_keys()
            .filter(|path| !held.contains_key(path))
            .collect(),
        None => Vec::new(),
    };
    let written: BTreeSet<String> = candidate.manifest.keys().cloned().collect();
    let change = Change {
        written: &written,
        retired: &retired,
    };
    let crate_projections = projection_owned_paths(target, root);

    for (name, tree) in &candidate.tree_objects {
        trees.insert(name.clone(), tree.clone());
    }
    let mut changes: Vec<TreeChange> =
        diff_trees(previous_root.as_deref(), Some(&candidate.tree_hash), &trees)
            .map_err(|e| {
                error(
                    OutcomeCode::StoreIntegrity,
                    format!("cannot diff the module's owned output: {e}"),
                )
            })?
            .into_iter()
            .filter(|change| !crate_projections.iter().any(|p| p == change_path(change)))
            .filter(|change| !is_manifest_path(target, change_path(change)))
            .filter(|change| !takes_held(change, &held))
            .collect();
    let mut projections: Vec<String> = Vec::new();
    if let Some((path, bytes)) =
        project_entry(workspace, target, root, &crate_files, &providers, &change)?
    {
        changes.push(entry_written(&path, &bytes));
        objects.push(blob_object(&bytes));
        projections.push(path);
    }
    let mut vacated: Option<String> = None;
    let source_dir = join_root(root, &target.source_dir);
    let left: BTreeSet<String> = retired
        .iter()
        .filter(|path| !is_under(path, &source_dir))
        .filter_map(|path| crate_root_of(path, &target.source_dir))
        .filter(|left| left != root)
        .collect();
    for root in left {
        let leaving = leave_crate(workspace, source, target, &states, &root, &change)?;
        if let Some(entry) = leaving.entry {
            projections.push(change_path(&entry).to_string());
            changes.push(entry);
        }
        objects.extend(leaving.object);
        if leaving.emptied {
            vacated = Some(root);
        }
    }
    if let Some((view_path, record)) = &derived.attribution_install {
        changes.push(TreeChange::Added {
            path: view_path.clone(),
            hash: record.clone(),
            mode: FILE_MODE,
        });
    }
    let steps = plan_install_steps(&changes);

    Ok(Accepted {
        snapshot,
        event,
        steps,
        projections,
        vacated,
        objects,
        rebased: head != base_snapshot,
    })
}

/// The path a tree change touches, regardless of its variant.
pub(crate) fn change_path(change: &TreeChange) -> &str {
    match change {
        TreeChange::Added { path, .. } => path,
        TreeChange::Removed { path, .. } => path,
        TreeChange::Modified { path, .. } => path,
    }
}

/// Whether a change would delete a file another recorded module holds.
pub(crate) fn takes_held(
    change: &TreeChange,
    held: &BTreeMap<String, Vec<(String, String)>>,
) -> bool {
    matches!(change, TreeChange::Removed { path, .. } if held.contains_key(path))
}

/// What a crate comes to when a module's files leave it.
pub(crate) struct Leaving {
    /// Its entry file written again, or taken away when nothing but white space
    /// is left of it. A target without an entry file has neither.
    pub(crate) entry: Option<TreeChange>,
    pub(crate) object: Option<PendingObject>,
    pub(crate) emptied: bool,
}

/// The crate a removal or a move takes a module out of, as the states that stay
/// derive it.
pub(crate) fn leave_crate(
    workspace: &Path,
    source: &dyn ObjectSource,
    target: &TargetDef,
    states: &BTreeMap<(String, String), String>,
    root: &str,
    change: &Change,
) -> Result<Leaving> {
    let (files, providers) = crate_module_facts(source, target, states, root)?;
    let Some((path, bytes)) = project_entry(workspace, target, root, &files, &providers, change)?
    else {
        let source_dir = join_root(root, &target.source_dir);
        let emptied = !held_by_others(source, states, &Default::default())?
            .keys()
            .any(|path| is_under(path, &source_dir));
        return Ok(Leaving {
            entry: None,
            object: None,
            emptied,
        });
    };
    Ok(if bytes.iter().all(u8::is_ascii_whitespace) {
        Leaving {
            entry: Some(TreeChange::Removed {
                path,
                hash: String::new(),
                mode: FILE_MODE,
            }),
            object: None,
            emptied: true,
        }
    } else {
        Leaving {
            entry: Some(entry_written(&path, &bytes)),
            object: Some(blob_object(&bytes)),
            emptied: false,
        }
    })
}

fn entry_written(path: &str, bytes: &[u8]) -> TreeChange {
    TreeChange::Added {
        path: path.to_string(),
        hash: napl_store::store_hash::object_name(ObjectKind::Blob, bytes),
        mode: FILE_MODE,
    }
}

/// The union of a crate's committed module file sets and the command-table
/// providers among them, read off the merged states.
///
/// A module belongs to the crate when its committed output places a file inside
/// the crate's source tree, since manifests are no longer owned and can no
/// longer mark membership. A module provides a command table when its recorded
/// surface exposes a nullary `commands` function; its file stem is the path the
/// registry aggregator calls.
pub(crate) fn crate_module_facts(
    source: &dyn ObjectSource,
    target: &TargetDef,
    states: &BTreeMap<(String, String), String>,
    root: &str,
) -> Result<(Vec<String>, Vec<String>)> {
    let src_root = crate::paths::join_root(root, &target.source_dir);
    let mut files: Vec<String> = Vec::new();
    let mut providers: Vec<String> = Vec::new();
    for ((state_target, _module), state_key) in states {
        if state_target != &target.name {
            continue;
        }
        let state = read_module_state(source, state_key)?;
        let owned = base_output_files(source, &state)?;
        if !owned.iter().any(|(path, _)| is_under(path, &src_root)) {
            continue;
        }
        for (path, _hash) in &owned {
            files.push(path.clone());
        }
        for item in read_surface_items(source, &state.surface_hash)? {
            if item.kind != "fn" {
                continue;
            }
            let Some(prefix) = item.path.strip_suffix("::commands") else {
                continue;
            };
            if !prefix.is_empty() && !prefix.contains(' ') {
                providers.push(prefix.to_string());
            }
        }
    }
    Ok((files, providers))
}

/// What a change writes and what it takes away, so that the entry file names
/// only what will be there.
pub(crate) struct Change<'a> {
    pub(crate) written: &'a BTreeSet<String>,
    pub(crate) retired: &'a [String],
}

/// The entry file of a crate after a change: what napl derives, written into the
/// file that is on disk. A target without an entry file has none.
pub(crate) fn project_entry(
    workspace: &Path,
    target: &TargetDef,
    root: &str,
    files: &[String],
    providers: &[String],
    change: &Change,
) -> Result<Option<(String, Vec<u8>)>> {
    let Some(entry) = projection_owned_paths(target, root).into_iter().next() else {
        return Ok(None);
    };
    let full = workspace.join(&entry);
    let current = match std::fs::read(&full) {
        Ok(bytes) => Some(String::from_utf8(bytes).map_err(|_| {
            error(
                OutcomeCode::InvalidCandidate,
                format!("{entry:?} is not valid UTF-8, so napl cannot keep its lines; fix the file and run the command again"),
            )
        })?),
        Err(e) if vanished(&e) => None,
        Err(e) => return Err(crate::disk::io(&full, &e)),
    };
    let source_dir = join_root(root, &target.source_dir);
    let extension = &target.source_extension;
    let has_source = |stem: &str| -> Result<bool> {
        for path in [
            format!("{source_dir}/{stem}.{extension}"),
            format!("{source_dir}/{stem}/mod.{extension}"),
        ] {
            if change.written.contains(&path) {
                return Ok(true);
            }
            if change.retired.contains(&path) {
                continue;
            }
            let full = workspace.join(&path);
            match std::fs::metadata(&full) {
                Ok(found) if found.is_file() => return Ok(true),
                Ok(_) => {}
                Err(e) if vanished(&e) => {}
                Err(e) => return Err(crate::disk::io(&full, &e)),
            }
        }
        Ok(false)
    };
    project_lib(
        target,
        root,
        current.as_deref(),
        files,
        providers,
        &has_source,
    )
    .map(Some)
}

/// The canonical success payload of a commit.
pub fn success_payload(derived: &DerivedCommit, accepted: &Accepted) -> Value {
    let mut payload = json!({
        "attribution": derived.attribution_status,
        "blobsPublished": true,
        "contractVersion": crate::version::CONTRACT_VERSION,
        "derivedProjections": accepted.projections,
        "evidence": derived.evidence,
        "head": accepted.snapshot,
        "installed": derived.transition.footprint.install_paths,
        "outcome": "success",
        "provenancePublished": true,
        "rebased": accepted.rebased,
        "receipt": derived.receipt_object,
        "semanticStatePublished": true,
        "surfaceHash": derived.surface_hash,
        "transition": derived.transition_id,
    });
    if let Some(root) = &accepted.vacated {
        payload["readyToDelete"] = json!({
            "crate": root,
            "detail": "these are yours, like every manifest: the move reports them and touches neither",
            "manifest": "review the crate manifest for a dependency only the moved module needed",
        });
    }
    payload
}

/// The union of write sets committed between `base` and `head`.
pub fn intervening_write_set(
    source: &dyn ObjectSource,
    head: Option<&str>,
    base: Option<&str>,
) -> Result<BTreeSet<String>> {
    let Some(head) = head else {
        return Ok(BTreeSet::new());
    };
    let head_event = crate::objects::snapshot_event(source, head)?;
    let migrations = crate::objects::snapshot_migrations(source, head)?;
    let base_event = match base {
        Some(snapshot) => Some(crate::objects::snapshot_event(source, snapshot)?),
        None => None,
    };
    let mut out: BTreeSet<String> = BTreeSet::new();
    for event in crate::objects::walk_events(source, &head_event, base_event.as_deref())? {
        let transition = crate::objects::event_transition(source, &event)?;
        if !migrations.contains(&transition) {
            out.extend(crate::objects::transition_write_set(source, &transition)?);
        }
    }
    Ok(out)
}

fn blob_object(bytes: &[u8]) -> PendingObject {
    PendingObject {
        name: napl_store::store_hash::object_name(ObjectKind::Blob, bytes),
        kind: ObjectKind::Blob,
        payload: bytes.to_vec(),
    }
}

fn json_object(kind: ObjectKind, value: &Value) -> PendingObject {
    let (name, payload) = hash_json(kind, value);
    PendingObject {
        name,
        kind,
        payload,
    }
}

fn tree_value(tree: &Tree) -> Value {
    serde_json::to_value(tree).expect("a tree always serializes")
}
