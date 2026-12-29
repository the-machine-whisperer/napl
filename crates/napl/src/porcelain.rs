//! The read commands and the maintenance commands.
//!
//! Every read resolves HEAD exactly once and then answers entirely from objects
//! reachable from that snapshot. No read creates a directory, takes a lock, or
//! writes a byte, so the whole read surface works on a read-only filesystem.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::blame::{blame, blame_json, untracked_json, Revision};
use crate::compile::{
    compile, graph_for, install_index, read_surface_items, state_of, verdict as pending_verdict,
};
use crate::cost::{cost_report, line_from_reported, CostLine};
use crate::error::{error, OutcomeCode, Result};
use crate::graph::{topological_levels, Graph};
use crate::kinds::ModuleKind;
use crate::lint::{lint, lint_json, with_covers, Analysis, LintInput, LintReport};
use crate::maintenance::{
    fsck, fsck_json, gc_json, note_repairs, note_repairs_json, plan_repair, plan_sweep,
    reachable_with, restore_json, unmerged_snapshots, unmerged_tips, FileFact, RestorePlan,
    RestoreStep,
};
use crate::objects::{
    event_transition, read_module_state, snapshot_event, snapshot_migrations, snapshot_states,
    walk_events, ModuleState,
};
use crate::receipt::normalize_reported;
use crate::slice::receipt_requirements;
use crate::store_view::{flatten_tree, get_blob, get_json, get_object, has_object, ObjectSource};
use crate::surface::surface_json;
use crate::target::{
    builtin_target, is_manifest_path, owned_globs, placement_root, projection_owned_paths,
    TargetDef,
};
use crate::textdiff::render_drift;
use napl_store::store_hash::ObjectKind;
use serde_json::{json, Value};

use crate::disk::{self, Store};
use crate::workspace::{read_working_text, vanished};

/// A snapshot-consistent status report for one target: observation, zero
/// mutation.
pub fn status(workspace: &Path, target: &str) -> Result<Value> {
    let store = disk::open(workspace);
    let head = store.head()?;
    let states = match &head {
        Some(snapshot) => snapshot_states(&store, snapshot)?,
        None => BTreeMap::new(),
    };
    let sources = crate::scrub::sources(workspace)?;
    let artifact = compile(&store, &sources, target, None)?;
    let pending: Vec<String> = artifact
        .slices
        .iter()
        .map(|slice| slice.module.clone())
        .collect();
    let frontier: BTreeSet<String> = pending.iter().cloned().collect();
    let target_def = builtin_target(target)?;
    let installs = install_index(&store, head.as_deref())?;
    let docs_drifted = crate::staging::docs_drift(workspace)?;

    let mut modules: Vec<Value> = Vec::new();
    for ((state_target, module), state_hash) in &states {
        if state_target != target {
            continue;
        }
        let state = read_module_state(&store, state_hash)?;
        let freshness = attribution_freshness(Some(&state), module, target, &sources);
        let prompt_stale = freshness["status"].as_str() != Some("fresh");
        let ends = both_ends(
            workspace,
            &store,
            &state,
            prompt_stale,
            &pending_body(&sources, module),
        )?;
        let is_pending = pending.contains(module);
        let verdict = pending_verdict(
            &store,
            &sources,
            &target_def,
            module,
            &states,
            &installs,
            &frontier,
            ends.drift,
        )?;
        let (reason, reasons, reland) = verdict.json_fields(is_pending);
        modules.push(json!({
            "attribution": freshness,
            "baseStateKey": state_hash,
            "docsDrift": docs_drifted.contains(&(target.to_string(), module.clone())),
            "drift": ends.drift,
            "inputKey": state.input_key,
            "module": module,
            "outputTree": state.output_tree,
            "pending": is_pending,
            "pendingReason": reason,
            "pendingReasons": reasons,
            "relandIdenticalBytes": reland,
            "sliceHash": state.slice_hash,
            "staleReferences": ends.stale_references as u64,
            "surfaceHash": state.surface_hash,
        }));
    }
    let (rows, waiting) = crate::kinds::status_rows(workspace, &store, &sources, &states)?;
    modules.extend(rows);
    let mut pending = pending;
    pending.extend(waiting);
    let mut report = json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "head": head,
        "manifestDiagnostics": manifest_diagnostics(workspace, target, &sources),
        "modules": modules,
        "pending": pending,
        "target": target,
    });
    let held_twice = crate::merge::held_twice(&store, &states)?;
    if !held_twice.is_empty() {
        report["heldTwice"] = json!(crate::merge::held_twice_json(&held_twice));
    }
    let drift = crate::drift::report(workspace)?;
    if drift["findings"]
        .as_array()
        .is_some_and(|findings| !findings.is_empty())
    {
        report["driftFindings"] = drift["findings"].clone();
    }
    let waiting = crate::verdicts::awaiting_direction(workspace)?;
    if !waiting.is_empty() {
        report["awaitingDirection"] = Value::Array(waiting);
    }
    if let Some((member, open)) = crate::proposals::status_view(workspace) {
        report[member] = open;
    }
    if let Some(sync) = sync_state(workspace) {
        report["sync"] = sync;
    }
    say_unowned(
        &mut report,
        &crate::staging::unowned_files(workspace, &store, &target_def, &sources)?,
    );
    Ok(report)
}

/// The source files no module owns, said only when there are some.
pub(crate) fn say_unowned(answer: &mut Value, unowned: &[String]) {
    if !unowned.is_empty() {
        answer["unownedFiles"] = json!(unowned);
    }
}

/// The hosted head `napl-sync` last saw, when it has recorded one.
fn sync_state(workspace: &Path) -> Option<Value> {
    let bytes = std::fs::read(workspace.join(disk::SYNC_STATE_FILE)).ok()?;
    let recorded: Value = serde_json::from_slice(&bytes).ok()?;
    let mut shown = serde_json::Map::new();
    for member in ["branch", "local", "remote", "relation"] {
        if let Some(value) = recorded.get(member).filter(|value| value.is_string()) {
            shown.insert(member.to_string(), value.clone());
        }
    }
    (!shown.is_empty()).then_some(Value::Object(shown))
}

/// The end of support a server last told `napl-sync` about, from the file it
/// keeps. Status reads that file and asks nothing.
pub(crate) fn client_notice(workspace: &Path) -> Option<Value> {
    let bytes = std::fs::read(workspace.join(disk::SYNC_NOTICE_FILE)).ok()?;
    let recorded: Value = serde_json::from_slice(&bytes).ok()?;
    let ended = recorded
        .get("supportEnded")
        .filter(|value| value.is_string())?;
    let mut shown = json!({ "supportEnded": ended });
    if let Some(link) = recorded.get("link").filter(|value| value.is_string()) {
        shown["link"] = link.clone();
    }
    Some(shown)
}

/// What status observes about a module's code side, so status judges both ends.
///
/// `drift` is true when the committed output differs from the working tree, and
/// `stale_references` counts the module's references reading stale right now. Both
/// come from the derivations `diff` and the language server already serve, which
/// is the whole point: status can never read clean while the query surface reads
/// stale, because there is one derivation and not two.
struct BothEnds {
    drift: bool,
    stale_references: usize,
}

fn both_ends(
    workspace: &Path,
    store: &Store,
    state: &ModuleState,
    prompt_stale: bool,
    pending_body: &str,
) -> Result<BothEnds> {
    let mut drift = false;
    let mut drifted_paths: BTreeSet<String> = BTreeSet::new();
    if has_object(store, &state.output_tree) {
        for (path, (blob, _mode)) in flatten_tree(store, &state.output_tree)? {
            let bytes = std::fs::read(workspace.join(&path)).ok();
            if crate::attribution::code_drifted(Some(blob.as_str()), bytes.as_deref()) {
                drift = true;
                drifted_paths.insert(path);
            }
        }
    }
    let entries = match &state.attribution {
        Some(recorded) if has_object(store, &recorded.record) => {
            let bytes = get_blob(store, &recorded.record)?;
            crate::attribution::parse(&String::from_utf8_lossy(&bytes))
                .map(|record| record.entries)
                .unwrap_or_default()
        }
        _ => Vec::new(),
    };
    let mut stale_references = 0usize;
    for entry in &entries {
        let working = entry
            .file
            .as_ref()
            .and_then(|file| std::fs::read(workspace.join(file)).ok());
        let code_drift = entry
            .file
            .as_ref()
            .map(|file| drifted_paths.contains(file))
            .unwrap_or(false);
        if crate::attribution::entry_reference_status(
            entry,
            prompt_stale,
            false,
            code_drift,
            working.as_deref(),
            pending_body,
        )
        .stale
        {
            stale_references += 1;
        }
    }
    Ok(BothEnds {
        drift,
        stale_references,
    })
}

