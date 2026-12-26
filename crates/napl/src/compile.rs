//! `napl compile`: a pure derivation from workspace bytes to a wave-ordered
//! artifact.
//!
//! Compile reads. It never writes to the store, never takes a lock, and never
//! persists its artifact. Two runs over the same source bytes and the same head
//! produce the same bytes, whatever the working directory, locale, timezone, or
//! filesystem enumeration order — none of which this function can even observe,
//! because everything it uses arrives as an argument.
//!
//! Pending is derived here too, and it is never a bare boolean. A module in the
//! frontier names its reason from a closed vocabulary, and every name is read
//! off an identity the committed record already holds: the attribution's
//! promptHash for the source, the installing transition's installPaths for the
//! placement, its readSet for the target definition, its contractVersion for
//! the contract, and the recorded `inputKey` itself as the arbiter for the one
//! component nothing writes down separately, the dependency surfaces. Nothing
//! here guesses.

use std::collections::{BTreeMap, BTreeSet};

use napl_store::store_hash::ObjectKind;
use serde_json::{json, Map, Value};

use crate::canon::json_hash;
use crate::contract::{contract_at, key_under, StoreContract};
use crate::error::{error, OutcomeCode, Result};
use crate::graph::{build_graph, changed_frontier, topological_levels, Graph};
use crate::objects::{
    empty_module_state, event_transition, module_state_hash, read_module_state, snapshot_event,
    snapshot_states, walk_events, ModuleState,
};
use crate::slice::{build_slice, closure_manifest, CompileSlice, DepSurface};
use crate::source::SourceModule;
use crate::store_view::{flatten_tree, get_json, has_object, ObjectSource};
use crate::surface::{surface_items_from_json, SurfaceItem};
use crate::target::{builtin_target, placement_facts, placement_root, target_def_hash, TargetDef};
use crate::trees::{empty_tree_hash, tree_of};

/// The result of a compile: the artifact value plus the slices it contains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileArtifact {
    pub artifact_hash: String,
    pub value: Value,
    pub slices: Vec<CompileSlice>,
    /// The modules whose committed `inputKey` still stands, themselves clean
    /// even where a dependency in flight puts them in the frontier.
    pub standing: BTreeSet<String>,
}

/// Compile a source set for one target, optionally narrowing to one module.
pub fn compile(
    source: &dyn ObjectSource,
    sources: &[SourceModule],
    target_name: &str,
    only_module: Option<&str>,
) -> Result<CompileArtifact> {
    let target = builtin_target(target_name)?;
    let head = source.head()?;
    let states = head_states(source, head.as_deref())?;
    let contract = contract_at(source, head.as_deref())?;

    let graph = build_graph(sources, &target)?;
    let levels = topological_levels(&graph)?;

    let mut committed: BTreeMap<String, (ModuleState, String)> = BTreeMap::new();
    for module in graph.keys() {
        committed.insert(module.clone(), state_of(source, &states, &target, module)?);
    }

    let mut input_keys: BTreeMap<String, String> = BTreeMap::new();
    let mut dep_surfaces: BTreeMap<String, Vec<DepSurface>> = BTreeMap::new();
    let mut standing: BTreeSet<String> = BTreeSet::new();
    let mut committed_keys: BTreeMap<String, Option<String>> = BTreeMap::new();
    for (module, declared) in &graph {
        let deps = collect_dep_surfaces(source, declared, &committed)?;
        let manifest = closure_manifest(declared, &target, &deps);
        let current = contract.input_key(&manifest);
        let recorded = committed[module].0.input_key.clone();
        let stands = recorded
            .as_deref()
            .is_some_and(|key| contract.stands(&target.name, module, key, &manifest));
        if stands {
            standing.insert(module.clone());
        }
        committed_keys.insert(
            module.clone(),
            if stands { Some(current.clone()) } else { recorded },
        );
        input_keys.insert(module.clone(), current);
        dep_surfaces.insert(module.clone(), deps);
    }
    let frontier = changed_frontier(&graph, &committed_keys, &input_keys, only_module)?;

    let present_levels: std::collections::BTreeSet<usize> =
        frontier.iter().map(|m| levels[m]).collect();
    let wave_of: BTreeMap<usize, usize> = present_levels
        .iter()
        .enumerate()
        .map(|(index, level)| (*level, index))
        .collect();

    let mut slices: Vec<CompileSlice> = Vec::new();
    for module in &frontier {
        let declared = &graph[module];
        let (state, state_key) = &committed[module];
        let base_files = base_output_files(source, state)?;
        slices.push(build_slice(
            declared,
            &target,
            &dep_surfaces[module],
            state,
            state_key,
            &base_files,
            wave_of[&levels[module]],
            input_keys[module].clone(),
        ));
    }
    slices.sort_by_key(|slice| (slice.wave, slice.module.clone()));

    let waves: Vec<Value> = (0..wave_of.len())
        .map(|index| {
            let members: Vec<Value> = slices
                .iter()
                .filter(|slice| slice.wave == index)
                .map(|slice| slice.body.clone())
                .collect();
            json!({ "index": index as u64, "modules": members })
        })
        .collect();

    let mut body = Map::new();
    body.insert("contractVersion".into(), json!(crate::version::CONTRACT_VERSION));
    body.insert("head".into(), json!(head));
    body.insert(
        "scope".into(),
        json!({ "module": only_module, "target": target.name }),
    );
    body.insert("waves".into(), Value::Array(waves));
    let artifact_hash = json_hash(ObjectKind::Blob, &Value::Object(body.clone()));
    body.insert("artifactHash".into(), json!(artifact_hash));

    Ok(CompileArtifact {
        artifact_hash,
        value: Value::Object(body),
        slices,
        standing,
    })
}

