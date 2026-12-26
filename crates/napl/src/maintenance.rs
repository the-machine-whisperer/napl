//! `gc`, `fsck`, and `restore`: the three maintenance derivations.
//!
//! All three are decisions over content. None of them consults a clock, a
//! process table, or a wall-time budget: a sweep keeps what a named head
//! reaches, an integrity pass reports what fails to verify, and a repair plan
//! either names an unambiguous move or blocks.

use std::collections::{BTreeMap, BTreeSet};

use napl_store::store_hash::{verify_object, ObjectKind};
use serde_json::{json, Value};

use crate::error::Result;
use crate::store_view::ObjectSource;

/// Every object reachable from a named head.
///
/// Reachability is the whole safety argument for `gc`: the sweep is the
/// complement of this set, so an object this walk reaches is never a candidate
/// for collection, whatever else is happening concurrently.
///
/// The closure is transitive and edge-agnostic. Starting at the named head it
/// walks every object it reaches and follows *every* hash-shaped string that
/// object carries, at whatever contract version wrote it: a snapshot's states, an
/// event's parents and content, a transition's new state and receipt and surface
/// and read set, a module state's output tree and surface and attribution record
/// and prompt blob, a tree's entries, a receipt's evidence. Reading edges
/// structurally rather than by a hard-coded key list is the point: an edge this
/// version does not understand is a reason to keep the object, never to sweep it,
/// so history recorded by an older or newer contract survives a sweep intact.
///
/// Past snapshots are named heads too. A snapshot is the addressable identity of
/// the workspace at one commit, the thing `napl prompt` pins a ref to, but no
/// object points *at* it, so a purely forward walk would sweep every head the
/// repository ever had. Any snapshot whose event this walk already reached is
/// therefore itself a root, and the closure runs to a fixpoint.
///
/// A recorded receipt is named the same indirect way. A transition names its
/// receipt by the semantic identity, which covers the semantic body alone so two
/// receipts differing only in reported telemetry name the same transition; the
/// object the store holds is the fuller one, provenance included, and no
/// reachable object carries its name. That is still an edge, derivable from the
/// receipt's own bytes, and an edge is a reason to keep: history's usage and
/// every price a reader can ask for live in exactly those objects, so sweeping
/// them would turn reported telemetry into a silent absence. Any receipt whose
/// semantic identity this walk reached is therefore a root too.
pub fn reachable_from_head(source: &dyn ObjectSource, head: &str) -> Result<BTreeSet<String>> {
    let mut roots = note_roots(source)?;
    roots.push(head.to_string());
    reachable_from(source, &roots)
}

/// Every object the attached notes keep, which is all a store with no head
/// reaches.
pub fn reachable_from_notes(source: &dyn ObjectSource) -> Result<BTreeSet<String>> {
    reachable_from(source, &note_roots(source)?)
}

/// Each attached note and the transition it is attached to.
fn note_roots(source: &dyn ObjectSource) -> Result<Vec<String>> {
    Ok(source
        .note_indexes()?
        .into_iter()
        .flat_map(|index| std::iter::once(index.transition).chain(index.notes))
        .collect())
}

fn reachable_from(source: &dyn ObjectSource, roots: &[String]) -> Result<BTreeSet<String>> {
    let mut reached: BTreeSet<String> = BTreeSet::new();
    close_over(source, roots, &mut reached)?;

    let snapshots = snapshot_events(source)?;
    let receipts = receipt_semantic_names(source)?;
    loop {
        let mut roots: Vec<String> = snapshots
            .iter()
            .filter(|(snapshot, event)| {
                !reached.contains(*snapshot) && reached.contains(*event)
            })
            .map(|(snapshot, _)| snapshot.clone())
            .collect();
        roots.extend(
            receipts
                .iter()
                .filter(|(receipt, semantic)| {
                    !reached.contains(*receipt) && reached.contains(*semantic)
                })
                .map(|(receipt, _)| receipt.clone()),
        );
        if roots.is_empty() {
            return Ok(reached);
        }
        close_over(source, &roots, &mut reached)?;
    }
}

/// Grow `reached` with the transitive closure of `roots`.
///
/// An absent or unverifiable object contributes no edges and stops the walk
/// there: `gc` reports what it can keep, and `fsck` is what reports damage.
fn close_over(
    source: &dyn ObjectSource,
    roots: &[String],
    reached: &mut BTreeSet<String>,
) -> Result<()> {
    let mut queue: Vec<String> = roots.to_vec();
    while let Some(name) = queue.pop() {
        if !crate::canon::is_object_name(&name) || !reached.insert(name.clone()) {
            continue;
        }
        let Some(bytes) = source.envelope(&name)? else {
            continue;
        };
        let Ok(verified) = verify_object(&name, &bytes) else {
            continue;
        };
        if verified.kind == ObjectKind::Blob {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&verified.payload) else {
            continue;
        };
        collect_hashes(&value, &mut queue);
    }
    Ok(())
}