/// The module's pending normalized prompt body, or the empty body when the
/// workspace no longer has a prompt for it.
fn pending_body(sources: &[crate::source::SourceModule], module: &str) -> String {
    sources
        .iter()
        .find(|source| source.module == module)
        .map(|source| source.normalized_body.clone())
        .unwrap_or_default()
}

/// The module PLAN beside the module's live STATE.
///
/// The plan is the invariant requirements a conforming implementation derives
/// from the working tree's prompts alone: owned globs, placement root, projection
/// ownership, receipt requirements, wave position, never a candidate-dependent
/// fact, which is `add`'s job. The state is what is true of the module right now:
/// tracked or pending, drift, stale reference count, attribution status. The
/// command named status never answers with a plan alone.
///
/// The payload also carries the derived entry-file projection, path and exact
/// content, computed the way commit computes it but over the working tree, so the
/// line a new file needs in a shared entry file is read from the tool rather than
/// composed by hand.
pub fn module_plan(workspace: &Path, target_name: &str, module: &str) -> Result<Value> {
    let mut report = planned(workspace, target_name, module)?;
    let waiting: Vec<Value> = crate::verdicts::awaiting_direction(workspace)?
        .into_iter()
        .filter(|one| one["module"].as_str() == Some(module))
        .collect();
    if !waiting.is_empty() {
        report["awaitingDirection"] = Value::Array(waiting);
    }
    say_unowned(
        &mut report,
        &crate::staging::unowned_files(
            workspace,
            &disk::open(workspace),
            &builtin_target(target_name)?,
            &crate::scrub::sources(workspace)?,
        )?,
    );
    Ok(report)
}

fn planned(workspace: &Path, target_name: &str, module: &str) -> Result<Value> {
    let sources = crate::scrub::sources(workspace)?;
    let target = builtin_target(target_name)?;
    let source = sources.iter().find(|s| s.module == module).ok_or_else(|| {
        error(
            OutcomeCode::MappingIntegrity,
            format!("module {module:?} has no prompt file in the workspace"),
        )
    })?;
    if source.kind != ModuleKind::Generated {
        return crate::kinds::plan(workspace, source);
    }
    let graph = graph_for(&sources, target_name)?;
    let levels = topological_levels(&graph)?;
    let wave = *levels.get(module).ok_or_else(|| {
        error(
            OutcomeCode::MappingIntegrity,
            format!("module {module:?} is not in the graph for target {target_name:?}"),
        )
    })?;
    let root = placement_root(source);

    let store = disk::open(workspace);
    let artifact = compile(&store, &sources, target_name, None)?;
    let pending = artifact.slices.iter().any(|slice| slice.module == module);
    let frontier: BTreeSet<String> = artifact
        .slices
        .iter()
        .map(|slice| slice.module.clone())
        .collect();
    let head = store.head()?;
    let head_states = crate::compile::head_states(&store, head.as_deref())?;
    let installs = install_index(&store, head.as_deref())?;
    let committed = committed_state(&store, target_name, module)?;
    let state = match &committed {
        Some(state) => {
            let freshness = attribution_freshness(Some(state), module, target_name, &sources);
            let prompt_stale = freshness["status"].as_str() != Some("fresh");
            let ends = both_ends(
                workspace,
                &store,
                state,
                prompt_stale,
                &pending_body(&sources, module),
            )?;
            let verdict = pending_verdict(
                &store,
                &sources,
                &target,
                module,
                &head_states,
                &installs,
                &frontier,
                ends.drift,
            )?;
            let (reason, reasons, reland) = verdict.json_fields(pending);
            json!({
                "attribution": freshness,
                "docsDrift": crate::staging::docs_drift(workspace)?
                    .contains(&(target_name.to_string(), module.to_string())),
                "drift": ends.drift,
                "pending": pending,
                "pendingReason": reason,
                "pendingReasons": reasons,
                "relandIdenticalBytes": reland,
                "staleReferences": ends.stale_references as u64,
                "tracked": true,
            })
        }
        None => {
            let verdict = pending_verdict(
                &store,
                &sources,
                &target,
                module,
                &head_states,
                &installs,
                &frontier,
                false,
            )?;
            let (reason, reasons, reland) = verdict.json_fields(pending);
            json!({
                "attribution": attribution_freshness(None, module, target_name, &sources),
                "docsDrift": false,
                "drift": false,
                "pending": pending,
                "pendingReason": reason,
                "pendingReasons": reasons,
                "relandIdenticalBytes": reland,
                "staleReferences": 0,
                "tracked": false,
            })
        }
    };

    let projection = working_tree_projection(workspace, &store, &target, &sources, module, &root)?;
    let mut report = json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "module": module,
        "plan": {
            "firstOutput": first_output(&target, &root, module),
            "ownedGlobs": owned_globs(&target, &root),
            "placementRoot": root,
            "projectionOwned": projection_owned_paths(&target, &root),
            "projections": projection_labels(&target, &root),
            "receiptRequirements": receipt_requirements(),
            "wave": wave as u64,
        },
        "state": state,
        "target": target_name,
    });
    if let Some((path, bytes)) = projection {
        report["plan"]["projection"] = json!({
            "content": String::from_utf8_lossy(&bytes),
            "ownership": PROJECTION_OWNERSHIP,
            "owner": PROJECTION_OWNER,
            "path": path,
            "userSupplied": false,
        });
    }
    Ok(report)
}

/// What a projection path is, said in the plan every time one is mentioned.
///
/// The obvious wrong first move in a cold module is to hand-write the crate's
/// entry file, because it is the file that visibly has to change for a new
/// source file to be reachable. It is derived, it is owned by no module, and a
/// candidate carrying it is rejected. Saying so beside the path is cheaper than
/// the rejection that would otherwise teach it.
pub const PROJECTION_OWNERSHIP: &str = "tool-derived";
pub const PROJECTION_OWNER: &str =
    "no module: commit writes this path's `pub mod` lines and `registry()` from the crate's committed module file sets and keeps every other line; it is never user-supplied, and a candidate that carries it is rejected as invalid-candidate";

/// Every projection path this module's crate has, each labeled for what it is.
pub fn projection_labels(target: &TargetDef, root: &str) -> Vec<Value> {
    projection_owned_paths(target, root)
        .into_iter()
        .map(|path| {
            json!({
                "ownership": PROJECTION_OWNERSHIP,
                "owner": PROJECTION_OWNER,
                "path": path,
                "userSupplied": false,
            })
        })
        .collect()
}

/// One concrete legal first output path for a module: the module's own name
/// under the target's source directory, inside the placement root.
///
/// A plan that lists globs and a projection but no example leaves the author to
/// pick a path and find out afterwards whether it was ownable. Naming one that
/// certainly is turns the first move into a copy.
pub fn first_output(target: &TargetDef, root: &str, module: &str) -> Value {
    let path = crate::paths::join_root(
        root,
        &format!(
            "{}/{}.{}",
            target.source_dir,
            crate::paths::encode_name(module),
            target.source_extension
        ),
    );
    json!({
        "detail": "one concrete path this module may own: its own name under the target's source directory, inside the placement root; any path matching the owned globs that is not a projection or a manifest is equally legal",
        "path": path,
    })
}