/// Compute one module's slice as of a given store snapshot.
///
/// Commit uses this to re-derive a receipt's identities at the bases the receipt
/// claims, and again at the current head, without either evaluation being able
/// to borrow the other's assumptions.
pub fn slice_at(
    source: &dyn ObjectSource,
    sources: &[SourceModule],
    target_name: &str,
    module: &str,
    snapshot: Option<&str>,
) -> Result<CompileSlice> {
    let target = builtin_target(target_name)?;
    let states = head_states(source, snapshot)?;
    let graph = build_graph(sources, &target)?;
    topological_levels(&graph)?;
    let declared = graph.get(module).ok_or_else(|| {
        error(
            OutcomeCode::MappingIntegrity,
            format!("module {module:?} is not in the graph for target {target_name:?}"),
        )
    })?;

    let mut committed: BTreeMap<String, (ModuleState, String)> = BTreeMap::new();
    for name in std::iter::once(module.to_string()).chain(declared.deps.iter().cloned()) {
        let entry = state_of(source, &states, &target, &name)?;
        committed.insert(name, entry);
    }

    let deps = collect_dep_surfaces(source, declared, &committed)?;
    let (state, state_key) = &committed[module];
    let base_files = base_output_files(source, state)?;
    let input_key = contract_at(source, snapshot)?
        .input_key(&closure_manifest(declared, &target, &deps));
    Ok(build_slice(
        declared, &target, &deps, state, state_key, &base_files, 0, input_key,
    ))
}

/// The state table of a snapshot, empty when there is no snapshot.
pub fn head_states(
    source: &dyn ObjectSource,
    snapshot: Option<&str>,
) -> Result<BTreeMap<(String, String), String>> {
    match snapshot {
        Some(hash) => snapshot_states(source, hash),
        None => Ok(BTreeMap::new()),
    }
}

/// The committed state of one module, or the empty state when it has none.
pub fn state_of(
    source: &dyn ObjectSource,
    states: &BTreeMap<(String, String), String>,
    target: &TargetDef,
    module: &str,
) -> Result<(ModuleState, String)> {
    match states.get(&(target.name.clone(), module.to_string())) {
        Some(hash) => Ok((read_module_state(source, hash)?, hash.clone())),
        None => {
            let state = empty_module_state(module, &target.name, &empty_tree_hash());
            let hash = module_state_hash(&state);
            Ok((state, hash))
        }
    }
}

/// The content identity of a source set: the tree over normalized source hashes.
///
/// Recorded in receipts as provenance about which source tree the work was
/// generated from. It is not a commit precondition: the per-module `inputKey` is
/// the precondition, and it is narrower.
pub fn workspace_source_hash(sources: &[SourceModule]) -> Result<String> {
    let entries: BTreeMap<String, String> = sources
        .iter()
        .map(|s| (s.path.clone(), s.normalized_source_hash.clone()))
        .collect();
    Ok(tree_of(&entries)?.root)
}

