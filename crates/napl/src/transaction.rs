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

use crate::attribution::{code_drifted, dropped_claim, view_path, Attribution};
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
use crate::store_view::{flatten_tree, get_blob, load_tree_objects, ObjectSource};
use crate::surface::{extract_surface, surface_hash, surface_json, SurfaceItem};
use crate::target::{
    builtin_target, crate_root_of, is_manifest_path, is_owned_path, project_lib,
    projection_owned_paths, target_def_hash, TargetDef,
};
use crate::trees::tree_of;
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
    /// Each file another module gave up to this one, as the answer says it.
    pub handed_over: Vec<Value>,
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

/// The other holders of each path, by the path's one spelling.
fn holders_by_key(
    source: &dyn ObjectSource,
    states: &BTreeMap<(String, String), String>,
    own: &(String, String),
) -> Result<BTreeMap<String, Vec<(String, String)>>> {
    let mut held: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (path, owners) in held_by_others(source, states, own)? {
        held.entry(normalize_path_key(&path))
            .or_default()
            .extend(owners);
    }
    Ok(held)
}

/// Each of these paths that another recorded module holds, with its holders.
pub(crate) fn holders_of<'a>(
    source: &dyn ObjectSource,
    states: &BTreeMap<(String, String), String>,
    own: &(String, String),
    paths: impl Iterator<Item = &'a String>,
) -> Result<Vec<Taken>> {
    let held = holders_by_key(source, states, own)?;
    Ok(paths
        .filter_map(|path| {
            Some(Taken {
                path: path.clone(),
                owners: held.get(&normalize_path_key(path))?.clone(),
            })
        })
        .collect())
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
    let mut taken = holders_of(source, states, own, paths)?;
    taken.retain(|one| !mine.contains(&normalize_path_key(&one.path)));
    Ok(taken)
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

/// One word of a command a refusal prints, quoted when a shell would split or
/// read it.
pub(crate) fn shell_word(word: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || "_-./:@%+=,".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// The facts of a one-owner refusal.
pub(crate) fn taken_json(own: &(String, String), taken: &[Taken]) -> Value {
    json!({
        "heldPaths": taken
            .iter()
            .map(|one| json!({
                "heldBy": owners_json(&one.owners),
                "path": one.path,
            }))
            .collect::<Vec<Value>>(),
        "module": own.1,
        "target": own.0,
    })
}

fn owners_json(owners: &[(String, String)]) -> Vec<Value> {
    owners
        .iter()
        .map(|(target, module)| json!({ "module": module, "target": target }))
        .collect()
}

/// Refuse a candidate that would give a file a second owner, naming the act that
/// hands it from one module to the other. A file a module is giving up in this
/// very change has no second owner.
pub(crate) fn check_one_owner<'a>(
    source: &dyn ObjectSource,
    states: &BTreeMap<(String, String), String>,
    target: &str,
    module: &str,
    paths: impl Iterator<Item = &'a String>,
    releases: &[Release],
) -> Result<()> {
    let own = (target.to_string(), module.to_string());
    let mut taken = taken_paths(source, states, &own, paths)?;
    for one in &mut taken {
        one.owners.retain(|owner| {
            !releases
                .iter()
                .any(|release| &release.owner == owner && release.gives(&one.path))
        });
    }
    taken.retain(|one| !one.owners.is_empty());
    if taken.is_empty() {
        return Ok(());
    }
    let listed: Vec<String> = taken
        .iter()
        .map(|one| {
            let owners: Vec<String> = one
                .owners
                .iter()
                .map(|owner| owner_label(owner, target))
                .collect();
            format!("{:?} is held by {}", one.path, owners.join(" and "))
        })
        .collect();
    let paths: Vec<String> = taken.iter().map(|one| shell_word(&one.path)).collect();
    Err(error_with(
        OutcomeCode::InvalidCandidate,
        format!(
            "module {module:?} may not take a file another recorded module holds, since a file has one owner: {}. To hand it over with its bytes kept, ask for it: `napl add {} --module {}{} --take`, then `napl commit`",
            listed.join("; "),
            paths.join(" "),
            shell_word(module),
            target_flag(target),
        ),
        taken_json(&own, &taken),
    ))
}

/// The files one `--take` asks a record to take, each with who held it when it
/// was asked, and whether the caller supplied the bytes in a candidate of their
/// own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HandOver {
    pub(crate) files: Vec<Taken>,
    pub(crate) supplied: bool,
}