/// The crate's entry-file projection as commit would derive it if this module
/// were committed from the working tree right now.
///
/// The inputs are the other modules' committed file sets plus this module's
/// working-tree files, and the command providers are read the same way: from the
/// other modules' recorded surfaces plus this module's working-tree surface. That
/// is what makes the answer useful for a file that is new: a projection derived
/// from committed state alone could never name it, and naming it is the whole
/// question a reader asks here.
fn working_tree_projection(
    workspace: &Path,
    store: &Store,
    target: &TargetDef,
    sources: &[crate::source::SourceModule],
    module: &str,
    root: &str,
) -> Result<Option<(String, Vec<u8>)>> {
    let src_root = crate::paths::join_root(root, &target.source_dir);
    let mut files: Vec<String> = Vec::new();
    let mut providers: Vec<String> = Vec::new();

    let states = match store.head()? {
        Some(head) => snapshot_states(store, &head)?,
        None => BTreeMap::new(),
    };
    for ((state_target, other), hash) in &states {
        if state_target != &target.name || other == module {
            continue;
        }
        let state = read_module_state(store, hash)?;
        if !has_object(store, &state.output_tree) {
            continue;
        }
        let owned: Vec<String> = flatten_tree(store, &state.output_tree)?
            .into_keys()
            .collect();
        if !owned
            .iter()
            .any(|path| crate::paths::is_under(path, &src_root))
        {
            continue;
        }
        files.extend(owned);
        for item in read_surface_items(store, &state.surface_hash)? {
            if let Some(provider) = command_provider(&item.kind, &item.path) {
                providers.push(provider);
            }
        }
    }

    let working = working_owned_files(workspace, store, target, sources, module)?;
    for item in crate::surface::extract_surface(target, root, &working)? {
        if let Some(provider) = command_provider(&item.kind, &item.path) {
            providers.push(provider);
        }
    }
    let written: BTreeSet<String> = working.into_keys().collect();
    files.extend(written.iter().cloned());
    let change = crate::transaction::Change {
        written: &written,
        retired: &[],
    };
    crate::transaction::project_entry(workspace, target, root, &files, &providers, &change)
}

/// The module stem a surface item declares a command table for, when it declares
/// one: the convention is one `commands` function per module file.
fn command_provider(kind: &str, path: &str) -> Option<String> {
    if kind != "fn" {
        return None;
    }
    let prefix = path.strip_suffix("::commands")?;
    (!prefix.is_empty() && !prefix.contains(' ')).then(|| prefix.to_string())
}

/// A module's owned files as they sit in the working tree: the committed paths
/// read from disk, plus the paths under its globs no module has committed.
fn working_owned_files(
    workspace: &Path,
    store: &Store,
    target: &TargetDef,
    sources: &[crate::source::SourceModule],
    module: &str,
) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut out: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    if let Some(state) = committed_state(store, &target.name, module)? {
        if has_object(store, &state.output_tree) {
            for path in flatten_tree(store, &state.output_tree)?.into_keys() {
                if let Ok(bytes) = std::fs::read(workspace.join(&path)) {
                    out.insert(path, bytes);
                }
            }
        }
    }
    for path in crate::staging::unclaimed_working_paths(workspace, store, target, module, sources)?
    {
        if let Ok(bytes) = std::fs::read(workspace.join(&path)) {
            out.insert(path, bytes);
        }
    }
    Ok(out)
}

/// Observe, never mutate, the manifest/placement mismatches the toolchain now
/// only diagnoses: a module placed in a crate the workspace manifest does not
/// list, or a crate directory missing a manifest. Manifests are user-owned
/// seams, so these are reports, not writes.
fn manifest_diagnostics(
    workspace: &Path,
    target_name: &str,
    sources: &[crate::source::SourceModule],
) -> Vec<Value> {
    let Ok(target) = builtin_target(target_name) else {
        return Vec::new();
    };
    let members = workspace_members(workspace, &target);
    let mut roots: Vec<String> = sources
        .iter()
        .filter(|source| source.kind == ModuleKind::Generated)
        .map(placement_root)
        .collect();
    roots.sort();
    roots.dedup();
    let mut out: Vec<Value> = Vec::new();
    for root in roots {
        if root.is_empty() {
            continue;
        }
        if let Some(members) = &members {
            if !members.contains(&root) {
                out.push(manifest_diagnostic(
                    &root,
                    &target.manifest_file,
                    "crate-not-listed-in-workspace-manifest",
                    &format!("the crate {root:?} holds a placed module but the workspace manifest does not list it as a member"),
                ));
            }
        }
        let manifest = workspace.join(&root).join(&target.manifest_file);
        if !manifest.is_file() {
            out.push(manifest_diagnostic(
                &root,
                &crate::paths::join_root(&root, &target.manifest_file),
                "crate-directory-missing-manifest",
                &format!(
                    "the crate directory {root:?} receives placed modules but has no manifest"
                ),
            ));
        }
    }
    out
}

/// One manifest observation, which always locates the file it means.
///
/// A manifest is a user-owned seam: the toolchain never writes one, so a
/// diagnostic that only alluded to "the manifest" would leave the reader hunting
/// for the file they are the only one allowed to edit. Every diagnostic therefore
/// carries the exact workspace-relative path and says plainly whose file it is.
fn manifest_diagnostic(crate_root: &str, manifest: &str, observation: &str, detail: &str) -> Value {
    json!({
        "crate": crate_root,
        "detail": detail,
        "manifest": manifest,
        "observation": observation,
        "owner": "user",
        "remedy": format!("{manifest} is yours to edit; the toolchain diagnoses manifests and never writes them"),
    })
}

/// The crate directories the workspace-root manifest lists as members, or
/// `None` when there is no readable workspace manifest to compare against.
fn workspace_members(workspace: &Path, target: &TargetDef) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(workspace.join(&target.manifest_file)).ok()?;
    let mut members: Vec<String> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim().trim_end_matches(',');
        if let Some(inner) = trimmed
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
        {
            if !is_manifest_path(target, inner) && inner.contains('/') {
                members.push(inner.to_string());
            }
        }
    }
    Some(members)
}

/// Classify a module's attribution freshness and, when it is not fresh, name the
/// exact fix.
///
/// It is a pure observation over content already resolved: an absent record, a
/// record installed unproven, or a record whose recorded prompt hash no longer
/// matches the current normalized body all read as needing a fresh commit. A
/// record proven against the body still on disk is fresh.
fn attribution_freshness(
    state: Option<&ModuleState>,
    module: &str,
    target: &str,
    sources: &[crate::source::SourceModule],
) -> Value {
    let directive = json!({
        "command": "commit",
        "directive": format!(
            "commit module {module:?} for target {target:?} with a fresh attribution update"
        ),
        "module": module,
        "target": target,
    });
    match state.and_then(|state| state.attribution.as_ref()) {
        None => json!({ "fix": directive, "status": "absent" }),
        Some(attribution) => {
            let current = sources
                .iter()
                .find(|source| source.module == module)
                .map(|source| source.normalized_source_hash.as_str());
            if attribution.stale {
                json!({
                    "fix": directive,
                    "reason": "installed with --no-verify",
                    "status": "stale",
                })
            } else if current != Some(attribution.prompt_hash.as_str()) {
                json!({
                    "fix": directive,
                    "reason": "the prompt changed since the attribution was recorded",
                    "status": "stale",
                })
            } else {
                json!({ "status": "fresh" })
            }
        }
    }
}