/// Every hash-shaped string anywhere inside a record, in document order.
fn collect_hashes(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => {
            if crate::canon::is_object_name(text) {
                out.push(text.clone());
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_hashes(item, out);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect_hashes(item, out);
            }
        }
        _ => {}
    }
}

/// Every stored receipt paired with the semantic identity a transition names it
/// by, sorted by receipt.
///
/// A receipt whose bytes do not parse contributes no pairing, exactly as an
/// unverifiable object contributes no edges: this walk keeps what it can name and
/// leaves damage for fsck to report.
fn receipt_semantic_names(source: &dyn ObjectSource) -> Result<BTreeMap<String, String>> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for name in source.names()? {
        let Some(bytes) = source.envelope(&name)? else {
            continue;
        };
        let Ok(verified) = verify_object(&name, &bytes) else {
            continue;
        };
        if verified.kind != ObjectKind::Receipt {
            continue;
        }
        let Ok(receipt) = crate::receipt::parse_receipt(&verified.payload) else {
            continue;
        };
        let semantic = crate::receipt::receipt_semantic_hash(&receipt);
        if semantic != name {
            out.insert(name, semantic);
        }
    }
    Ok(out)
}

/// Every stored snapshot paired with the event it records, sorted by snapshot.
fn snapshot_events(source: &dyn ObjectSource) -> Result<BTreeMap<String, String>> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for name in source.names()? {
        let Some(bytes) = source.envelope(&name)? else {
            continue;
        };
        let Ok(verified) = verify_object(&name, &bytes) else {
            continue;
        };
        if verified.kind != ObjectKind::Snapshot {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&verified.payload) else {
            continue;
        };
        if let Some(event) = value["event"].as_str() {
            out.insert(name, event.to_string());
        }
    }
    Ok(out)
}

/// The sweep: every object no named head reaches, in canonical order.
pub fn plan_sweep(all: &BTreeSet<String>, reachable: &BTreeSet<String>) -> Vec<String> {
    all.difference(reachable).cloned().collect()
}

/// The canonical JSON body of a gc report.
pub fn gc_json(swept: &[String], kept: usize) -> Value {
    json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "kept": kept as u64,
        "swept": swept,
    })
}

/// The canonical JSON body of a repack report: the pack written, the objects it
/// holds, and the files removed behind it.
pub fn repack_json(outcome: &napl_store::store_io::RepackOutcome) -> Value {
    json!({
        "filesRemoved": outcome.files_removed as u64,
        "objectsPacked": outcome.objects_packed as u64,
        "pack": outcome.pack,
    })
}

/// The loose objects a named head reaches, decided without reading a pack.
///
/// Every object a pack holds was reachable when it was packed, and reachability
/// from the head only grows, so the walk treats a packed or absent name as
/// reached and stops there: it reads only the loose objects it reaches, and its
/// cost follows the loose area rather than the length of the history. The
/// reverse roots of the full walk are kept conservatively: a loose snapshot is
/// a root unless its event is itself loose and unreached, and every loose
/// receipt is a root, because the transition naming it may already be packed.
/// An object a packed object names was present when that object was packed and
/// was packed with it or before it, so the only loose object the full walk
/// reaches and this walk does not is one published after a packed object had
/// already named it while nothing new names it: the name was absent before
/// that publication and is absent again after the sweep. Anything this keeps
/// beyond the full walk is settled by the scheduled `gc`.
#[cfg(feature = "proto-packs")]
pub fn loose_reachable(
    source: &dyn ObjectSource,
    head: &str,
    loose: &BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    let candidates = loose_root_candidates(source, loose)?;
    let mut reached: BTreeSet<String> = BTreeSet::new();
    let mut named = note_roots(source)?;
    named.push(head.to_string());
    close_over_loose(source, &named, loose, &mut reached)?;
    loop {
        let roots: Vec<String> = candidates
            .iter()
            .filter(|(name, event)| {
                !reached.contains(name)
                    && event
                        .as_ref()
                        .is_none_or(|event| reached.contains(event) || !loose.contains(event))
            })
            .map(|(name, _)| name.clone())
            .collect();
        if roots.is_empty() {
            return Ok(reached.intersection(loose).cloned().collect());
        }
        close_over_loose(source, &roots, loose, &mut reached)?;
    }
}