impl HandOver {
    /// The member a staged record keeps it in.
    pub(crate) fn json(&self) -> Value {
        json!({
            "files": self
                .files
                .iter()
                .map(|one| json!({ "from": owners_json(&one.owners), "path": one.path }))
                .collect::<Vec<Value>>(),
            "supplied": self.supplied,
        })
    }

    pub(crate) fn read(value: &Value) -> HandOver {
        let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
        HandOver {
            files: value["files"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|one| Taken {
                    path: text(&one["path"]),
                    owners: one["from"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|owner| (text(&owner["target"]), text(&owner["module"])))
                        .collect(),
                })
                .collect(),
            supplied: value["supplied"].as_bool().unwrap_or(false),
        }
    }
}

/// The transition kind a module records when it gives files up to another.
pub const HANDED_OVER: &str = "handed-over";

/// One recorded module giving files up: its state without them, and the claims
/// that went with each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub(crate) owner: (String, String),
    pub(crate) base_state_key: String,
    state: ModuleState,
    state_key: String,
    target_def: String,
    /// The paths the module still holds.
    held: Vec<String>,
    /// Each path given up, under the taking candidate's spelling, with the claims
    /// on it that leave the record.
    given: Vec<(String, Vec<Value>)>,
    view: Option<TreeChange>,
    pub(crate) objects: Vec<PendingObject>,
}

impl Release {
    fn gives(&self, path: &str) -> bool {
        let key = normalize_path_key(path);
        self.given
            .iter()
            .any(|(given, _)| normalize_path_key(given) == key)
    }
}

/// What each module a hand-over names gives up, derived from the states given:
/// the files leave its tree and surface, the claims on them leave its record, and
/// every other byte of what it recorded stands.
pub(crate) fn derive_releases(
    source: &dyn ObjectSource,
    states: &BTreeMap<(String, String), String>,
    own: &(String, String),
    root: &str,
    hand_over: &HandOver,
) -> Result<Vec<Release>> {
    let mut asked: BTreeMap<&(String, String), Vec<&String>> = BTreeMap::new();
    for one in &hand_over.files {
        for owner in &one.owners {
            if owner != own && states.contains_key(owner) {
                asked.entry(owner).or_default().push(&one.path);
            }
        }
    }
    let mut out = Vec::new();
    for (owner, paths) in asked {
        out.extend(release_of(source, &states[owner], owner, root, &paths)?);
    }
    Ok(out)
}

fn release_of(
    source: &dyn ObjectSource,
    base_state_key: &str,
    owner: &(String, String),
    root: &str,
    paths: &[&String],
) -> Result<Option<Release>> {
    let state = read_module_state(source, base_state_key)?;
    let wanted: BTreeMap<String, &String> = paths
        .iter()
        .map(|path| (normalize_path_key(path), *path))
        .collect();
    let mut kept: BTreeMap<String, String> = BTreeMap::new();
    let mut given: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for (path, blob) in base_output_files(source, &state)? {
        match wanted.get(&normalize_path_key(&path)) {
            Some(asked) => {
                given.insert((*asked).clone(), Vec::new());
            }
            None => {
                kept.insert(path, blob);
            }
        }
    }
    if given.is_empty() {
        return Ok(None);
    }
    let (target_name, module) = owner;
    let target = builtin_target(target_name)?;
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (path, blob) in &kept {
        files.insert(path.clone(), get_blob(source, blob)?);
    }
    let items = extract_surface(&target, root, &files)?;
    let tree = tree_of(&kept)?;
    let mut objects = vec![json_object(
        ObjectKind::Surface,
        &surface_json(module, target_name, &items),
    )];
    for part in tree.objects.values() {
        objects.push(json_object(ObjectKind::Tree, &tree_value(part)));
    }

    let mut attribution = state.attribution.clone();
    let mut view = None;
    if let Some(recorded) = &state.attribution {
        let text = String::from_utf8_lossy(&get_blob(source, &recorded.record)?).into_owned();
        let record = crate::attribution::parse(&text).ok_or_else(|| {
            error(
                OutcomeCode::StoreIntegrity,
                format!("the attribution record of module {module:?} is not readable"),
            )
        })?;
        let mut stays = Vec::new();
        for (index, entry) in record.entries.iter().enumerate() {
            let asked = entry
                .file
                .as_ref()
                .and_then(|file| wanted.get(&normalize_path_key(file)))
                .and_then(|asked| given.get_mut(*asked));
            match asked {
                Some(claims) => claims.push(dropped_claim(index, entry)),
                None => stays.push(entry.clone()),
            }
        }
        if stays.len() != record.entries.len() {
            let path = view_path(module);
            if stays.is_empty() {
                attribution = None;
                view = Some(TreeChange::Removed {
                    path,
                    hash: String::new(),
                    mode: FILE_MODE,
                });
            } else {
                let yaml = crate::attribution::to_yaml(&Attribution {
                    entries: stays,
                    ..record
                });
                let blob = blob_object(&yaml);
                attribution = Some(AttributionState {
                    record: blob.name.clone(),
                    ..recorded.clone()
                });
                view = Some(TreeChange::Added {
                    path,
                    hash: blob.name.clone(),
                    mode: FILE_MODE,
                });
                objects.push(blob);
            }
        }
    }

    let released = ModuleState {
        surface_hash: surface_hash(module, target_name, &items),
        output_tree: tree.root,
        attribution,
        ..state
    };
    objects.push(json_object(
        ObjectKind::ModuleState,
        &module_state_json(&released),
    ));
    Ok(Some(Release {
        owner: owner.clone(),
        base_state_key: base_state_key.to_string(),
        state_key: module_state_hash(&released),
        state: released,
        target_def: target_def_hash(&target),
        held: kept.into_keys().collect(),
        given: given.into_iter().collect(),
        view,
        objects,
    }))
}