/// The causal history reachable from HEAD, optionally narrowed to one module.
///
/// The `ordinal` field is a presentation device computed from the causal graph
/// at read time. It is never stored and never enters an identity.
pub fn log(workspace: &Path, module: Option<&str>) -> Result<Value> {
    let store = disk::open(workspace);
    let Some(head) = store.head()? else {
        return Ok(json!({
            "contractVersion": crate::version::CONTRACT_VERSION,
            "entries": [],
            "head": Value::Null,
        }));
    };
    let mut entries: Vec<Value> = Vec::new();
    for (ordinal, event) in causal_order(&store, &head)?.iter().enumerate() {
        let transition_id = event_transition(&store, event)?;
        let transition = get_json(&store, &transition_id, ObjectKind::Transition)?;
        if let Some(wanted) = module {
            if transition["module"].as_str() != Some(wanted) {
                continue;
            }
        }
        entries.push(json!({
            "event": event,
            "module": transition["module"],
            "newState": transition["newState"],
            "noteCount": attached_notes(&store, &transition_id)?.len() as u64,
            "ordinal": ordinal as u64,
            "referenceCount": transition_references(&store, &transition)?.len() as u64,
            "target": transition["target"],
            "transition": transition_id,
            "writeSet": transition["writeSet"],
        }));
    }
    Ok(json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "entries": entries,
        "head": head,
        "inspect": {
            "command": "napl show <transition>",
            "detail": "the full text of a transition's notes and reference entries is served by `napl show <transition>`, one named hop from any entry's transition hash",
        },
    }))
}

/// Describe any stored object: its kind and, for JSON kinds, its payload.
///
/// A transition also lists the notes attached to it inline, hash and text, so a
/// note attached is a note findable: nobody should have to know that notes live
/// behind an index and are stored as blobs in order to read one back.
pub fn show(workspace: &Path, hash: &str) -> Result<Value> {
    let store = disk::open(workspace);
    let (kind, payload) = get_object(&store, hash)?;
    let payload = printable(kind, payload);
    let body = if kind == ObjectKind::Blob {
        json!({ "bytes": payload.len() as u64 })
    } else {
        serde_json::from_slice(&payload).map_err(|e| {
            error(
                OutcomeCode::StoreIntegrity,
                format!("object {hash} is not JSON: {e}"),
            )
        })?
    };
    let mut out = json!({
        "body": body,
        "contractVersion": crate::version::CONTRACT_VERSION,
        "hash": hash,
        "kind": kind.as_wire(),
    });
    if kind == ObjectKind::Transition {
        out["notes"] = Value::Array(attached_notes(&store, hash)?);
        out["references"] = Value::Array(transition_references(&store, &out["body"])?);
    }
    Ok(out)
}

/// The reference entries one transition introduced, served inline.
///
/// A reference attached to a transition is exactly as findable as a note
/// attached to one: both are provenance riding a transition, and both are read
/// here rather than through plumbing. What this transition introduced is the
/// difference between its new state's attribution record and the record its base
/// state carried, so a commit that merely carried the module's existing
/// references forward lists none and a capture verb's transition lists the one it
/// recorded. A base that cannot be resolved degrades to the whole new record
/// rather than erroring, the way every other read here degrades.
fn transition_references(store: &Store, body: &Value) -> Result<Vec<Value>> {
    let Some(new_state) = body["newState"].as_str() else {
        return Ok(Vec::new());
    };
    let Some(record) = state_attribution_entries(store, new_state)? else {
        return Ok(Vec::new());
    };
    let base = match body["baseStateKey"].as_str() {
        Some(base) => state_attribution_entries(store, base)?.unwrap_or_default(),
        None => Vec::new(),
    };
    Ok(record
        .into_iter()
        .filter(|entry| !base.contains(entry))
        .map(|entry| entry.as_json())
        .collect())
}

/// The attribution entries a module state's record carries, or `None` when the
/// state names no record or the record is not readable.
fn state_attribution_entries(
    store: &Store,
    state_hash: &str,
) -> Result<Option<Vec<crate::attribution::Entry>>> {
    if !has_object(store, state_hash) {
        return Ok(None);
    }
    let state = read_module_state(store, state_hash)?;
    let Some(attribution) = state.attribution else {
        return Ok(None);
    };
    if !has_object(store, &attribution.record) {
        return Ok(None);
    }
    let bytes = get_blob(store, &attribution.record)?;
    Ok(crate::attribution::parse(&String::from_utf8_lossy(&bytes)).map(|record| record.entries))
}

/// The notes attached to one transition, each as its blob name and its text.
///
/// The index is a plain list of blob names beside the store, so a missing index
/// is simply no notes, and a note whose blob is absent is left to fsck to
/// report: a reader degrades rather than erroring, as every other read here
/// does.
fn attached_notes(store: &Store, transition: &str) -> Result<Vec<Value>> {
    let mut out: Vec<Value> = Vec::new();
    for name in disk::attached_note_names(store, transition)? {
        if !has_object(store, &name) {
            continue;
        }
        let body = get_blob(store, &name)?;
        let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        out.push(json!({
            "hash": name,
            "note": parsed["note"].as_str().unwrap_or_default(),
        }));
    }
    Ok(out)
}

/// The raw payload bytes of an object, with the envelope stripped, the salt of
/// a claim-lines record excepted.
pub fn cat_file(workspace: &Path, hash: &str) -> Result<Vec<u8>> {
    let (kind, payload) = get_object(&disk::open(workspace), hash)?;
    Ok(printable(kind, payload))
}

/// The salt is what keeps the name of a claim-lines record from giving its
/// fingerprints away, so no command prints it.
fn printable(kind: ObjectKind, payload: Vec<u8>) -> Vec<u8> {
    if kind != ObjectKind::ClaimLines {
        return payload;
    }
    let mut record: Value = serde_json::from_slice(&payload).unwrap_or_default();
    if let Some(fields) = record.as_object_mut() {
        fields.remove("salt");
    }
    crate::canon::canonical_bytes(&record)
}

/// The recorded surface of a module as of HEAD.
///
/// A module with no committed state under this target has no recorded surface at
/// all, and an empty item list would read as a real surface with nothing public.
/// The honest answer names the absent baseline and carries no items, exactly as
/// `diff` and `blame` answer for a missing baseline.
pub fn surface_of(workspace: &Path, target: &str, module: &str) -> Result<Value> {
    let store = disk::open(workspace);
    let Some(state) = committed_state(&store, target, module)? else {
        return Ok(json!({
            "contractVersion": crate::version::CONTRACT_VERSION,
            "module": module,
            "reason": format!(
                "module {module:?} has no committed state under target {target:?}, so there is no recorded surface to serve and no baseline to read one from"
            ),
            "target": target,
            "tracked": false,
        }));
    };
    let items = read_surface_items(&store, &state.surface_hash)?;
    let mut out = surface_json(module, target, &items);
    if let Some(object) = out.as_object_mut() {
        object.insert("tracked".to_string(), Value::Bool(true));
    }
    Ok(out)
}

/// Whether this workspace has a committed head at all.
///
/// The one observation a command whose meaning requires a baseline makes before
/// it answers, so a headless workspace gets the prerequisite sequence instead of
/// an empty shape that would read as success.
pub fn has_committed_head(workspace: &Path) -> Result<bool> {
    Ok(disk::open(workspace).head()?.is_some())
}

/// Drift between committed outputs and the working tree, as a canonical patch.
///
/// A target no committed module owns anything under has no baseline, and the
/// honest answer is `tracked: false` with the reason: an empty patch would say
/// "nothing drifted" when the truth is "nothing was compared".
pub fn diff(workspace: &Path, target: &str) -> Result<Value> {
    let store = disk::open(workspace);
    let committed = committed_text(&store, target)?;
    if committed.is_empty() {
        return Ok(json!({
            "contractVersion": crate::version::CONTRACT_VERSION,
            "reason": format!(
                "no committed module owns any output under target {target:?}, so there is no baseline to diff against"
            ),
            "target": target,
            "tracked": false,
        }));
    }
    let paths: Vec<String> = committed.keys().cloned().collect();
    let working = read_working_text(workspace, &paths);
    let patch = render_drift(&committed, &working);
    Ok(json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "patch": patch,
        "target": target,
        "tracked": true,
    }))
}

