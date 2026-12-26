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
use crate::error::{error, OutcomeCode, Result};
use crate::evidence::{evidence_report, validate_all};
use crate::objects::{
    event_hash, event_json, lineage_over, module_state_hash, module_state_json, ownership_write_key,
    read_module_state, snapshot_hash, snapshot_json, state_write_key, transition_hash,
    transition_json, AttributionState, Footprint, ModuleState, Transition,
};
use crate::paths::is_under;
use crate::receipt::{receipt_json, receipt_semantic_hash, Receipt, RECEIPT_VERSION};
use crate::slice::CompileSlice;
use crate::source::SourceModule;
use crate::store_view::{flatten_tree, load_tree_objects, ObjectSource};
use crate::surface::{extract_surface, surface_hash, surface_json, SurfaceItem};
use crate::target::{
    derive_lib_projection, is_manifest_path, is_owned_path, placement_root, projection_owned_paths,
    target_def_hash, TargetDef,
};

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
    /// The derived projection: recomputed from the merged head, never reused.
    pub projection_path: String,
    pub projection_bytes: Vec<u8>,
    pub objects: Vec<PendingObject>,
    pub rebased: bool,
}

/// Check a candidate against its module's placement and allowed outputs.
pub fn check_candidate_shape(
    target: &TargetDef,
    root: &str,
    candidate: &Candidate,
) -> Result<()> {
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
            format!("receiptVersion {} is not supported", receipt.receipt_version),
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
        return Err(mismatch("sliceHash", &receipt.slice_hash, &slice.slice_hash));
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
    states.insert(key, derived.new_state_key.clone());

    let parents: Vec<String> = match head {
        Some(snapshot) => vec![crate::objects::snapshot_event(source, snapshot)?],
        None => Vec::new(),
    };
    let event = event_hash(&derived.transition_id, &parents);
    let lineage = lineage_over(source, &Vec::from_iter(head))?;
    let snapshot = snapshot_hash(&event, &states, &lineage);

    let mut objects = vec![
        json_object(ObjectKind::Event, &event_json(&derived.transition_id, &parents)),
        json_object(ObjectKind::Snapshot, &snapshot_json(&event, &states, &lineage)),
    ];

    let (mut crate_files, mut providers) = crate_module_facts(source, target, &states, root)?;
    let mut trees: BTreeMap<String, Tree> = BTreeMap::new();
    let previous_root = load_tree_objects(source, &previous.output_tree, &mut trees)
        .ok()
        .map(|()| previous.output_tree.clone());
    let retired: Vec<String> = match &previous_root {
        Some(tree) => flatten_tree(source, tree)?.into_keys().collect(),
        None => Vec::new(),
    };
    let leaver = Leaver {
        module: "",
        files: &retired,
    };
    keep_unrecorded(
        workspace,
        target,
        root,
        &states,
        &leaver,
        &mut crate_files,
        &mut providers,
    )?;
    let (projection_path, projection_bytes) =
        derive_lib_projection(target, root, &crate_files, &providers);
    objects.push(blob_object(&projection_bytes));
    let lib_path = projection_path.clone();
    let lib_bytes = projection_bytes.clone();
    let crate_projections = projection_owned_paths(target, root);

    for (name, tree) in &candidate.tree_objects {
        trees.insert(name.clone(), tree.clone());
    }
    let mut changes: Vec<TreeChange> = diff_trees(
        previous_root.as_deref(),
        Some(&candidate.tree_hash),
        &trees,
    )
    .map_err(|e| {
        error(
            OutcomeCode::StoreIntegrity,
            format!("cannot diff the module's owned output: {e}"),
        )
    })?
    .into_iter()
    .filter(|change| !crate_projections.iter().any(|p| p == change_path(change)))
    .filter(|change| !is_manifest_path(target, change_path(change)))
    .collect();
    changes.push(TreeChange::Added {
        path: lib_path.clone(),
        hash: napl_store::store_hash::object_name(ObjectKind::Blob, &lib_bytes),
        mode: FILE_MODE,
    });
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
        projection_path,
        projection_bytes,
        objects,
        rebased: head != base_snapshot,
    })
}

/// The path a tree change touches, regardless of its variant.
fn change_path(change: &TreeChange) -> &str {
    match change {
        TreeChange::Added { path, .. } => path,
        TreeChange::Removed { path, .. } => path,
        TreeChange::Modified { path, .. } => path,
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

/// What a change takes out of a crate: the module leaving the store, if one is,
/// and the files the change retires.
pub(crate) struct Leaver<'a> {
    pub(crate) module: &'a str,
    pub(crate) files: &'a [String],
}

/// Add to a crate's facts the entry-file declarations the store cannot know yet.
///
/// While a prompt of the crate has no committed module, a `pub mod` line already
/// in the entry file is kept, with its command table line, when its source file
/// is on disk and the change being derived does not retire it. A line no such
/// prompt could own, or whose file is gone, is dropped as before.
pub(crate) fn keep_unrecorded(
    workspace: &Path,
    target: &TargetDef,
    root: &str,
    states: &BTreeMap<(String, String), String>,
    leaver: &Leaver,
    files: &mut Vec<String>,
    providers: &mut Vec<String>,
) -> Result<()> {
    let Some(entry) = projection_owned_paths(target, root).into_iter().next() else {
        return Ok(());
    };
    let Ok(current) = std::fs::read_to_string(workspace.join(entry)) else {
        return Ok(());
    };
    let src_root = crate::paths::join_root(root, &target.source_dir);
    let extension = &target.source_extension;
    let spellings = |stem: &str| {
        [
            format!("{src_root}/{stem}.{extension}"),
            format!("{src_root}/{stem}/mod.{extension}"),
        ]
    };
    let undeclared: Vec<(String, String)> = current
        .lines()
        .filter_map(|line| line.trim().strip_prefix("pub mod ")?.strip_suffix(';'))
        .filter(|stem| {
            let file = format!("{src_root}/{stem}.{extension}");
            let below = format!("{src_root}/{stem}/");
            !files
                .iter()
                .chain(leaver.files)
                .any(|path| *path == file || path.starts_with(&below))
        })
        .filter_map(|stem| {
            spellings(stem)
                .into_iter()
                .find(|path| workspace.join(path).is_file())
                .map(|path| (stem.to_string(), path))
        })
        .collect();
    if undeclared.is_empty() {
        return Ok(());
    }
    let unrecorded = crate::workspace::discover_sources(workspace)?
        .iter()
        .any(|source| {
            source.module != leaver.module
                && placement_root(source) == root
                && source.targets.contains(&target.name)
                && !states.contains_key(&(target.name.clone(), source.module.clone()))
        });
    if !unrecorded {
        return Ok(());
    }
    for (stem, path) in undeclared {
        if current.contains(&format!("crate::{stem}::commands()")) {
            providers.push(stem);
        }
        files.push(path);
    }
    Ok(())
}

/// The canonical success payload of a commit.
pub fn success_payload(derived: &DerivedCommit, accepted: &Accepted) -> Value {
    json!({
        "attribution": derived.attribution_status,
        "blobsPublished": true,
        "contractVersion": crate::version::CONTRACT_VERSION,
        "derivedProjections": [accepted.projection_path.clone()],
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
    })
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