/// The landing a giving module records, which names the one it gave way to, so
/// that no other history can share its event without sharing that one too.
fn release_transition(release: &Release, root: &str, acquisition: &str) -> Transition {
    let (target, module) = &release.owner;
    let mut read_set = vec![
        format!("base-state:{}", release.base_state_key),
        format!("handed-over-to:{acquisition}"),
        format!("target-def:{}", release.target_def),
    ];
    read_set.sort();
    Transition {
        module: module.clone(),
        target: target.clone(),
        input_key: release.state.input_key.clone().unwrap_or_default(),
        base_state_key: release.base_state_key.clone(),
        new_state: release.state_key.clone(),
        receipt: String::new(),
        surface: release.state.surface_hash.clone(),
        footprint: Footprint {
            read_set,
            write_set: vec![ownership_write_key(root), state_write_key(target, module)],
            derived_projections: Vec::new(),
            install_paths: release.held.clone(),
        },
        kind: Some(HANDED_OVER.to_string()),
        prompt: None,
    }
}

/// Each file given up, who gave it, and the claims that went with it.
pub(crate) fn handed_over_json(releases: &[Release]) -> Vec<Value> {
    let mut out: BTreeMap<(&String, &(String, String)), &Vec<Value>> = BTreeMap::new();
    for release in releases {
        for (path, claims) in &release.given {
            out.insert((path, &release.owner), claims);
        }
    }
    out.into_iter()
        .map(|((path, (target, module)), claims)| {
            let mut entry = json!({ "module": module, "path": path, "target": target });
            if !claims.is_empty() {
                entry["droppedClaims"] = json!(claims);
            }
            entry
        })
        .collect()
}