/// Derived line ancestry for one committed path.
///
/// A path no committed module owns has no ancestry to replay, and empty ancestry
/// would read as a file that exists and was never written. It answers
/// `tracked: false` naming the absent baseline instead, an honest success shape.
///
/// Blame reads committed bytes only. When the working tree has moved away from
/// them the report carries a drift notice naming `napl diff` as where the
/// uncommitted change lives, so ancestry is never mistaken for the present file.
pub fn blame_path(workspace: &Path, path: &str) -> Result<Value> {
    let store = disk::open(workspace);
    let Some(head) = store.head()? else {
        return Ok(untracked_json(
            path,
            "this workspace has no committed head, so no module owns this path yet",
        ));
    };
    if !committed_manifest_all_targets(&store)?.contains_key(path) {
        if let Some(covered) = crate::kinds::blame(workspace, &store, path)? {
            return Ok(covered);
        }
        return Ok(untracked_json(
            path,
            "no committed module owns this path, so there is no committed baseline to trace it through",
        ));
    }
    let mut revisions: Vec<Revision> = Vec::new();
    for event in causal_order(&store, &head)? {
        let transition_id = event_transition(&store, &event)?;
        let transition = get_json(&store, &transition_id, ObjectKind::Transition)?;
        let touched = transition["installPaths"]
            .as_array()
            .map(|paths| paths.iter().any(|p| p.as_str() == Some(path)))
            .unwrap_or(false);
        if !touched {
            continue;
        }
        let Some(state_hash) = transition["newState"]
            .as_str()
            .filter(|hash| !hash.is_empty())
        else {
            continue;
        };
        let state = read_module_state(&store, state_hash)?;
        let files = flatten_tree(&store, &state.output_tree)?;
        let Some((blob, _)) = files.get(path) else {
            continue;
        };
        let bytes = get_blob(&store, blob)?;
        revisions.push(Revision {
            transition: transition_id,
            content: String::from_utf8_lossy(&bytes).into_owned(),
        });
    }
    let mut value = blame_json(path, &blame(&revisions));
    let committed = revisions.last().map(|revision| revision.content.clone());
    let working = std::fs::read(workspace.join(path)).ok();
    let working_text = working
        .as_deref()
        .map(|bytes| String::from_utf8_lossy(bytes).into_owned());
    let drifted = match (&committed, &working_text) {
        (Some(committed), Some(working)) => committed != working,
        _ => false,
    };
    if let Some(object) = value.as_object_mut() {
        object.insert("drift".to_string(), Value::Bool(drifted));
        if drifted {
            object.insert(
                "driftNotice".to_string(),
                Value::String(format!(
                    "the working tree of {path:?} differs from the committed output; this ancestry is over the committed bytes only, and the uncommitted change lives in `napl diff`"
                )),
            );
            object.insert(
                "driftInspect".to_string(),
                Value::String("napl diff".to_string()),
            );
        }
    }
    Ok(value)
}

/// The source-language scan `napl lint <target-name>` performs: parse every
/// committed module's owned working-tree file under that target with the pinned
/// grammar and report one finding per file that fails.
///
/// This is a different question from the graph analyses beside it and it needs no
/// roots declaration to answer, because nothing about reachability is involved.
/// The payload names its scope, so an empty findings list is never read wider
/// than the scan that produced it.
pub fn source_syntax_scan(workspace: &Path, target_name: &str) -> Result<Value> {
    let store = disk::open(workspace);
    let target = builtin_target(target_name)?;
    let sources = crate::scrub::sources(workspace)?;
    let roots: BTreeSet<String> = sources
        .iter()
        .filter(|source| source.targets.iter().any(|t| t == target_name))
        .map(placement_root)
        .collect();
    let mut findings: Vec<Value> = Vec::new();
    let mut scanned = 0u64;
    for path in committed_manifest(&store, target_name)?.into_keys() {
        if !roots
            .iter()
            .any(|root| crate::surface::is_target_source(&target, root, &path))
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(workspace.join(&path)) else {
            continue;
        };
        scanned += 1;
        if let Some(failure) = crate::surface::parse_check(&target, &path, &bytes)? {
            findings.push(json!({
                "autoFixable": false,
                "file": failure.path,
                "kind": "source-parse-error",
                "line": failure.line,
                "parseFailure": failure.as_json(),
                "proposal": format!(
                    "fix the syntax at line {} of {:?}; the pinned grammar cannot parse it, so no surface can be extracted from it",
                    failure.line, failure.path
                ),
                "scope": crate::surface::SOURCE_SYNTAX_SCOPE,
            }));
        }
    }
    Ok(json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "detail": "every committed module's owned working-tree file under this target was parsed with the target's pinned grammar; this scan judges syntax and nothing else, and it needs no roots declaration",
        "filesScanned": scanned,
        "findings": findings,
        "rootsRequired": false,
        "scope": crate::surface::SOURCE_SYNTAX_SCOPE,
        "target": target_name,
    }))
}

/// Diagnose a workspace.
pub fn lint_workspace(workspace: &Path, target: &str) -> Result<(Graph, LintReport, Value)> {
    let store = disk::open(workspace);
    let sources = crate::scrub::sources(workspace)?;
    let artifact = compile(&store, &sources, target, None)?;
    let graph = crate::compile::graph_for(&sources, target)?;
    let definition = builtin_target(target)?;
    let states = match store.head()? {
        Some(snapshot) => snapshot_states(&store, &snapshot)?,
        None => BTreeMap::new(),
    };

    let current_input_keys: BTreeMap<String, String> = artifact
        .slices
        .iter()
        .map(|slice| (slice.module.clone(), slice.input_key.clone()))
        .collect();
    let mut committed_input_keys: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut referenced_names: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut surface_names: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for module in graph.keys() {
        let (state, _) = state_of(&store, &states, &definition, module)?;
        committed_input_keys.insert(
            module.clone(),
            match current_input_keys.get(module) {
                Some(current) if artifact.standing.contains(module) => Some(current.clone()),
                _ => state.input_key.clone(),
            },
        );
        surface_names.insert(
            module.clone(),
            read_surface_items(&store, &state.surface_hash)?
                .iter()
                .filter_map(|item| item.path.rsplit("::").next().map(str::to_string))
                .collect(),
        );
        referenced_names.insert(module.clone(), identifiers(&store, &state)?);
    }
    let roots = declared_roots(&sources);
    let report = lint(
        &graph,
        &LintInput {
            roots,
            committed_input_keys,
            current_input_keys,
            referenced_names,
            surface_names,
        },
    );
    let mut report = with_covers(report, crate::kinds::covers_findings(workspace, &sources)?);
    let describes_only = graph.is_empty()
        && sources
            .iter()
            .any(|source| source.kind != ModuleKind::Generated);
    if describes_only {
        report.unreachable_analysis = Analysis::Performed;
    }
    let value = lint_json(&report);
    Ok((graph, report, value))
}

/// Cost over an explicit set: receipt object names in the store, receipt file
/// paths, usage-proxy session windows, or any mixture.
///
/// A session window is priced here, lazily, at read time: a capture verb records
/// the window as a reference and never aggregates it, so the log lines are summed
/// only when a reader asks. A model the pinned table does not know stays
/// `unknown`, never zero.
pub fn cost(
    workspace: &Path,
    names: &[String],
    files: &[String],
    sessions: &[String],
) -> Result<Value> {
    let store = disk::open(workspace);
    let mut lines: Vec<CostLine> = Vec::new();
    for session in sessions {
        lines.extend(crate::cost::lines_from_session(
            &std::fs::read_to_string(workspace.join(crate::capture::USAGE_LOG_PATH))
                .unwrap_or_default(),
            session,
        ));
    }
    for name in names {
        let body = get_json(&store, name, ObjectKind::Receipt)?;
        lines.push(receipt_line(workspace, name, &body)?);
    }
    for file in files {
        let path = Path::new(file);
        let bytes = std::fs::read(path).map_err(|e| disk::io(path, &e))?;
        let body: Value = serde_json::from_slice(&bytes).map_err(|e| {
            error(
                OutcomeCode::InvalidReceipt,
                format!("{file}: invalid JSON: {e}"),
            )
        })?;
        let name = crate::canon::json_hash(ObjectKind::Receipt, &body);
        lines.push(receipt_line(workspace, &name, &body)?);
    }
    Ok(cost_report(&lines))
}