/// Every loose snapshot paired with its event, and every loose receipt paired
/// with nothing: the loose objects that can be reverse roots.
#[cfg(feature = "proto-packs")]
fn loose_root_candidates(
    source: &dyn ObjectSource,
    loose: &BTreeSet<String>,
) -> Result<Vec<(String, Option<String>)>> {
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    for name in loose {
        let Some(bytes) = source.envelope(name)? else {
            continue;
        };
        let Ok(verified) = verify_object(name, &bytes) else {
            continue;
        };
        match verified.kind {
            ObjectKind::Receipt => out.push((name.clone(), None)),
            ObjectKind::Snapshot => {
                let Ok(value) = serde_json::from_slice::<Value>(&verified.payload) else {
                    continue;
                };
                if let Some(event) = value["event"].as_str() {
                    out.push((name.clone(), Some(event.to_string())));
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Grow `reached` with the closure of `roots`, reading only loose objects.
#[cfg(feature = "proto-packs")]
fn close_over_loose(
    source: &dyn ObjectSource,
    roots: &[String],
    loose: &BTreeSet<String>,
    reached: &mut BTreeSet<String>,
) -> Result<()> {
    let mut queue: Vec<String> = roots.to_vec();
    while let Some(name) = queue.pop() {
        if !crate::canon::is_object_name(&name) || !reached.insert(name.clone()) {
            continue;
        }
        if !loose.contains(&name) {
            continue;
        }
        let Some(bytes) = source.envelope(&name)? else {
            continue;
        };
        let Ok(verified) = verify_object(&name, &bytes) else {
            continue;
        };
        if verified.kind == ObjectKind::Blob {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&verified.payload) else {
            continue;
        };
        collect_hashes(&value, &mut queue);
    }
    Ok(())
}

/// The canonical JSON body of a scheduled gc's pack work: the packs it rolled,
/// the merged pack, and how many packs remain.
#[cfg(feature = "proto-packs")]
pub fn pack_gc_json(done: &napl_store::store_pack::PackGc, applied: bool) -> Value {
    json!({
        "applied": applied,
        "merged": repack_json(&done.merged),
        "packsAfter": done.packs_after as u64,
        "rolled": done.rolled,
    })
}

/// The canonical JSON body of the shipped gc schedule and the base in force.
#[cfg(feature = "proto-packs")]
pub fn schedule_json(schedule: &napl_store::store_pack::Schedule) -> Value {
    json!({
        "base": schedule.base,
        "baseSource": schedule.base_source.as_wire(),
        "gcEvery": schedule.gc_every,
    })
}

/// Translate a store failure met during a scheduled gc's pack work.
#[cfg(feature = "proto-packs")]
pub fn pack_store_error(err: napl_store::store_io::StoreIoError) -> crate::error::CompilerError {
    use napl_store::store_io::StoreIoError as Store;
    match err {
        Store::Io(detail) => crate::error::error(crate::error::OutcomeCode::IoError, detail),
        other => crate::error::error(crate::error::OutcomeCode::StoreIntegrity, other.to_string()),
    }
}

/// One integrity failure.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum FsckFinding {
    /// The object's bytes do not hash to its name, or its envelope is malformed.
    HashMismatch { object: String, detail: String },
    /// An event names a parent the store does not hold.
    MissingParent { event: String, parent: String },
    /// A recorded object names an object the store does not hold.
    MissingObject { from: String, missing: String },
    /// A pack's own name, its index, or one of its members is wrong.
    PackDamaged { pack: String, detail: String },
}

/// Verify every object's envelope and every causal parent link, and that every
/// attached note and the transition it names are present.
pub fn fsck(source: &dyn ObjectSource) -> Result<Vec<FsckFinding>> {
    let mut findings: Vec<FsckFinding> = Vec::new();
    let names = source.names()?;
    let present: BTreeSet<&String> = names.iter().collect();

    for name in &names {
        let Some(bytes) = source.envelope(name)? else {
            continue;
        };
        let verified = match verify_object(name, &bytes) {
            Ok(verified) => verified,
            Err(e) => {
                findings.push(FsckFinding::HashMismatch {
                    object: name.clone(),
                    detail: e.to_string(),
                });
                continue;
            }
        };
        if verified.kind == ObjectKind::Blob {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&verified.payload) else {
            continue;
        };
        if verified.kind == ObjectKind::Event {
            for parent in value["parents"].as_array().cloned().unwrap_or_default() {
                if let Some(parent) = parent.as_str() {
                    if !present.contains(&parent.to_string()) {
                        findings.push(FsckFinding::MissingParent {
                            event: name.clone(),
                            parent: parent.to_string(),
                        });
                    }
                }
            }
        }
        for referenced in structural_refs(verified.kind, &value) {
            if !present.contains(&referenced) {
                findings.push(FsckFinding::MissingObject {
                    from: name.clone(),
                    missing: referenced,
                });
            }
        }
    }
    for index in source.note_indexes()? {
        for note in &index.notes {
            if !present.contains(note) {
                findings.push(FsckFinding::MissingObject {
                    from: index.transition.clone(),
                    missing: note.clone(),
                });
            }
            if !present.contains(&index.transition) {
                findings.push(FsckFinding::MissingObject {
                    from: note.clone(),
                    missing: index.transition.clone(),
                });
            }
        }
    }
    findings.sort();
    findings.dedup();
    Ok(findings)
}

/// The objects a record structurally points at.
///
/// Only structural links count. A record also carries *keys* — a `baseStateKey`,
/// a `baseWorkspaceHash`, an `inputKey` — which are identities of states and
/// derivations rather than names of stored objects, and demanding that those
/// resolve would report a healthy store as broken.
fn structural_refs(kind: ObjectKind, value: &Value) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    let mut take = |name: Option<&str>| {
        if let Some(name) = name.filter(|n| crate::canon::is_object_name(n)) {
            out.insert(name.to_string());
        }
    };
    match kind {
        ObjectKind::Tree => {
            for entry in value["entries"].as_array().cloned().unwrap_or_default() {
                take(entry["hash"].as_str());
            }
        }
        ObjectKind::Snapshot => {
            for entry in value["states"].as_array().cloned().unwrap_or_default() {
                take(entry["state"].as_str());
            }
            #[cfg(feature = "proto-merge")]
            for name in merge_snapshot_refs(value) {
                take(Some(name.as_str()));
            }
        }
        ObjectKind::ModuleState => {
            take(value["outputTree"].as_str());
            take(value["surfaceHash"].as_str());
        }
        ObjectKind::Transition => {
            for key in ["newState", "receipt", "surface"] {
                take(value[key].as_str());
            }
        }
        ObjectKind::Event => take(value["content"].as_str()),
        _ => {}
    }
    out
}

/// The objects a snapshot names beyond its states under `proto-merge`: the event
/// that produced it and, for a merge snapshot, its parent snapshots.
#[cfg(feature = "proto-merge")]
fn merge_snapshot_refs(value: &Value) -> Vec<String> {
    let mut out: Vec<String> = value["event"].as_str().map(str::to_string).into_iter().collect();
    for parent in value["parents"].as_array().cloned().unwrap_or_default() {
        if let Some(parent) = parent.as_str() {
            out.push(parent.to_string());
        }
    }
    out
}

/// The `head-absent` finding (I-12 section 6 (c)): HEAD names a snapshot the
/// store does not hold, or an object that is not a snapshot.
#[cfg(feature = "proto-merge")]
pub fn head_findings(source: &dyn ObjectSource) -> Result<Vec<Value>> {
    let Some(head) = source.head()? else {
        return Ok(Vec::new());
    };
    let detail = match source.envelope(&head)? {
        None => "HEAD names a snapshot the store does not hold",
        Some(bytes) => match verify_object(&head, &bytes) {
            Ok(verified) if verified.kind == ObjectKind::Snapshot => return Ok(Vec::new()),
            Ok(_) => "HEAD names an object that is not a snapshot",
            Err(_) => "HEAD names an object whose bytes do not verify",
        },
    };
    Ok(vec![json!({ "detail": detail, "head": head, "kind": "head-absent" })])
}

/// The canonical JSON body of an fsck report.
pub fn fsck_json(findings: &[FsckFinding]) -> Value {
    let entries: Vec<Value> = findings
        .iter()
        .map(|finding| match finding {
            FsckFinding::HashMismatch { object, detail } => json!({
                "detail": detail,
                "kind": "hash-mismatch",
                "object": object,
            }),
            FsckFinding::MissingParent { event, parent } => json!({
                "event": event,
                "kind": "missing-parent",
                "parent": parent,
            }),
            FsckFinding::MissingObject { from, missing } => json!({
                "from": from,
                "kind": "missing-object",
                "missing": missing,
            }),
            FsckFinding::PackDamaged { pack, detail } => json!({
                "detail": detail,
                "kind": "pack-damaged",
                "pack": pack,
            }),
        })
        .collect();
    json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "findings": entries,
        "healthy": findings.is_empty(),
    })
}

/// One `path -> blob` fact, from the committed state or from the working tree.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct FileFact {
    pub path: String,
    pub hash: String,
}