/// Refuse a hand-over that would discard an edit of a file it moves, or record
/// one the caller did not supply: each file on disk holds the candidate's bytes,
/// and, unless the caller supplied them, bytes one of its holders committed.
pub(crate) fn check_hand_over(
    workspace: &Path,
    source: &dyn ObjectSource,
    states: &BTreeMap<(String, String), String>,
    own: &(String, String),
    candidate: &BTreeMap<String, Vec<u8>>,
    hand_over: &HandOver,
) -> Result<()> {
    let mut committed: BTreeMap<&(String, String), Vec<(String, String)>> = BTreeMap::new();
    for owner in hand_over.files.iter().flat_map(|one| &one.owners) {
        if owner == own || committed.contains_key(owner) {
            continue;
        }
        if let Some(state_key) = states.get(owner) {
            let state = read_module_state(source, state_key)?;
            committed.insert(owner, base_output_files(source, &state)?);
        }
    }
    let mut changed: Vec<&str> = Vec::new();
    let mut holders: BTreeSet<&(String, String)> = BTreeSet::new();
    for one in &hand_over.files {
        let key = normalize_path_key(&one.path);
        let recorded: Vec<(&(String, String), &String)> = one
            .owners
            .iter()
            .filter_map(|owner| {
                let (_, blob) = committed
                    .get(owner)?
                    .iter()
                    .find(|(path, _)| normalize_path_key(path) == key)?;
                Some((owner, blob))
            })
            .collect();
        let full = workspace.join(&one.path);
        let disk = match std::fs::read(&full) {
            Ok(bytes) => Some(bytes),
            Err(e) if vanished(&e) => None,
            Err(e) => return Err(crate::disk::io(&full, &e)),
        };
        let lost = match &disk {
            None => !recorded.is_empty(),
            Some(bytes) => {
                candidate.get(&one.path) != Some(bytes)
                    || (!hand_over.supplied
                        && !recorded.is_empty()
                        && recorded
                            .iter()
                            .all(|(_, blob)| code_drifted(Some(blob), Some(bytes))))
            }
        };
        if lost {
            changed.push(&one.path);
            holders.extend(recorded.iter().map(|(owner, _)| *owner));
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    let (target, module) = own;
    let restored = holders.first().map_or(target, |(holder, _)| holder);
    let paths: Vec<String> = changed.iter().map(|path| shell_word(path)).collect();
    let first: Vec<String> = holders
        .iter()
        .map(|(owner_target, owner)| {
            format!(
                "`napl add {} --module {}{}` and `napl commit`",
                paths.join(" "),
                shell_word(owner),
                target_flag(owner_target)
            )
        })
        .collect();
    let keep = if first.is_empty() {
        String::new()
    } else {
        format!("record it first with {}, or ", first.join(", "))
    };
    Err(error_with(
        OutcomeCode::BaseOutputChanged,
        format!(
            "module {module:?} may not take {}: the working tree holds bytes that were neither committed nor supplied to this add, or no file at all, and a hand-over neither discards an edit nor records one unasked. Nothing changed. To keep what is on disk, {keep}supply it as this module's candidate with `napl add <candidate-dir> --module {}{} --take`. To drop it, run `napl restore {restored} --apply`, which writes back every drifted committed file of the target",
            changed.join(", "),
            shell_word(module),
            target_flag(target),
        ),
        json!({ "module": module, "paths": changed, "target": target }),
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
    releases: &[Release],
) -> Result<Accepted> {
    let mut states = head_states(source, head)?;
    let key = (target.name.clone(), derived.transition.module.clone());
    let previous = state_of(source, &states, target, &derived.transition.module)?.0;
    states.insert(key.clone(), derived.new_state_key.clone());
    for release in releases {
        states.insert(release.owner.clone(), release.state_key.clone());
    }

    let mut parents: Vec<String> = match head {
        Some(snapshot) => vec![crate::objects::snapshot_event(source, snapshot)?],
        None => Vec::new(),
    };
    let mut objects = Vec::new();
    for release in releases {
        let transition = release_transition(release, root, &derived.transition_id);
        let recorded = json_object(ObjectKind::Transition, &transition_json(&transition));
        let step = event_json(&recorded.name, &parents);
        parents = vec![event_hash(&recorded.name, &parents)];
        objects.push(recorded);
        objects.push(json_object(ObjectKind::Event, &step));
    }
    let event = event_hash(&derived.transition_id, &parents);
    let lineage = lineage_over(source, &Vec::from_iter(head))?;
    let snapshot = snapshot_hash(&event, &states, &lineage);

    objects.push(json_object(
        ObjectKind::Event,
        &event_json(&derived.transition_id, &parents),
    ));
    objects.push(json_object(
        ObjectKind::Snapshot,
        &snapshot_json(&event, &states, &lineage),
    ));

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
    let handed: BTreeSet<&str> = releases
        .iter()
        .flat_map(|release| release.given.iter().map(|(path, _)| path.as_str()))
        .collect();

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
            .filter(|change| !handed.contains(change_path(change)))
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
    let own_view = view_path(&derived.transition.module);
    changes.extend(
        releases
            .iter()
            .filter_map(|release| release.view.clone())
            .filter(|view| change_path(view) != own_view),
    );
    let steps = plan_install_steps(&changes);

    Ok(Accepted {
        snapshot,
        event,
        steps,
        projections,
        vacated,
        handed_over: handed_over_json(releases),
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
    if !accepted.handed_over.is_empty() {
        payload["handedOver"] = json!(accepted.handed_over);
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
