//! `napl commit`: the one guarded write path.
//!
//! The shape of this file is the contract's pipeline, in order: ingest, verify,
//! extract, derive, all outside any lock; then publication under the lock that
//! keeps sweeps off it, and inside that one bounded critical section that
//! rechecks the footprint and swaps the pointer and the directory. The number of
//! steps that section applies is fixed before it is taken.
//!
//! Every decision it makes is the pure compiler's. This file supplies bytes and
//! performs writes.

use std::collections::BTreeMap;
use std::path::Path;

use crate::attribution;
use crate::candidate::{default_limits, ingest, Candidate};
use crate::compile::{head_states, slice_at, state_of};
use crate::decision::{decide, rejection, Arriving, Head};
use crate::error::{error, error_payload, OutcomeCode, Result};
use crate::landing;
use crate::objects::AttributionState;
use crate::receipt::{parse_receipt, Receipt};
use crate::source::SourceModule;
use crate::store_view::{get_blob, ObjectSource};
use crate::target::{builtin_target, placement_root, TargetDef};
use crate::transaction::{
    accept, check_candidate_shape, check_hand_over, check_one_owner, derive_commit,
    derive_releases, intervening_write_set, success_payload, BuiltAttribution, DerivedCommit,
    HandOver, PendingObject, Release,
};
use napl_store::store_txn_core::CommitMarker;
use serde_json::Value;

use crate::disk::{self, Store, POINTER_LOCK};
use crate::workspace::{apply_step, discover_sources, scan_candidate};

/// The machine-readable result of a commit attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitReport {
    pub outcome: OutcomeCode,
    pub payload: Value,
}

/// What had already reached the store when a failure occurred.
#[derive(Default, Debug, Clone, Copy)]
struct Published {
    blobs: bool,
    provenance: bool,
}

/// How a commit treats the attribution update it carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttributionMode {
    /// Prove every claim against the ingested candidate and the current prompt
    /// body before anything installs. The default, and what `add` requires.
    Prove,
    /// Install an update whose claims were already proven, referentially and in
    /// full, against the exact bytes they name. This is the capture verbs' mode:
    /// a reference-bearing edit proves its ranges against the post-edit working
    /// tree, which is the content the reference is about, and the candidate it
    /// re-commits is the module's unchanged committed output. Re-proving the
    /// reference against those older bytes would judge a claim nobody made. The
    /// guard is untouched: the whole transaction, decision table, journal, and
    /// recovery run exactly as they do for `commit`.
    PreProven,
    /// The explicit escape hatch: install unproven and record the module's
    /// attribution as stale.
    Escape,
}

/// Run a commit. It never panics and never returns an error: every path
/// produces a canonical payload naming whether blobs or provenance were
/// published, and no path publishes semantic state partially.
pub fn commit(
    workspace: &Path,
    receipt_path: &Path,
    candidate_dir: &Path,
    attribution_path: Option<&Path>,
    no_verify: bool,
) -> CommitReport {
    let mode = if no_verify {
        AttributionMode::Escape
    } else {
        AttributionMode::Prove
    };
    commit_with_mode(
        workspace,
        receipt_path,
        candidate_dir,
        attribution_path,
        mode,
        None,
    )
}

/// Run a commit under an explicit attribution mode.
///
/// `staged_prompt` is the module's prompt file as `add` captured it. A record
/// staged through `add` always carries one, and commit installs those bytes, so
/// a prompt edited between add and commit is not absorbed unjudged. A caller
/// with no staged copy, which is every capture verb, passes `None` and the
/// working tree answers.
pub fn commit_with_mode(
    workspace: &Path,
    receipt_path: &Path,
    candidate_dir: &Path,
    attribution_path: Option<&Path>,
    mode: AttributionMode,
    staged_prompt: Option<&Path>,
) -> CommitReport {
    commit_judged(
        workspace,
        receipt_path,
        candidate_dir,
        attribution_path,
        mode,
        staged_prompt,
        &HandOver::default(),
        None,
    )
}