/// One step of a repair plan.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum RestoreStep {
    /// The content is present at the wrong path and exactly one candidate
    /// explains it.
    Move { from: String, to: String },
    /// The content is not at its path; reinstall it from the committed state.
    Write { path: String, hash: String },
}

/// A repair plan, or the reason there is no unambiguous one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestorePlan {
    Apply(Vec<RestoreStep>),
    Blocked {
        path: String,
        candidates: Vec<String>,
    },
}

/// Derive a repair plan from persisted evidence alone.
///
/// A missing file whose exact content sits at exactly one unexpected path is an
/// unambiguous move and installs. Two candidates is an ambiguity, and ambiguity
/// blocks: liveness and wall time never get a vote. A file the committed state
/// does not own is the user's, a prompt, a manifest or work not yet committed,
/// so no plan ever removes one.
pub fn plan_restore(expected: &[FileFact], observed: &[FileFact]) -> RestorePlan {
    let expected_paths: BTreeSet<&String> = expected.iter().map(|f| &f.path).collect();
    let observed_by_path: BTreeMap<&String, &String> =
        observed.iter().map(|f| (&f.path, &f.hash)).collect();

    let mut steps: Vec<RestoreStep> = Vec::new();
    for want in expected {
        if observed_by_path.get(&want.path) == Some(&&want.hash) {
            continue;
        }
        if observed_by_path.contains_key(&want.path) {
            steps.push(RestoreStep::Write {
                path: want.path.clone(),
                hash: want.hash.clone(),
            });
            continue;
        }
        let mut candidates: Vec<String> = observed
            .iter()
            .filter(|found| found.hash == want.hash && !expected_paths.contains(&found.path))
            .map(|found| found.path.clone())
            .collect();
        candidates.sort();
        candidates.dedup();
        match candidates.len() {
            0 => steps.push(RestoreStep::Write {
                path: want.path.clone(),
                hash: want.hash.clone(),
            }),
            1 => steps.push(RestoreStep::Move {
                from: candidates[0].clone(),
                to: want.path.clone(),
            }),
            _ => {
                return RestorePlan::Blocked {
                    path: want.path.clone(),
                    candidates,
                }
            }
        }
    }

    steps.sort();
    RestorePlan::Apply(steps)
}