/// Read a recorded surface's items back out of the store.
///
/// A surface that was never published — the empty surface of an uncommitted
/// module — reads as no items rather than as an error.
pub fn read_surface_items(source: &dyn ObjectSource, hash: &str) -> Result<Vec<SurfaceItem>> {
    if !has_object(source, hash) {
        return Ok(Vec::new());
    }
    Ok(surface_items_from_json(&get_json(
        source,
        hash,
        ObjectKind::Surface,
    )?))
}

/// The committed owned-output manifest of a module, as `(path, blob)` pairs.
pub fn base_output_files(
    source: &dyn ObjectSource,
    state: &ModuleState,
) -> Result<Vec<(String, String)>> {
    if !has_object(source, &state.output_tree) {
        return Ok(Vec::new());
    }
    Ok(flatten_tree(source, &state.output_tree)?
        .into_iter()
        .map(|(path, (hash, _mode))| (path, hash))
        .collect())
}

fn collect_dep_surfaces(
    source: &dyn ObjectSource,
    declared: &SourceModule,
    committed: &BTreeMap<String, (ModuleState, String)>,
) -> Result<Vec<DepSurface>> {
    let mut out: Vec<DepSurface> = Vec::new();
    for dep in &declared.deps {
        let (state, _) = committed.get(dep).ok_or_else(|| {
            error(
                OutcomeCode::MappingIntegrity,
                format!("unknown dependency {dep:?}"),
            )
        })?;
        out.push(DepSurface {
            module: dep.clone(),
            surface_hash: state.surface_hash.clone(),
            items: read_surface_items(source, &state.surface_hash)?,
        });
    }
    out.sort_by(|a, b| a.module.cmp(&b.module));
    Ok(out)
}

/// The graph a target restricts a source set to, for callers that need it
/// without compiling.
pub fn graph_for(sources: &[SourceModule], target_name: &str) -> Result<Graph> {
    build_graph(sources, &builtin_target(target_name)?)
}

/// The module has no committed state at all, so every byte it lands is new.
pub const NEVER_COMMITTED: &str = "never-committed";
/// The normalized prompt body moved away from the one the record was cut from.
pub const SOURCE_CHANGED: &str = "source-changed";
/// A direct dependency's recorded surface is not the one the record was cut
/// against, or that dependency is itself pending and its surface is in flight.
pub const DEPENDENCY_SURFACE_MOVED: &str = "dependency-surface-moved";
/// The crate directory the prompt sits in is not the one that was installed to.
pub const PLACEMENT_CHANGED: &str = "placement-changed";
/// The target name or the target definition moved under the module.
pub const TARGET_CHANGED: &str = "target-changed";
/// The contract version moved under the module.
pub const CONTRACT_VERSION_CHANGED: &str = "contract-version-changed";

/// The closed vocabulary, in component order. A reader that wants one name
/// takes the first; a reader that wants the whole truth takes them all.
pub fn vocabulary() -> Vec<&'static str> {
    vec![
        NEVER_COMMITTED,
        SOURCE_CHANGED,
        DEPENDENCY_SURFACE_MOVED,
        PLACEMENT_CHANGED,
        TARGET_CHANGED,
        CONTRACT_VERSION_CHANGED,
    ]
}

/// What status says about one pending module beyond the bare fact of it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Verdict {
    /// Every reason that moved, in component order. Empty when the module is
    /// not pending.
    pub reasons: Vec<&'static str>,
    /// True when landing this module would re-stamp the bytes already
    /// committed, which an undrifted working tree always would.
    pub reland_identical_bytes: bool,
}

impl Verdict {
    /// The single name a reader that wants one reason takes: the first in
    /// component order, or nothing when the module is not pending.
    pub fn reason(&self) -> Option<&'static str> {
        self.reasons.first().copied()
    }

    /// The two fields status serves, shaped so a module that is not pending
    /// asserts nothing about either.
    pub fn json_fields(&self, pending: bool) -> (Value, Value, Value) {
        if !pending {
            return (Value::Null, Value::Array(Vec::new()), Value::Null);
        }
        (
            self.reason().map_or(Value::Null, |name| Value::String(name.to_string())),
            Value::Array(
                self.reasons
                    .iter()
                    .map(|name| Value::String(name.to_string()))
                    .collect(),
            ),
            Value::Bool(self.reland_identical_bytes),
        )
    }
}