/// One receipt's cost line: a reported total priced directly, a recorded session
/// window priced against the log the record names.
fn receipt_line(workspace: &Path, name: &str, body: &Value) -> Result<CostLine> {
    let module = body["module"].as_str().unwrap_or_default();
    let reported = normalize_reported(&body["reported"]);
    match crate::cost::window_from_reported(&reported) {
        Some(window) => {
            let log = window_log(workspace, &window.log_path);
            Ok(crate::cost::line_from_window(
                name,
                module,
                &window,
                log.as_deref(),
            ))
        }
        None => line_from_reported(name, module, &reported),
    }
}

/// The bytes of a log a record names, read at the moment the reader asks.
///
/// The path is a record's own workspace-relative path, so a path that escapes
/// the workspace or is absolute is not a log this reader will open: it reads as
/// absent, which the report already knows how to say.
fn window_log(workspace: &Path, log_path: &str) -> Option<String> {
    let candidate = Path::new(log_path);
    if candidate.is_absolute() || log_path.split('/').any(|part| part == "..") {
        return None;
    }
    std::fs::read_to_string(workspace.join(candidate)).ok()
}

/// Sweep every object no named head reaches, and the staged records beside them.
///
/// A snapshot the head's history does not hold is kept and reported under
/// `unmergedTips` with all it reaches, since git or a pull may have brought it in
/// ahead of its merge; `drop_tips` sweeps those too.
///
/// Applying it holds the objects and publication locks from before the store is
/// read until the last deletion, so what is swept is what nothing names then:
/// a commit in flight is waited for, and one that arrives meanwhile waits.
/// A note index naming a note the store no longer holds is rewritten without it.
///
/// Staged records belong in this report because they are exactly what the
/// git-state law calls disposable litter: never promoted to history, re-creatable
/// by re-running `add`, and reachable from no head. `--apply` sweeps them, so
/// nobody ever hand-edits `.napl` to be rid of one.
pub fn gc(workspace: &Path, apply: bool, drop_tips: bool) -> Result<Value> {
    let store = if apply {
        disk::init(workspace)?
    } else {
        disk::open(workspace)
    };
    let _held = apply.then(|| disk::hold_for_sweep(&store)).transpose()?;
    let all: BTreeSet<String> = store.names()?.into_iter().collect();
    let head = store.head()?;
    let unmerged = unmerged_snapshots(&store, head.as_deref())?;
    let kept: Vec<String> = if drop_tips {
        Vec::new()
    } else {
        unmerged.keys().cloned().collect()
    };
    let mut reachable = reachable_with(&store, head.as_deref(), &kept)?;
    reachable.extend(crate::proposals::recorded_objects(&store));
    let swept = plan_sweep(&all, &reachable);
    let repairs = note_repairs(&store)?;
    let staged: Vec<String> = crate::staging::staged_records(workspace)?
        .into_iter()
        .map(|record| record.relative)
        .collect();
    let schedule =
        napl_store::store_pack::schedule().map_err(|detail| error(OutcomeCode::Usage, detail))?;
    let packs = if apply {
        disk::sweep_staging(&store)?;
        napl_store::store_pack::gc(&store.root, &reachable, schedule.base, "gc")
            .map_err(crate::maintenance::pack_store_error)?
    } else {
        napl_store::store_pack::plan_gc(&store.root, &reachable, schedule.base)
            .map_err(crate::maintenance::pack_store_error)?
    };
    let repacked = packs.loose.clone();
    if apply {
        for name in &swept {
            disk::remove_object(&store, name)?;
        }
        for repair in &repairs {
            disk::write_note_index(&store, &repair.transition, &repair.kept)?;
        }
        for record in &staged {
            let dir = workspace.join(record);
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(disk::io(&dir, &e)),
            }
        }
    }
    let mut payload = gc_json(&swept, all.len() - swept.len());
    payload["stagedRecords"] = json!(staged);
    let mut repack = crate::maintenance::repack_json(&repacked);
    repack["applied"] = json!(apply);
    payload["repack"] = repack;
    payload["packs"] = crate::maintenance::pack_gc_json(&packs, apply);
    payload["schedule"] = crate::maintenance::schedule_json(&schedule);
    if !repairs.is_empty() {
        payload["noteRepairs"] = note_repairs_json(&repairs);
    }
    if !unmerged.is_empty() {
        payload["unmergedTips"] = json!(unmerged_tips(&store, &unmerged));
        payload["unmergedTipsKept"] = json!(!drop_tips);
    }
    Ok(payload)
}

/// Verify envelope hashes, kind validity, causal parent links, and every pack's
/// name, index, and members.
pub fn fsck_store(workspace: &Path) -> Result<(bool, Value)> {
    let store = disk::open(workspace);
    let mut findings = fsck(&store)?;
    findings.extend(disk::verify_packs(&store)?.into_iter().map(pack_finding));
    findings.sort();
    findings.dedup();
    let mut head = crate::maintenance::head_findings(&store)?;
    head.extend(crate::proposals::record_findings(&store));
    let mut report = fsck_json(&findings);
    let healthy = findings.is_empty() && head.is_empty();
    if let Some(entries) = report["findings"].as_array_mut() {
        entries.extend(head);
    }
    report["healthy"] = json!(healthy);
    let repairs = note_repairs(&store)?;
    if !repairs.is_empty() {
        report["repairs"] = note_repairs_json(&repairs);
    }
    Ok((healthy, report))
}

/// Translate one store-level pack finding into the compiler's fsck vocabulary.
fn pack_finding(finding: napl_store::store_io::PackFinding) -> crate::maintenance::FsckFinding {
    use napl_store::store_io::PackFinding as Pack;
    let (pack, detail) = match finding {
        Pack::NameMismatch { pack } => {
            let detail = "the pack's bytes do not hash to its name".to_string();
            (pack, detail)
        }
        Pack::IndexDisagrees { pack, detail } => (pack, detail),
        Pack::MemberCorrupt { pack, object } => {
            let detail = format!("packed object {object} does not verify against its name");
            (pack, detail)
        }
    };
    crate::maintenance::FsckFinding::PackDamaged { pack, detail }
}

/// Fold the store's loose objects into one new incremental pack whenever it
/// holds any.
///
/// Called after a successful commit or removal and outside every lock of its
/// own: the pointer has already moved, so this never lengthens the bounded
/// section. It stands aside while another writer is publishing. It never walks
/// the reachable history: which loose objects the head reaches is decided by
/// reading the loose objects alone, so its cost follows what the commit
/// published rather than how long the history is. The loose objects reached are
/// packed, the rest are swept, and every existing pack stays byte-identical at
/// its path.
pub fn repack_if_loose(store: &Store) -> Result<RepackAttempt> {
    let loose = napl_store::store_io::loose_object_names(&store.root)
        .map_err(crate::maintenance::pack_store_error)?;
    if loose.is_empty() || store.head()?.is_none() {
        return Ok(RepackAttempt::NotNeeded);
    }
    let reachable = |loose: &BTreeSet<String>| match store.head()? {
        Some(head) => {
            let mut named = crate::maintenance::loose_reachable(store, &head, loose)?;
            named.extend(crate::proposals::loose_recorded_objects(store, loose));
            Ok(named)
        }
        None => Ok(loose.clone()),
    };
    let (outcome, swept) = match disk::repack(store, "gc", reachable) {
        Ok(both) => both,
        Err(err) if err.code == OutcomeCode::LockContended => {
            return Ok(RepackAttempt::Skipped(LOCK_CONTENDED));
        }
        Err(err) => return Err(err),
    };
    if outcome.pack.is_none() {
        return Ok(RepackAttempt::NotNeeded);
    }
    let mut payload = crate::maintenance::repack_json(&outcome);
    payload["swept"] = json!(swept as u64);
    Ok(RepackAttempt::Done(payload))
}

/// Why an automatic repack that was due did not happen.
pub const LOCK_CONTENDED: &str = "lock-contended";