/// The repair plan over owned files and derived projections together.
///
/// A projection is a function of the committed states, so one that is missing or
/// altered is written again, and its path never serves as the source of a move.
pub fn plan_repair(
    expected: &[FileFact],
    derived: &[FileFact],
    observed: &[FileFact],
) -> RestorePlan {
    let derived_paths: BTreeSet<&String> = derived.iter().map(|f| &f.path).collect();
    let movable: Vec<FileFact> = observed
        .iter()
        .filter(|found| !derived_paths.contains(&found.path))
        .cloned()
        .collect();
    match plan_restore(expected, &movable) {
        RestorePlan::Apply(mut steps) => {
            steps.extend(
                derived
                    .iter()
                    .filter(|want| !observed.contains(want))
                    .map(|want| RestoreStep::Write {
                        path: want.path.clone(),
                        hash: want.hash.clone(),
                    }),
            );
            steps.sort();
            RestorePlan::Apply(steps)
        }
        blocked => blocked,
    }
}

/// The canonical JSON body of a restore plan, `applied` once its steps have been
/// performed.
pub fn restore_json(plan: &RestorePlan, applied: bool) -> Value {
    match plan {
        RestorePlan::Blocked { path, candidates } => json!({
            "candidates": candidates,
            "contractVersion": crate::version::CONTRACT_VERSION,
            "outcome": "blocked",
            "path": path,
        }),
        RestorePlan::Apply(steps) => {
            let entries: Vec<Value> = steps
                .iter()
                .map(|step| match step {
                    RestoreStep::Move { from, to } => {
                        json!({ "from": from, "op": "move", "to": to })
                    }
                    RestoreStep::Write { path, hash } => {
                        json!({ "hash": hash, "op": "write", "path": path })
                    }
                })
                .collect();
            json!({
                "contractVersion": crate::version::CONTRACT_VERSION,
                "outcome": if applied { "applied" } else { "plan" },
                "steps": entries,
            })
        }
    }
}