/// What the recorded history says about the states a head holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installs {
    /// Each state's object name beside the transition body that installed it.
    transitions: BTreeMap<String, Value>,
    /// The contract the store is at, and the ones it came from.
    contract: StoreContract,
}

/// Built once per read, because the reasons for every module in a target come
/// out of the same walk of the same history.
pub fn install_index(source: &dyn ObjectSource, head: Option<&str>) -> Result<Installs> {
    let mut out = Installs {
        transitions: BTreeMap::new(),
        contract: contract_at(source, head)?,
    };
    let Some(head) = head else {
        return Ok(out);
    };
    let event = match snapshot_event(source, head) {
        Ok(event) => event,
        Err(_) => return Ok(out),
    };
    for event in walk_events(source, &event, None)? {
        let Ok(transition_id) = event_transition(source, &event) else {
            continue;
        };
        let Ok(transition) = get_json(source, &transition_id, ObjectKind::Transition) else {
            continue;
        };
        if let Some(new_state) = transition["newState"].as_str() {
            out.transitions.insert(new_state.to_string(), transition);
        }
    }
    Ok(out)
}

/// Derive one module's verdict.
///
/// `frontier` is the set of modules this compile put in flight, so a module
/// whose own key never moved but whose dependency is in flight still reads its
/// reason rather than an unexplained boolean.
#[allow(clippy::too_many_arguments)]
pub fn verdict(
    source: &dyn ObjectSource,
    sources: &[SourceModule],
    target: &TargetDef,
    module: &str,
    states: &BTreeMap<(String, String), String>,
    installs: &Installs,
    frontier: &BTreeSet<String>,
    drift: bool,
) -> Result<Verdict> {
    if !frontier.contains(module) {
        return Ok(Verdict::default());
    }
    let Some(state_key) = states.get(&(target.name.clone(), module.to_string())) else {
        return Ok(Verdict {
            reasons: vec![NEVER_COMMITTED],
            reland_identical_bytes: false,
        });
    };
    let state = read_module_state(source, state_key)?;
    let Some(committed_key) = state.input_key.clone() else {
        return Ok(Verdict {
            reasons: vec![NEVER_COMMITTED],
            reland_identical_bytes: false,
        });
    };
    let Some(declared) = sources.iter().find(|entry| entry.module == module) else {
        return Ok(Verdict {
            reasons: vec![NEVER_COMMITTED],
            reland_identical_bytes: false,
        });
    };

    let deps = dep_surfaces(source, declared, target, states)?;
    let current = closure_manifest(declared, target, &deps);
    let contract = &installs.contract;
    let transition = match installs.transitions.get(state_key) {
        Some(found) => Some(found),
        None => crate::migrate::unplaced_name(source, state_key)?
            .and_then(|before| installs.transitions.get(&before)),
    };

    let recorded_source = state.attribution.as_ref().map(|record| record.prompt_hash.clone());
    let recorded_root = transition.and_then(|body| installed_root(body, target));
    let recorded_target_def = transition.and_then(recorded_target_def);
    let recorded_contract = transition.and_then(|body| body["contractVersion"].as_u64());

    let current_root = placement_root(declared);
    let current_target_def = target_def_hash(target);

    let mut reasons: Vec<&'static str> = Vec::new();
    let mut unrecorded: Vec<&'static str> = Vec::new();

    match &recorded_source {
        Some(recorded) if recorded != &declared.normalized_source_hash => {
            reasons.push(SOURCE_CHANGED)
        }
        Some(_) => {}
        None => unrecorded.push(SOURCE_CHANGED),
    }
    match &recorded_root {
        Some(recorded) if recorded != &current_root => reasons.push(PLACEMENT_CHANGED),
        Some(_) => {}
        None => unrecorded.push(PLACEMENT_CHANGED),
    }
    let target_moved = state.target != target.name
        || matches!(&recorded_target_def, Some(recorded) if recorded != &current_target_def);
    if target_moved {
        reasons.push(TARGET_CHANGED);
    } else if recorded_target_def.is_none() {
        unrecorded.push(TARGET_CHANGED);
    }
    match recorded_contract {
        Some(recorded) if !contract.accepts(recorded) => {
            reasons.push(CONTRACT_VERSION_CHANGED)
        }
        Some(_) => {}
        None => unrecorded.push(CONTRACT_VERSION_CHANGED),
    }

    let reconstructed = reconstruct(
        &current,
        recorded_source.as_deref(),
        recorded_root.as_deref(),
        recorded_target_def.as_deref(),
        recorded_contract,
        target,
        &state,
    );
    let reproduces = json_hash(ObjectKind::Blob, &reconstructed) == committed_key
        || contract
            .versions()
            .any(|version| key_under(&reconstructed, version) == committed_key);
    let pinned = !target_moved && unrecorded.is_empty();
    if !reproduces {
        if pinned {
            reasons.push(DEPENDENCY_SURFACE_MOVED);
        } else {
            reasons.push(DEPENDENCY_SURFACE_MOVED);
            reasons.extend(unrecorded.iter().copied());
        }
    } else if contract.stands(&target.name, module, &committed_key, &current) {
        reasons.push(DEPENDENCY_SURFACE_MOVED);
    }
    reasons.sort_by_key(|name| vocabulary().iter().position(|entry| entry == name));
    reasons.dedup();

    Ok(Verdict {
        reasons,
        reland_identical_bytes: !drift,
    })
}