/// What the automatic repack did, so a payload never has to read silence.
///
/// A repack that was due and did not run says so under its own key: an operator
/// watching a store grow deserves the reason, and a lock another repack holds is
/// a reason rather than an absence.
pub enum RepackAttempt {
    /// The store holds no loose object, or has nothing to pack.
    NotNeeded,
    /// A repack was due and stood aside, naming why.
    Skipped(&'static str),
    /// A repack ran, and this is what it did.
    Done(Value),
}

impl RepackAttempt {
    /// Record the attempt on a payload, under `repack` or `repackSkipped`.
    pub fn record(self, payload: &mut Value) {
        match self {
            RepackAttempt::NotNeeded => {}
            RepackAttempt::Skipped(reason) => payload["repackSkipped"] = json!(reason),
            RepackAttempt::Done(report) => payload["repack"] = report,
        }
    }
}

/// Derive a repair plan for a target's committed outputs and derived
/// projections, and optionally apply it.
pub fn restore(workspace: &Path, target: &str, apply: bool) -> Result<Value> {
    let store = disk::open(workspace);
    let mut projections = committed_projections(&store, target, &[])?;
    let mut plan = repair_plan(workspace, &store, target, &projections)?;
    let moved = moved_away(&plan);
    if !moved.is_empty() {
        projections = committed_projections(&store, target, &moved)?;
        plan = repair_plan(workspace, &store, target, &projections)?;
    }
    if apply {
        if let RestorePlan::Apply(steps) = &plan {
            apply_restore(&store, workspace, steps, &projections)?;
        }
    }
    Ok(restore_json(&plan, apply))
}

/// The paths a repair plan moves a file away from.
fn moved_away(plan: &RestorePlan) -> Vec<String> {
    let RestorePlan::Apply(steps) = plan else {
        return Vec::new();
    };
    steps
        .iter()
        .filter_map(|step| match step {
            RestoreStep::Move { from, .. } => Some(from.clone()),
            RestoreStep::Write { .. } => None,
        })
        .collect()
}

fn repair_plan(
    workspace: &Path,
    store: &Store,
    target: &str,
    projections: &BTreeMap<String, Vec<u8>>,
) -> Result<RestorePlan> {
    let mut expected: Vec<FileFact> = committed_manifest(store, target)?
        .into_iter()
        .filter(|(path, _)| !projections.contains_key(path))
        .map(|(path, hash)| FileFact { path, hash })
        .collect();
    let derived: Vec<FileFact> = projections
        .iter()
        .map(|(path, bytes)| FileFact {
            path: path.clone(),
            hash: napl_store::store_hash::object_name(ObjectKind::Blob, bytes),
        })
        .collect();
    let roots: BTreeSet<String> = expected
        .iter()
        .chain(&derived)
        .filter_map(|fact| fact.path.split('/').next().map(str::to_string))
        .collect();
    let wanted: BTreeSet<String> = expected
        .iter()
        .chain(&derived)
        .map(|fact| fact.path.clone())
        .collect();
    let committed = committed_manifest_all_targets(store)?;
    let definition = builtin_target(target).ok();
    let observed: Vec<FileFact> = observed_facts(workspace, &roots)?
        .into_iter()
        .filter(|found| {
            wanted.contains(&found.path)
                || !(committed.contains_key(&found.path)
                    || found.path.ends_with(".napl")
                    || definition
                        .as_ref()
                        .is_some_and(|definition| is_manifest_path(definition, &found.path)))
        })
        .collect();
    for fact in &mut expected {
        let kept = observed.iter().find(|found| {
            found.path == fact.path
                && committed
                    .get(&found.path)
                    .is_some_and(|recorded| recorded.contains(&found.hash))
        });
        if let Some(found) = kept {
            fact.hash = found.hash.clone();
        }
    }
    match plan_repair(&expected, &derived, &observed) {
        RestorePlan::Apply(steps) => unobstructed(workspace, steps),
        blocked => Ok(blocked),
    }
}

/// Each committed crate's entry file as the committed states project it, keyed
/// by path: what napl derives, written into the file on disk, because no state
/// holds the entry file.
fn committed_projections(
    store: &Store,
    target: &str,
    moved: &[String],
) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut out: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let (Ok(definition), Some(head)) = (builtin_target(target), store.head()?) else {
        return Ok(out);
    };
    let states = snapshot_states(store, &head)?;
    let mut roots: BTreeSet<String> = BTreeSet::new();
    let mut restored: BTreeSet<String> = BTreeSet::new();
    for ((state_target, _), hash) in &states {
        if state_target != target {
            continue;
        }
        let state = read_module_state(store, hash)?;
        for path in flatten_tree(store, &state.output_tree)?.into_keys() {
            roots.extend(crate::target::crate_root_of(&path, &definition.source_dir));
            restored.insert(path);
        }
    }
    let change = crate::transaction::Change {
        written: &restored,
        retired: moved,
    };
    for root in roots {
        let (files, providers) =
            crate::transaction::crate_module_facts(store, &definition, &states, &root)?;
        out.extend(crate::transaction::project_entry(
            &store.workspace,
            &definition,
            &root,
            &files,
            &providers,
            &change,
        )?);
    }
    Ok(out)
}

/// Attach later provenance to a recorded transition without touching semantic
/// state.
/// The refusal a `--to` that is not an object name earns.
///
/// A working path is the mistake a reader makes here, because every other verb
/// takes one, so the refusal does not merely say no: it names the two commands
/// that produce and inspect an object name and shows the one line that gets one.
fn not_an_object_name(given: &str) -> crate::error::CompilerError {
    error(
        OutcomeCode::Usage,
        format!(
            "--to expects the object name of a recorded transition, and {given:?} is not one. \
             Object names come from `napl log`, and `napl show <object>` inspects one, \
             for example: napl log | napl q '.entries[-1].transition' -"
        ),
    )
}

pub fn add_note(workspace: &Path, transition: &str, note: &str) -> Result<Value> {
    let store = disk::init(workspace)?;
    let _publication = disk::hold_publication(&store)?;
    if !is_object_name(transition) || !has_object(&store, transition) {
        return Err(not_an_object_name(transition));
    }
    get_json(&store, transition, ObjectKind::Transition)?;
    let (note, rules) = crate::scrub::scrub(workspace, note)?;
    let body = json!({ "note": note, "transition": transition });
    let payload = crate::canon::canonical_bytes(&body);
    let name = disk::publish(&store, ObjectKind::Blob, &payload, transition)?;

    let mut names = disk::attached_note_names(&store, transition)?;
    names.insert(name.clone());
    let listed: Vec<String> = names.into_iter().collect();
    disk::write_note_index(&store, transition, &listed)?;
    let mut added = json!({
        "note": name,
        "outcome": "success",
        "semanticStatePublished": false,
        "transition": transition,
    });
    if !rules.is_empty() {
        added["redacted"] = json!(rules);
    }
    Ok(added)
}

/// The events reachable from a head, ordered oldest first by causal depth.
///
/// Every event here carries a transition. The event of a store migration carries
/// the migration record instead, moved no module, and is left out.
pub fn causal_order(store: &Store, head: &str) -> Result<Vec<String>> {
    let head_event = snapshot_event(store, head)?;
    let migrations = snapshot_migrations(store, head)?;
    let mut events = walk_events(store, &head_event, None)?;
    let mut depths: BTreeMap<String, usize> = BTreeMap::new();
    for event in &events {
        depth_of(store, event, &mut depths)?;
    }
    if !migrations.is_empty() {
        let mut kept: Vec<String> = Vec::new();
        for event in events {
            if !migrations.contains(&event_transition(store, &event)?) {
                kept.push(event);
            }
        }
        events = kept;
    }
    let mut ordered = events;
    ordered.sort_by(|a, b| (depths[a], a).cmp(&(depths[b], b)));
    Ok(ordered)
}

fn depth_of(store: &Store, event: &str, depths: &mut BTreeMap<String, usize>) -> Result<usize> {
    if let Some(known) = depths.get(event) {
        return Ok(*known);
    }
    let value = get_json(store, event, ObjectKind::Event)?;
    let mut depth = 0usize;
    for parent in value["parents"].as_array().cloned().unwrap_or_default() {
        if let Some(parent) = parent.as_str() {
            depth = depth.max(depth_of(store, parent, depths)? + 1);
        }
    }
    depths.insert(event.to_string(), depth);
    Ok(depth)
}

