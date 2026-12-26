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

use crate::candidate::{default_limits, ingest, Candidate};
use crate::compile::{head_states, slice_at, state_of};
use crate::decision::{decide, rejection, Arriving, Head};
use crate::error::{error, error_payload, OutcomeCode, Result};
use crate::receipt::{parse_receipt, Receipt};
use crate::source::SourceModule;
use crate::store_view::{get_blob, ObjectSource};
use crate::target::{builtin_target, placement_root, TargetDef};
use crate::transaction::{
    accept, check_candidate_shape, derive_commit, intervening_write_set, success_payload,
    BuiltAttribution, DerivedCommit, PendingObject,
};
use crate::attribution;
use crate::objects::AttributionState;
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
    let mut published = Published::default();
    match run(
        workspace,
        receipt_path,
        candidate_dir,
        attribution_path,
        mode,
        staged_prompt,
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
    published: &mut Published,
) -> Result<Value> {
    let store = disk::init(workspace)?;
    recover(&store)?;

    let receipt_bytes =
        std::fs::read(receipt_path).map_err(|e| disk::io(receipt_path, &e))?;
    let receipt = parse_receipt(&receipt_bytes)?;
    let target = builtin_target(&receipt.target)?;
    let sources = discover_sources(workspace)?;

    let candidate = ingest(&scan_candidate(candidate_dir)?, default_limits())?;
    let root = placement_of(&sources, &receipt.module)?;
    check_candidate_shape(&target, &root, &candidate)?;

    crate::transaction::verify_receipt(&store, &sources, &receipt, &candidate)?;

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
    let linked = landing::link(workspace, &receipt.module, staged_prompt.and(prompt_file.as_deref()))?;
    let receipt = landing::attach(receipt, linked.as_ref());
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
    )?;

    let publication = disk::hold_publication(&store)?;
    publish_all(&store, &derived.objects, &derived.transition_id)?;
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

    let mut payload =
        install(&store, workspace, &target, &root, &receipt, &sources, &candidate, &derived)?;
    drop(publication);

    crate::porcelain::repack_if_loose(&store)?.record(&mut payload);
    landing::land(workspace, linked.as_ref(), &mut payload);
    Ok(payload)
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
) -> Result<Value> {
    let module_lock = disk::take_lock(store, &lock_key(&target.name, &receipt.module))?;
    let pointer_lock = match disk::take_lock(store, POINTER_LOCK) {
        Ok(guard) => guard,
        Err(err) => {
            disk::release_lock(module_lock)?;
            return Err(err);
        }
    };
    let outcome =
        locked_install(store, workspace, target, root, receipt, sources, candidate, derived);
    disk::release_lock(pointer_lock)?;
    disk::release_lock(module_lock)?;
    outcome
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
    let head_state_key = state_of(store, &states, target, &receipt.module)?.1;
    let arriving = Arriving {
        input_key: receipt.input_key.clone(),
        base_state_key: receipt.base_state_key.clone(),
        base_snapshot: receipt.base_store_snapshot.clone(),
        write_set: derived.transition.footprint.write_set.iter().cloned().collect(),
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

    let accepted = accept(
        store,
        target,
        root,
        candidate,
        derived,
        head.as_deref(),
        receipt.base_store_snapshot.as_deref(),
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
            payload: error_payload(&err, published.blobs, published.provenance),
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
    let base_state_key = meta["baseStateKey"].as_str().unwrap_or_default().to_string();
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

    let object =
        napl_store::store_hash::object_name(napl_store::store_hash::ObjectKind::Blob, text.as_bytes());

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

    let new_state = crate::objects::ModuleState {
        prompt: Some(object.clone()),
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
    let module_lock = disk::take_lock(store, &lock_key(target_name, module))?;
    let pointer_lock = match disk::take_lock(store, POINTER_LOCK) {
        Ok(guard) => guard,
        Err(err) => {
            disk::release_lock(module_lock)?;
            return Err(err);
        }
    };
    let outcome = locked_docs_install(
        store,
        target_name,
        module,
        base_state_key,
        new_state_key,
        transition_id,
        prompt_object,
        prompt_path,
    );
    disk::release_lock(pointer_lock)?;
    disk::release_lock(module_lock)?;
    outcome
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
            format!("module {module:?} moved under this docs record; re-run `napl add {prompt_path}`"),
        ));
    }
    states.insert(key, new_state_key.to_string());

    let parents: Vec<String> = match head.as_deref() {
        Some(snapshot) => vec![crate::objects::snapshot_event(store, snapshot)?],
        None => Vec::new(),
    };
    let event = crate::objects::event_hash(transition_id, &parents);
    let snapshot = crate::objects::snapshot_hash(&event, &states);
    publish_all(
        store,
        &[
            json_pending(
                napl_store::store_hash::ObjectKind::Event,
                &crate::objects::event_json(transition_id, &parents),
            ),
            json_pending(
                napl_store::store_hash::ObjectKind::Snapshot,
                &crate::objects::snapshot_json(&event, &states),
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
                format!("module {:?} has no prompt file in the workspace", receipt.module),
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

pub mod landing {
    use std::collections::BTreeSet;
    use std::path::Path;

    use napl_store::hash::content_hash;
    use serde_json::{json, Value};

    use crate::canon::canonical_bytes;
    use crate::error::{error, error_with, CompilerError, OutcomeCode, Result};
    use crate::mcp::DRAFT_DIR;
    use crate::receipt::Receipt;
    use crate::review::{load_policy_file, satisfied, DECISION_DIR};

    pub const LANDED_DIR: &str = ".napl/landed";
    pub const MISMATCH: &str = "proposal-mismatch";

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Proposal {
        pub id: String,
        pub module: String,
        pub module_path: String,
        pub state: &'static str,
        pub base_hash: String,
        pub result_text: String,
        pub result_hash: String,
        pub prompt_refs: Value,
        pub decisions: Vec<String>,
        pub files: Vec<String>,
    }

    fn read_json_dir(dir: &Path) -> Vec<(String, Value)> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut found: Vec<(String, Value)> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            .filter_map(|path| {
                let stem = path.file_stem()?.to_str()?.to_string();
                let value = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
                Some((stem, value))
            })
            .collect();
        found.sort_by(|left, right| left.0.cmp(&right.0));
        found
    }

    fn effective_policy(workspace: &Path) -> Result<Value> {
        load_policy_file(workspace)
            .map(|(effective, _)| effective)
            .map_err(|failure| {
                error(
                    OutcomeCode::InvalidReceipt,
                    format!(
                        "the policy file is invalid, so no proposal can be judged approved: {}",
                        failure.detail
                    ),
                )
            })
    }

    fn subject_is(decision: &Value, id: &str) -> bool {
        decision["subject"]["kind"].as_str() == Some("proposal") && decision["subject"]["id"].as_str() == Some(id)
    }

    fn judge(
        stem: &str,
        draft: &Value,
        decisions: &[(String, Value)],
        effective: &Value,
        landed: &BTreeSet<String>,
    ) -> Option<Proposal> {
        let id = draft["id"].as_str()?.to_string();
        let values: Vec<Value> = decisions.iter().map(|(_, decision)| decision.clone()).collect();
        let approving: Vec<&String> = decisions
            .iter()
            .filter(|(_, decision)| subject_is(decision, &id) && decision["outcome"].as_str() == Some("approved"))
            .map(|(name, _)| name)
            .collect();
        let rejected = decisions
            .iter()
            .any(|(_, decision)| subject_is(decision, &id) && decision["outcome"].as_str() == Some("rejected"));
        let state = if landed.contains(&id) {
            "landed"
        } else if satisfied(effective, &values, "proposal", &id) {
            "approved-unrealized"
        } else if rejected {
            "rejected"
        } else {
            "proposed"
        };
        let mut files = vec![format!("{DRAFT_DIR}/proposals/{stem}.json")];
        files.extend(approving.iter().map(|name| format!("{DECISION_DIR}/{name}.json")));
        Some(Proposal {
            module: draft["module"].as_str()?.to_string(),
            module_path: draft["modulePath"].as_str()?.to_string(),
            state,
            base_hash: draft["base"].as_str().unwrap_or_default().to_string(),
            result_text: draft["result"]["text"].as_str()?.to_string(),
            result_hash: draft["result"]["hash"].as_str().unwrap_or_default().to_string(),
            prompt_refs: draft["promptRefs"].clone(),
            decisions: approving.into_iter().cloned().collect(),
            files,
            id,
        })
    }

    pub fn proposals(workspace: &Path, module: Option<&str>) -> Result<Vec<Proposal>> {
        let drafts: Vec<(String, Value)> = read_json_dir(&workspace.join(DRAFT_DIR).join("proposals"))
            .into_iter()
            .filter(|(_, draft)| module.is_none_or(|name| draft["module"].as_str() == Some(name)))
            .collect();
        if drafts.is_empty() {
            return Ok(Vec::new());
        }
        let effective = effective_policy(workspace)?;
        let decisions = read_json_dir(&workspace.join(DECISION_DIR));
        let landed: BTreeSet<String> = read_json_dir(&workspace.join(LANDED_DIR))
            .into_iter()
            .map(|(stem, _)| stem)
            .collect();
        Ok(drafts
            .iter()
            .filter_map(|(stem, draft)| judge(stem, draft, &decisions, &effective, &landed))
            .collect())
    }

    pub fn link(workspace: &Path, module: &str, prompt: Option<&[u8]>) -> Result<Option<Proposal>> {
        let approved: Vec<Proposal> = proposals(workspace, Some(module))?
            .into_iter()
            .filter(|proposal| proposal.state == "approved-unrealized")
            .collect();
        let Some(staged) = prompt.filter(|_| !approved.is_empty()) else {
            return Ok(None);
        };
        match approved.iter().find(|proposal| proposal.result_text.as_bytes() == staged) {
            Some(hit) => Ok(Some(hit.clone())),
            None => Err(mismatch(module, &approved, staged)),
        }
    }

    fn mismatch(module: &str, approved: &[Proposal], staged: &[u8]) -> CompilerError {
        error_with(
            OutcomeCode::InvalidCandidate,
            format!(
                "the staged prompt for module {module:?} is not the approved result of any approved-unrealized proposal on it; prose beyond the approval lands through its own proposal"
            ),
            json!({
                "refusal": MISMATCH,
                "module": module,
                "approvedProposals": approved.iter().map(|proposal| proposal.id.clone()).collect::<Vec<String>>(),
                "approvedResultHashes": approved.iter().map(|proposal| proposal.result_hash.clone()).collect::<Vec<String>>(),
                "stagedPromptHash": content_hash(&String::from_utf8_lossy(staged)),
            }),
        )
    }

    pub fn name_refusal(mut payload: Value) -> Value {
        if payload["refusal"].as_str() == Some(MISMATCH) {
            payload["outcome"] = json!(MISMATCH);
        }
        payload
    }

    fn refuse(detail: String) -> CompilerError {
        error(OutcomeCode::InvalidReceipt, detail)
    }

    pub fn realize(workspace: &Path, id: &str) -> Result<String> {
        let proposal = proposals(workspace, None)?
            .into_iter()
            .find(|proposal| proposal.id == id)
            .ok_or_else(|| refuse(format!("no drafted proposal has the id {id:?}")))?;
        if proposal.state != "approved-unrealized" {
            return Err(refuse(format!(
                "proposal {id:?} is {}, and only an approved-unrealized proposal writes its prose",
                proposal.state
            )));
        }
        let path = workspace.join(&proposal.module_path);
        let current = std::fs::read_to_string(&path)
            .map_err(|err| refuse(format!("{} is unreadable: {err}", proposal.module_path)))?;
        if current == proposal.result_text {
            return Ok(proposal.module_path);
        }
        if content_hash(&current) != proposal.base_hash {
            return Err(refuse(format!(
                "{} changed after proposal {id:?} was drafted against it; draft the amendment again",
                proposal.module_path
            )));
        }
        let staging = path.with_extension("napl.sas-tmp");
        std::fs::write(&staging, proposal.result_text.as_bytes())
            .and_then(|()| std::fs::rename(&staging, &path))
            .map_err(|err| refuse(format!("{} is not writable: {err}", proposal.module_path)))?;
        Ok(proposal.module_path)
    }

    pub fn annotate(mut entry: Value, workspace: &Path, kind: &str, id: &str, approved: bool) -> Value {
        if approved && kind == "proposal" {
            match realize(workspace, id) {
                Ok(path) => entry["realized"] = json!(path),
                Err(refusal) => entry["unrealized"] = json!(refusal.detail),
            }
        }
        entry
    }

    fn naming(proposal: &Proposal) -> Value {
        json!({
            "id": proposal.id,
            "decisions": proposal.decisions,
            "promptRefs": proposal.prompt_refs,
            "resultHash": proposal.result_hash,
        })
    }

    pub fn attach(mut receipt: Receipt, linked: Option<&Proposal>) -> Receipt {
        if let (Some(proposal), Some(reported)) = (linked, receipt.reported.as_object_mut()) {
            reported.insert("proposal".to_string(), naming(proposal));
        }
        receipt
    }

    fn write_landed(workspace: &Path, id: &str, record: &Value) -> std::io::Result<()> {
        let dir = workspace.join(LANDED_DIR);
        std::fs::create_dir_all(&dir)?;
        let staging = dir.join(format!("{id}.json.tmp"));
        std::fs::write(&staging, canonical_bytes(record))?;
        std::fs::rename(&staging, dir.join(format!("{id}.json")))
    }

    pub fn land(workspace: &Path, linked: Option<&Proposal>, payload: &mut Value) {
        let Some(proposal) = linked else {
            return;
        };
        let mut landed = naming(proposal);
        landed["module"] = json!(proposal.module);
        landed["transition"] = payload["transition"].clone();
        landed["receipt"] = payload["receipt"].clone();
        let written = write_landed(workspace, &proposal.id, &landed).is_ok();
        landed["state"] = json!(if written { "landed" } else { "approved-unrealized" });
        landed["landedRecordWritten"] = json!(written);
        payload["proposal"] = landed;
    }

    pub fn pending_view(workspace: &Path) -> Result<Value> {
        let pending: Vec<Value> = proposals(workspace, None)?
            .into_iter()
            .filter(|proposal| matches!(proposal.state, "proposed" | "approved-unrealized"))
            .map(|proposal| {
                json!({
                    "id": proposal.id,
                    "module": proposal.module,
                    "state": proposal.state,
                    "decisions": proposal.decisions,
                    "resultHash": proposal.result_hash,
                    "files": proposal.files,
                })
            })
            .collect();
        Ok(json!(pending))
    }
}