/// The dependency surfaces the current derivation reads: every direct
/// dependency's recorded surface hash, exactly as the compiler takes them.
pub(crate) fn dep_surfaces(
    source: &dyn ObjectSource,
    declared: &SourceModule,
    target: &TargetDef,
    states: &BTreeMap<(String, String), String>,
) -> Result<Vec<DepSurface>> {
    let mut out: Vec<DepSurface> = Vec::new();
    for dep in &declared.deps {
        let (state, _) = state_of(source, states, target, dep)?;
        out.push(DepSurface {
            module: dep.clone(),
            surface_hash: state.surface_hash,
            items: Vec::new(),
        });
    }
    out.sort_by(|a, b| a.module.cmp(&b.module));
    Ok(out)
}

/// The manifest the record says was hashed, with the dependency surfaces left
/// at the values in force now.
fn reconstruct(
    current: &Value,
    recorded_source: Option<&str>,
    recorded_root: Option<&str>,
    recorded_target_def: Option<&str>,
    recorded_contract: Option<u64>,
    target: &TargetDef,
    state: &ModuleState,
) -> Value {
    let mut body = current.clone();
    let Some(map) = body.as_object_mut() else {
        return body;
    };
    if let Some(contract) = recorded_contract {
        map.insert("contractVersion".into(), Value::from(contract));
    }
    if let Some(hash) = recorded_source {
        map.insert("normalizedSourceHash".into(), Value::from(hash));
    }
    if let Some(root) = recorded_root {
        map.insert("placement".into(), placement_facts(target, root));
    }
    if let Some(hash) = recorded_target_def {
        map.insert("targetDefHash".into(), Value::from(hash));
    }
    map.insert("target".into(), Value::from(state.target.clone()));
    body
}

/// The crate root a transition installed into, read off the paths it wrote.
fn installed_root(transition: &Value, target: &TargetDef) -> Option<String> {
    let paths = transition["installPaths"].as_array()?;
    let inner = format!("/{}/", target.source_dir);
    let bare = format!("{}/", target.source_dir);
    let mut roots: BTreeSet<String> = BTreeSet::new();
    for path in paths.iter().filter_map(Value::as_str) {
        if let Some(index) = path.find(&inner) {
            roots.insert(path[..index].to_string());
        } else if path.starts_with(&bare) {
            roots.insert(String::new());
        }
    }
    if roots.len() == 1 {
        roots.into_iter().next()
    } else {
        None
    }
}

/// The target definition a transition read, as its read set recorded it.
fn recorded_target_def(transition: &Value) -> Option<String> {
    transition["readSet"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find_map(|entry| entry.strip_prefix("target-def:").map(str::to_string))
}