pub fn committed_state(store: &Store, target: &str, module: &str) -> Result<Option<ModuleState>> {
    Ok(committed_state_at(store, target, module)?.map(|(_, state)| state))
}

/// A module's committed state beside the name the snapshot knows it by.
///
/// The name comes off the snapshot rather than being recomputed from the
/// deserialized value, so a caller naming this state as the base of a transition
/// names the object the store actually holds. Re-hashing a value that has been
/// through a round trip would answer a different name the moment a field's
/// serialization ever moved, and a base nobody can find is a wedge.
pub fn committed_state_at(
    store: &Store,
    target: &str,
    module: &str,
) -> Result<Option<(String, ModuleState)>> {
    let Some(head) = store.head()? else {
        return Ok(None);
    };
    let states = snapshot_states(store, &head)?;
    match states.get(&(target.to_string(), module.to_string())) {
        Some(hash) => Ok(Some((hash.clone(), read_module_state(store, hash)?))),
        None => Ok(None),
    }
}

/// The materialized attribution view a module committed last, if any.
///
/// The bytes are the record blob, which is the view itself: an internal
/// re-commit reads them to carry the mapping forward rather than fabricating a
/// new one.
pub fn committed_attribution_yaml(
    store: &Store,
    target: &str,
    module: &str,
) -> Result<Option<Vec<u8>>> {
    let Some(state) = committed_state(store, target, module)? else {
        return Ok(None);
    };
    match state.attribution {
        Some(attribution) => Ok(Some(get_blob(store, &attribution.record)?)),
        None => Ok(None),
    }
}

/// The committed `path -> blob` manifest of every module under a target.
pub fn committed_manifest(store: &Store, target: &str) -> Result<BTreeMap<String, String>> {
    let Some(head) = store.head()? else {
        return Ok(BTreeMap::new());
    };
    let mut out = BTreeMap::new();
    for ((state_target, _), hash) in snapshot_states(store, &head)? {
        if state_target != target {
            continue;
        }
        let state = read_module_state(store, &hash)?;
        for (path, (blob, _)) in flatten_tree(store, &state.output_tree)? {
            out.insert(path, blob);
        }
    }
    Ok(out)
}

/// Whether a token is shaped like a store object name at all: the lowercase hex
/// of a SHA-256, and nothing else. A workspace path fails on the first separator.
fn is_object_name(given: &str) -> bool {
    given.len() == 64
        && given
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Every path any committed module owns, across every target, with what each of
/// its holders recorded there: the set that decides whether a path is tracked at
/// all.
fn committed_manifest_all_targets(store: &Store) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let Some(head) = store.head()? else {
        return Ok(out);
    };
    for (_, hash) in snapshot_states(store, &head)? {
        let state = read_module_state(store, &hash)?;
        for (path, (blob, _)) in flatten_tree(store, &state.output_tree)? {
            out.entry(path).or_default().insert(blob);
        }
    }
    Ok(out)
}

fn committed_text(store: &Store, target: &str) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (path, blob) in committed_manifest(store, target)? {
        let bytes = get_blob(store, &blob)?;
        out.insert(path, String::from_utf8_lossy(&bytes).into_owned());
    }
    Ok(out)
}

/// Every identifier a module's committed output names.
///
/// This is a token scan, not name resolution: lint says a surface entry looks
/// unconsumed, and says so as a proposal, precisely because it cannot prove it.
fn identifiers(store: &Store, state: &ModuleState) -> Result<BTreeSet<String>> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    if !has_object(store, &state.output_tree) {
        return Ok(out);
    }
    for (_, (blob, _)) in flatten_tree(store, &state.output_tree)? {
        let bytes = get_blob(store, &blob)?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        for token in text.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
            if !token.is_empty() {
                out.insert(token.to_string());
            }
        }
    }
    Ok(out)
}

fn declared_roots(sources: &[crate::source::SourceModule]) -> Option<Vec<String>> {
    let mut declared: Option<BTreeSet<String>> = None;
    for source in sources {
        if let Some(roots) = &source.roots {
            declared
                .get_or_insert_with(BTreeSet::new)
                .extend(roots.iter().cloned());
        }
    }
    declared.map(|set| set.into_iter().collect())
}

/// Every regular file under the given top-level directories, by content.
///
/// A symlink, a hidden entry and a name that is not UTF-8 are left out: none of
/// them can be a module output, so none is a source of a move.
fn observed_facts(workspace: &Path, roots: &BTreeSet<String>) -> Result<Vec<FileFact>> {
    let mut out: Vec<FileFact> = Vec::new();
    for root in roots {
        if workspace.join(root).is_dir() {
            observe(workspace, root, &mut out)?;
        }
    }
    out.sort();
    Ok(out)
}

fn observe(workspace: &Path, dir: &str, out: &mut Vec<FileFact>) -> Result<()> {
    let full = workspace.join(dir);
    let entries = match std::fs::read_dir(&full) {
        Ok(entries) => entries,
        Err(e) if vanished(&e) => return Ok(()),
        Err(e) => return Err(disk::io(&full, &e)),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if vanished(&e) => break,
            Err(e) => return Err(disk::io(&full, &e)),
        };
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let path = crate::paths::join_root(dir, &name);
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(e) if vanished(&e) => continue,
            Err(e) => return Err(disk::io(&entry.path(), &e)),
        };
        if kind.is_dir() {
            observe(workspace, &path, out)?;
        } else if kind.is_file() {
            let bytes = match std::fs::read(entry.path()) {
                Ok(bytes) => bytes,
                Err(e) if vanished(&e) => continue,
                Err(e) => return Err(disk::io(&entry.path(), &e)),
            };
            out.push(FileFact {
                path,
                hash: napl_store::store_hash::object_name(ObjectKind::Blob, &bytes),
            });
        }
    }
    Ok(())
}

/// The plan, unless a path it writes is reached through a symlink or holds
/// something other than a regular file: writing there would change what no
/// module owns, so the plan blocks and names what is in the way.
fn unobstructed(workspace: &Path, steps: Vec<RestoreStep>) -> Result<RestorePlan> {
    for step in &steps {
        let path = match step {
            RestoreStep::Move { to, .. } => to,
            RestoreStep::Write { path, .. } => path,
        };
        if let Some(obstacle) = obstacle_to(workspace, path)? {
            return Ok(RestorePlan::Blocked {
                path: path.clone(),
                candidates: vec![obstacle],
            });
        }
    }
    Ok(RestorePlan::Apply(steps))
}

fn obstacle_to(workspace: &Path, path: &str) -> Result<Option<String>> {
    let mut walked = String::new();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        walked = crate::paths::join_root(&walked, part);
        let full = workspace.join(&walked);
        let found = match std::fs::symlink_metadata(&full) {
            Ok(found) => found,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(disk::io(&full, &e)),
        };
        let fits = match parts.peek() {
            Some(_) => found.is_dir(),
            None => found.is_file(),
        };
        if !fits {
            return Ok(Some(walked));
        }
    }
    Ok(None)
}

fn apply_restore(
    store: &Store,
    workspace: &Path,
    steps: &[RestoreStep],
    projections: &BTreeMap<String, Vec<u8>>,
) -> Result<()> {
    for step in steps {
        match step {
            RestoreStep::Move { from, to } => {
                let target = workspace.join(to);
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| disk::io(parent, &e))?;
                }
                std::fs::rename(workspace.join(from), &target)
                    .map_err(|e| disk::io(&target, &e))?;
            }
            RestoreStep::Write { path, hash } => {
                let bytes = match projections.get(path) {
                    Some(bytes) => bytes.clone(),
                    None => get_blob(store, hash)?,
                };
                disk::replace_output(&workspace.join(path), &bytes)?;
            }
        }
    }
    Ok(())
}