/// What a caller judges once more inside the lock, against the states the head
/// then holds, before the head moves.
pub(crate) type Judge<'a> = dyn Fn(&Store, &BTreeMap<(String, String), String>) -> Result<()> + 'a;

/// [`commit_with_mode`] with the files the record takes from other modules and
/// one more refusal of the caller's own.
#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_judged(
    workspace: &Path,
    receipt_path: &Path,
    candidate_dir: &Path,
    attribution_path: Option<&Path>,
    mode: AttributionMode,
    staged_prompt: Option<&Path>,
    hand_over: &HandOver,
    judge: Option<&Judge>,
) -> CommitReport {
    let mut published = Published::default();
    match run(
        workspace,
        receipt_path,
        candidate_dir,
        attribution_path,
        mode,
        staged_prompt,
        hand_over,
        judge,
        &mut published,
    ) {
        Ok(payload) => CommitReport {
            outcome: OutcomeCode::Success,
            payload,
        },
        Err(err) => {
            let payload = error_payload(&err, published.blobs, published.provenance);
            let payload = landing::name_refusal(payload);
            CommitReport {
                outcome: err.code,
                payload,
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    workspace: &Path,
    receipt_path: &Path,
    candidate_dir: &Path,
    attribution_path: Option<&Path>,
    mode: AttributionMode,
    staged_prompt: Option<&Path>,
    hand_over: &HandOver,
    judge: Option<&Judge>,
    published: &mut Published,
) -> Result<Value> {
    let store = disk::init(workspace)?;
    recover(&store)?;

    let receipt_bytes = std::fs::read(receipt_path).map_err(|e| disk::io(receipt_path, &e))?;
    let receipt = parse_receipt(&receipt_bytes)?;
    let target = builtin_target(&receipt.target)?;
    let sources = discover_sources(workspace)?;

    let candidate = ingest(&scan_candidate(candidate_dir)?, default_limits())?;
    let root = placement_of(&sources, &receipt.module)?;
    check_candidate_shape(&target, &root, &candidate)?;

    crate::transaction::verify_receipt(&store, &sources, &receipt, &candidate)?;
    let found = head_states(&store, store.head()?.as_deref())?;
    let own = (target.name.clone(), receipt.module.clone());
    let releases = derive_releases(&store, &found, &own, &root, hand_over)?;
    check_one_owner(
        &store,
        &found,
        &target.name,
        &receipt.module,
        candidate.manifest.keys(),
        &releases,
    )?;
    check_hand_over(workspace, &store, &found, &own, &candidate.files, hand_over)?;

    let built = build_attribution(
        &sources,
        &receipt,
        &target,
        &root,
        &candidate,
        attribution_path,
        mode,
    )?;

    let source = sources.iter().find(|s| s.module == receipt.module);
    let prompt_file = match (staged_prompt, source) {
        (Some(staged), _) => Some(std::fs::read(staged).map_err(|e| disk::io(staged, &e))?),
        (None, Some(src)) => {
            let path = workspace.join(&src.path);
            Some(std::fs::read(&path).map_err(|e| disk::io(&path, &e))?)
        }
        (None, None) => None,
    };
    if let Some(bytes) = &prompt_file {
        let spelled = source.map(|src| src.path.clone()).unwrap_or_default();
        let text = std::str::from_utf8(bytes).map_err(|_| {
            error(
                OutcomeCode::InvalidCandidate,
                format!(
                    "the staged prompt for module {:?} is not valid UTF-8",
                    receipt.module
                ),
            )
        })?;
        let parsed = crate::source::parse_source(&spelled, text)?;
        if parsed.module != receipt.module {
            return Err(error(
                OutcomeCode::InvalidCandidate,
                format!(
                    "the staged prompt declares module {:?} but this record commits {:?}",
                    parsed.module, receipt.module
                ),
            ));
        }
    }
    let linked = landing::link(
        &store,
        workspace,
        &receipt.module,
        staged_prompt.and(prompt_file.as_deref()),
    )?;
    let receipt = landing::attach(receipt, &linked);
    let prompt_object = prompt_file.as_ref().map(|bytes| {
        napl_store::store_hash::object_name(napl_store::store_hash::ObjectKind::Blob, bytes)
    });
    let derived = derive_commit(
        &target,
        &root,
        &receipt,
        &candidate,
        built.as_ref(),
        prompt_object,
        sources
            .iter()
            .find(|source| source.module == receipt.module)
            .map(|source| source.path.clone()),
    )?;

    let publication = disk::hold_publication(&store)?;
    publish_all(&store, &derived.objects, &derived.transition_id)?;
    for release in &releases {
        publish_all(&store, &release.objects, &derived.transition_id)?;
    }
    if let Some(src) = sources.iter().find(|s| s.module == receipt.module) {
        disk::publish(
            &store,
            napl_store::store_hash::ObjectKind::Blob,
            src.normalized_body.as_bytes(),
            &derived.transition_id,
        )?;
    }
    if let Some(bytes) = &prompt_file {
        disk::publish(
            &store,
            napl_store::store_hash::ObjectKind::Blob,
            bytes,
            &derived.transition_id,
        )?;
    }
    published.blobs = true;
    published.provenance = true;

    let taking = Taking {
        hand_over,
        releases: &releases,
    };
    let mut payload = install(
        &store, workspace, &target, &root, &receipt, &sources, &candidate, &derived, &taking, judge,
    )?;
    drop(publication);

    landing::land(&store, workspace, &linked, &mut payload);
    crate::porcelain::repack_if_loose(&store)?.record(&mut payload);
    Ok(payload)
}

/// The hand-over a commit carries: what was asked, and what it derived outside
/// the lock.
struct Taking<'a> {
    hand_over: &'a HandOver,
    releases: &'a [Release],
}

#[allow(clippy::too_many_arguments)]
fn install(
    store: &Store,
    workspace: &Path,
    target: &TargetDef,
    root: &str,
    receipt: &Receipt,
    sources: &[SourceModule],
    candidate: &Candidate,
    derived: &DerivedCommit,
    taking: &Taking,
    judge: Option<&Judge>,
) -> Result<Value> {
    under_locks(store, &target.name, &receipt.module, || {
        locked_install(
            store, workspace, target, root, receipt, sources, candidate, derived, taking, judge,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn locked_install(
    store: &Store,
    workspace: &Path,
    target: &TargetDef,
    root: &str,
    receipt: &Receipt,
    sources: &[SourceModule],
    candidate: &Candidate,
    derived: &DerivedCommit,
    taking: &Taking,
    judge: Option<&Judge>,
) -> Result<Value> {
    let head = store.head()?;

    let head_slice = slice_at(
        store,
        sources,
        &target.name,
        &receipt.module,
        head.as_deref(),
    )?;
    let states = head_states(store, head.as_deref())?;
    for release in taking.releases {
        if states.get(&release.owner) != Some(&release.base_state_key) {
            return Err(error(
                OutcomeCode::WriteConflict,
                format!(
                    "module {:?} moved under this hand-over; commit the staged record again",
                    release.owner.1
                ),
            ));
        }
    }
    check_one_owner(
        store,
        &states,
        &target.name,
        &receipt.module,
        candidate.manifest.keys(),
        taking.releases,
    )?;
    let own = (target.name.clone(), receipt.module.clone());
    check_hand_over(
        workspace,
        store,
        &states,
        &own,
        &candidate.files,
        taking.hand_over,
    )?;
    let head_state_key = state_of(store, &states, target, &receipt.module)?.1;
    let arriving = Arriving {
        input_key: receipt.input_key.clone(),
        base_state_key: receipt.base_state_key.clone(),
        base_snapshot: receipt.base_store_snapshot.clone(),
        write_set: derived
            .transition
            .footprint
            .write_set
            .iter()
            .cloned()
            .collect(),
    };
    let head_facts = Head {
        snapshot: head.clone(),
        input_key: head_slice.input_key,
        base_state_key: head_state_key,
        intervening_write_set: intervening_write_set(
            store,
            head.as_deref(),
            receipt.base_store_snapshot.as_deref(),
        )?,
    };
    if let Some(rejected) = rejection(&decide(&arriving, &head_facts)) {
        return Err(rejected);
    }
    if let Some(judge) = judge {
        judge(store, &states)?;
    }

    let accepted = accept(
        &store.workspace,
        store,
        target,
        root,
        candidate,
        derived,
        head.as_deref(),
        receipt.base_store_snapshot.as_deref(),
        taking.releases,
    )?;
    publish_all(store, &accepted.objects, &derived.transition_id)?;

    let marker = CommitMarker {
        domain: receipt.module.clone(),
        owner: derived.transition_id.clone(),
        snapshot: accepted.snapshot.clone(),
        steps: accepted.steps.clone(),
    };
    disk::write_marker(store, &marker)?;
    disk::compare_and_set_head(store, head.as_deref(), &accepted.snapshot)?;
    apply_steps(store, workspace, &marker)?;
    disk::delete_marker(store, &accepted.snapshot)?;

    Ok(success_payload(derived, &accepted))
}

/// Install a docs record: write the new prompt object and re-point the module's
/// prompt at it, while every derived fact holds.
///
/// The module keeps its inputKey, its attribution map, its endpoints, its surface
/// and its output tree, because none of them is a function of prose. What moves
/// is the state's prompt object and the head that names the state. The transition
/// says `docs-only`, so history never confuses prose with semantics.
pub fn commit_docs(workspace: &Path, record: &Path) -> CommitReport {
    let mut published = Published::default();
    match run_docs(workspace, record, &mut published) {
        Ok(payload) => CommitReport {
            outcome: OutcomeCode::Success,
            payload,
        },
        Err(err) => CommitReport {
            outcome: err.code,
            payload: landing::name_refusal(error_payload(
                &err,
                published.blobs,
                published.provenance,
            )),
        },
    }
}

fn run_docs(workspace: &Path, record: &Path, published: &mut Published) -> Result<Value> {
    let store = disk::init(workspace)?;
    recover(&store)?;

    let record_dir = crate::staging::record_directory(record)?;
    let meta = crate::staging::record_meta(&record_dir)?;
    let module = meta["module"].as_str().unwrap_or_default().to_string();
    let target_name = meta["target"].as_str().unwrap_or("rust").to_string();
    builtin_target(&target_name)?;
    let prompt_path = meta["promptPath"].as_str().unwrap_or_default().to_string();
    let base_state_key = meta["baseStateKey"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    if base_state_key.is_empty() {
        return Err(error(
            OutcomeCode::InvalidReceipt,
            format!("the staged docs record for module {module:?} names no base state; re-run `napl add {prompt_path}`"),
        ));
    }

    let staged = record_dir.join(crate::staging::DOCS_PROMPT_FILE);
    let bytes = std::fs::read(&staged).map_err(|e| disk::io(&staged, &e))?;
    let text = String::from_utf8(bytes).map_err(|_| {
        error(
            OutcomeCode::InvalidCandidate,
            format!("the staged prompt for module {module:?} is not valid UTF-8"),
        )
    })?;
    let parsed = crate::source::parse_source(&prompt_path, &text)?;
    if parsed.module != module {
        return Err(error(
            OutcomeCode::InvalidCandidate,
            format!(
                "the staged prompt declares module {:?} but the record names {module:?}",
                parsed.module
            ),
        ));
    }

    let object = napl_store::store_hash::object_name(
        napl_store::store_hash::ObjectKind::Blob,
        text.as_bytes(),
    );

    let head = store.head()?;
    let committed_now = crate::porcelain::committed_state(&store, &target_name, &module)?;
    if committed_now.as_ref().and_then(|s| s.prompt.as_deref()) == Some(object.as_str()) {
        return Ok(serde_json::json!({
            "alreadyRecorded": true,
            "blobsPublished": false,
            "contractVersion": crate::version::CONTRACT_VERSION,
            "detail": "the committed prompt already is these bytes, so this record had nothing left to install and was swept",
            "head": head,
            "installed": [],
            "kind": Value::Null,
            "module": module,
            "outcome": "success",
            "prompt": object,
            "promptPath": prompt_path,
            "provenancePublished": false,
            "semanticStatePublished": false,
            "target": target_name,
        }));
    }

    let state = crate::objects::read_module_state(&store, &base_state_key)?;
    let Some(baseline) = &state.prompt else {
        return Err(error(
            OutcomeCode::InvalidCandidate,
            format!("the base state of module {module:?} names no prompt object, so there is no committed prompt to prove this docs edit against"),
        ));
    };
    let committed = crate::staging::committed_prompt(&store, baseline, &module)?;
    match crate::staging::judge_prompt(&prompt_path, &committed, &text)? {
        crate::staging::PromptDrift::DocsOnly => {}
        other => {
            return Err(error(
                OutcomeCode::InvalidCandidate,
                format!("the staged prompt for module {module:?} is not a docs-only edit against the base state it names ({other:?}), and no docs record may install one"),
            ));
        }
    }

    let linked = landing::link(&store, workspace, &module, Some(text.as_bytes()))?;
    let new_state = crate::objects::ModuleState {
        prompt: Some(object.clone()),
        prompt_path: Some(prompt_path.clone()),
        ..state
    };
    let new_state_key = crate::objects::module_state_hash(&new_state);
    let transition = crate::objects::Transition {
        module: module.clone(),
        target: target_name.clone(),
        input_key: new_state.input_key.clone().unwrap_or_default(),
        base_state_key: base_state_key.clone(),
        new_state: new_state_key.clone(),
        receipt: String::new(),
        surface: new_state.surface_hash.clone(),
        footprint: crate::objects::Footprint {
            read_set: vec![format!("prompt:{baseline}")],
            write_set: vec![crate::objects::state_write_key(&target_name, &module)],
            derived_projections: Vec::new(),
            install_paths: Vec::new(),
        },
        kind: Some(crate::objects::DOCS_ONLY.to_string()),
        prompt: Some(object.clone()),
    };
    let transition_id = crate::objects::transition_hash(&transition);

    let objects = vec![
        PendingObject {
            name: object.clone(),
            kind: napl_store::store_hash::ObjectKind::Blob,
            payload: text.as_bytes().to_vec(),
        },
        json_pending(
            napl_store::store_hash::ObjectKind::ModuleState,
            &crate::objects::module_state_json(&new_state),
        ),
        json_pending(
            napl_store::store_hash::ObjectKind::Transition,
            &crate::objects::transition_json(&transition),
        ),
    ];
    let publication = disk::hold_publication(&store)?;
    publish_all(&store, &objects, &transition_id)?;
    published.blobs = true;
    published.provenance = true;

    let mut payload = install_docs(
        &store,
        &target_name,
        &module,
        &base_state_key,
        &new_state_key,
        &transition_id,
        &object,
        &prompt_path,
    )?;
    landing::land(&store, workspace, &linked, &mut payload);
    drop(publication);
    crate::porcelain::repack_if_loose(&store)?.record(&mut payload);
    Ok(payload)
}

#[allow(clippy::too_many_arguments)]
fn install_docs(
    store: &Store,
    target_name: &str,
    module: &str,
    base_state_key: &str,
    new_state_key: &str,
    transition_id: &str,
    prompt_object: &str,
    prompt_path: &str,
) -> Result<Value> {
    under_locks(store, target_name, module, || {
        locked_docs_install(
            store,
            target_name,
            module,
            base_state_key,
            new_state_key,
            transition_id,
            prompt_object,
            prompt_path,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn locked_docs_install(
    store: &Store,
    target_name: &str,
    module: &str,
    base_state_key: &str,
    new_state_key: &str,
    transition_id: &str,
    prompt_object: &str,
    prompt_path: &str,
) -> Result<Value> {
    let head = store.head()?;
    let mut states = head_states(store, head.as_deref())?;
    let key = (target_name.to_string(), module.to_string());
    if states.get(&key).map(String::as_str) != Some(base_state_key) {
        return Err(error(
            OutcomeCode::WriteConflict,
            format!(
                "module {module:?} moved under this docs record; re-run `napl add {prompt_path}`"
            ),
        ));
    }
    states.insert(key, new_state_key.to_string());

    let parents: Vec<String> = match head.as_deref() {
        Some(snapshot) => vec![crate::objects::snapshot_event(store, snapshot)?],
        None => Vec::new(),
    };
    let event = crate::objects::event_hash(transition_id, &parents);
    let lineage = crate::objects::lineage_over(store, &Vec::from_iter(head.as_deref()))?;
    let snapshot = crate::objects::snapshot_hash(&event, &states, &lineage);
    publish_all(
        store,
        &[
            json_pending(
                napl_store::store_hash::ObjectKind::Event,
                &crate::objects::event_json(transition_id, &parents),
            ),
            json_pending(
                napl_store::store_hash::ObjectKind::Snapshot,
                &crate::objects::snapshot_json(&event, &states, &lineage),
            ),
        ],
        transition_id,
    )?;

    let marker = CommitMarker {
        domain: module.to_string(),
        owner: transition_id.to_string(),
        snapshot: snapshot.clone(),
        steps: Vec::new(),
    };
    disk::write_marker(store, &marker)?;
    disk::compare_and_set_head(store, head.as_deref(), &snapshot)?;
    disk::delete_marker(store, &snapshot)?;

    Ok(serde_json::json!({
        "attribution": "fresh",
        "blobsPublished": true,
        "contractVersion": crate::version::CONTRACT_VERSION,
        "head": snapshot,
        "installed": [],
        "kind": crate::objects::DOCS_ONLY,
        "module": module,
        "outcome": "success",
        "prompt": prompt_object,
        "promptPath": prompt_path,
        "provenancePublished": true,
        "semanticStatePublished": true,
        "target": target_name,
        "transition": transition_id,
    }))
}

fn json_pending(kind: napl_store::store_hash::ObjectKind, value: &Value) -> PendingObject {
    let (name, payload) = crate::canon::hash_json(kind, value);
    PendingObject {
        name,
        kind,
        payload,
    }
}

/// Roll every recoverable commit marker forward, then drop it.
///
/// The disposition is `napl-store`'s: a marker whose snapshot is HEAD or an
/// ancestor of HEAD rolls forward; a marker ahead of HEAD is a commit that never
/// landed and is collected. Neither branch consults liveness or wall time. The
/// markers are read under the publication lock, so a marker whose writer is
/// still installing is never judged and nothing it names is swept meanwhile.
pub fn recover(store: &Store) -> Result<Vec<String>> {
    if disk::marker_snapshots(store)?.is_empty() {
        return Ok(Vec::new());
    }
    let _publication = disk::hold_publication(store)?;
    let head = store.head()?;
    let mut applied: Vec<String> = Vec::new();
    for snapshot in disk::marker_snapshots(store)? {
        let Some(marker) = disk::read_marker(store, &snapshot)? else {
            continue;
        };
        if head.as_deref() == Some(snapshot.as_str()) {
            apply_steps(store, &store.workspace, &marker)?;
            applied.push(snapshot.clone());
        }
        disk::delete_marker(store, &snapshot)?;
    }
    Ok(applied)
}

fn apply_steps(store: &Store, workspace: &Path, marker: &CommitMarker) -> Result<()> {
    let payload = |hash: &str| get_blob(store, hash);
    for step in &marker.steps {
        apply_step(workspace, step, &payload)?;
    }
    Ok(())
}

fn publish_all(store: &Store, objects: &[PendingObject], owner: &str) -> Result<()> {
    let mut seen: BTreeMap<&str, ()> = BTreeMap::new();
    for object in objects {
        if seen.insert(object.name.as_str(), ()).is_some() {
            continue;
        }
        disk::publish(store, object.kind, &object.payload, owner)?;
    }
    Ok(())
}

/// Prove the attribution update a commit carries, or refuse the commit.
///
/// A commit without an attribution update fails loudly, naming what is missing,
/// unless the escape hatch is set. With the escape hatch, an update installs
/// unproven and is recorded stale, and a commit with no update at all leaves the
/// module's attribution absent. A proven update is validated against the ingested
/// candidate and the current normalized prompt body before anything installs. A
/// pre-proven update installs fresh without a second validation, because its
/// claims were already proven against the exact bytes they name.
#[allow(clippy::too_many_arguments)]
fn build_attribution(
    sources: &[SourceModule],
    receipt: &Receipt,
    target: &TargetDef,
    root: &str,
    candidate: &Candidate,
    attribution_path: Option<&Path>,
    mode: AttributionMode,
) -> Result<Option<BuiltAttribution>> {
    let no_verify = mode == AttributionMode::Escape;
    let bytes = match attribution_path {
        Some(path) => std::fs::read(path).map_err(|e| disk::io(path, &e))?,
        None => {
            if no_verify {
                return Ok(None);
            }
            return Err(error(
                OutcomeCode::InvalidCandidate,
                format!(
                    "commit of module {:?} for target {:?} carries no attribution update; supply --attribution <file> or --no-verify",
                    receipt.module, target.name
                ),
            ));
        }
    };
    let text = String::from_utf8(bytes).map_err(|_| {
        error(
            OutcomeCode::InvalidCandidate,
            "attribution update is not valid UTF-8",
        )
    })?;
    let mut map = attribution::parse(&text).ok_or_else(|| {
        error(
            OutcomeCode::InvalidCandidate,
            "attribution update is not a parseable record",
        )
    })?;
    map.stale = no_verify;

    let source = sources
        .iter()
        .find(|source| source.module == receipt.module)
        .ok_or_else(|| {
            error(
                OutcomeCode::MappingIntegrity,
                format!(
                    "module {:?} has no prompt file in the workspace",
                    receipt.module
                ),
            )
        })?;
    if mode == AttributionMode::Prove {
        let body_lines = source.normalized_body.lines().count() as u32;
        attribution::validate(
            target,
            root,
            &receipt.module,
            &candidate.files,
            body_lines,
            &map,
        )?;
    }

    let yaml = attribution::to_yaml(&map);
    let state = AttributionState {
        record: attribution::record_hash(&map),
        prompt_hash: source.normalized_source_hash.clone(),
        stale: no_verify,
    };
    Ok(Some(BuiltAttribution {
        state,
        yaml,
        view_path: attribution::view_path(&receipt.module),
    }))
}

/// The lock name a module's domain is keyed by. There is no global write lock:
/// two modules commit concurrently without ever contending.
pub fn lock_key(target: &str, module: &str) -> String {
    format!("module-{target}-{}", crate::paths::encode_name(module))
}

/// The bounded critical section of one module: its lock, then the pointer lock,
/// then any commit marker a dead writer left, rolled forward before HEAD moves
/// past it.
pub fn under_locks<T>(
    store: &Store,
    target: &str,
    module: &str,
    run: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let module_lock = disk::take_lock(store, &lock_key(target, module))?;
    let pointer_lock = match disk::take_lock(store, POINTER_LOCK) {
        Ok(guard) => guard,
        Err(err) => {
            disk::release_lock(module_lock)?;
            return Err(err);
        }
    };
    let outcome = recover(store).and_then(|_| run());
    disk::release_lock(pointer_lock)?;
    disk::release_lock(module_lock)?;
    outcome
}

/// The crate directory a module's prompt sits in, read off the discovered
/// sources so the placement follows the prompt's location and nothing else.
fn placement_of(sources: &[SourceModule], module: &str) -> Result<String> {
    sources
        .iter()
        .find(|source| source.module == module)
        .map(placement_root)
        .ok_or_else(|| {
            error(
                OutcomeCode::MappingIntegrity,
                format!("module {module:?} has no prompt file in the workspace"),
            )
        })
}
