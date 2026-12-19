//! `napl merge`: the C-10 three-way merge over snapshots, the post-git
//! `--repair-head` flow and the conflict predictor (I-12). A prototype behind
//! the `proto-merge` cargo feature.

#[cfg(feature = "proto-merge")]
use std::collections::{BTreeMap, BTreeSet};
#[cfg(feature = "proto-merge")]
use std::path::Path;

#[cfg(feature = "proto-merge")]
use napl_store::store_hash::{object_name, verify_object, ObjectKind};
#[cfg(feature = "proto-merge")]
use napl_store::store_merge::{
    ancestors, merge_modules, predict, relate, site_of, site_token, Conflict, ModuleInput, Modules, Outcome,
    Relation,
};
#[cfg(feature = "proto-merge")]
use serde_json::{json, Map, Value};

#[cfg(feature = "proto-merge")]
use crate::canon::{canonical_bytes, hash_json, is_object_name};
#[cfg(feature = "proto-merge")]
use crate::cli::{flag, has_switch, positionals_from, resolve_workspace, switch, usage, value, CliResult, FlagSpec, WORKSPACE_FLAG};
use crate::cli::CommandSpec;
#[cfg(feature = "proto-merge")]
use crate::disk::{self, Store, POINTER_LOCK, STORE_DIR};
#[cfg(feature = "proto-merge")]
use crate::error::{outcome_exit_code, outcome_slug, CompilerError, OutcomeCode, Result};
#[cfg(feature = "proto-merge")]
use crate::store_view::{get_blob, get_json, get_object, ObjectSource};

#[cfg(feature = "proto-merge")]
const MERGE_FLAGS: &[FlagSpec] = &[
    switch(
        "--repair-head",
        "write the merge snapshot after git stopped on .napl/store/HEAD in a merge, rebase or cherry-pick",
    ),
    value("--theirs", "the other side's snapshot hash, as git show MERGE_HEAD:.napl/store/HEAD prints it"),
    switch("--dry-run", "with --repair-head, compute and report without writing"),
    switch("--predict", "with two snapshots, predict the conflict sites without merging"),
    WORKSPACE_FLAG,
];

#[cfg(feature = "proto-merge")]
pub fn commands() -> &'static [CommandSpec] {
    &[CommandSpec {
        name: "merge",
        example: "napl merge --repair-head --theirs \"$(git show MERGE_HEAD:.napl/store/HEAD)\"",
        summary: "three-way merge two snapshots, or repair .napl/store/HEAD after git stops on it",
        usage: "napl merge --repair-head [--theirs <hash>] [--dry-run] | napl merge [--predict] <ours> <theirs>",
        flags: MERGE_FLAGS,
        passthrough: false,
        run: run_merge,
    }]
}

#[cfg(not(feature = "proto-merge"))]
pub fn commands() -> &'static [CommandSpec] {
    &[]
}

#[cfg(feature = "proto-merge")]
const RESULT_VERSION: u64 = 1;

#[cfg(feature = "proto-merge")]
const HEAD_PATH: &str = ".napl/store/HEAD";

#[cfg(feature = "proto-merge")]
const OBJECTS_PREFIX: &str = ".napl/store/objects/";

#[cfg(feature = "proto-merge")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Repair,
    Preview,
    Predict,
}

#[cfg(feature = "proto-merge")]
#[derive(Debug, Clone)]
struct Request {
    mode: Mode,
    ours: Option<String>,
    theirs: Option<String>,
    dry_run: bool,
}

/// A refusal with its pinned exit code and the extra fields I-12 names.
#[cfg(feature = "proto-merge")]
#[derive(Debug, Clone)]
struct Refusal {
    exit: i32,
    outcome: &'static str,
    detail: String,
    extra: Map<String, Value>,
}

#[cfg(feature = "proto-merge")]
fn refusal(exit: i32, outcome: &'static str, detail: String, extra: Value) -> Refusal {
    Refusal {
        exit,
        outcome,
        detail,
        extra: extra.as_object().cloned().unwrap_or_default(),
    }
}

#[cfg(feature = "proto-merge")]
fn from_error(err: CompilerError) -> Refusal {
    refusal(outcome_exit_code(err.code), outcome_slug(err.code), err.detail, json!({}))
}

#[cfg(feature = "proto-merge")]
type Step<T> = std::result::Result<T, Refusal>;

#[cfg(feature = "proto-merge")]
fn snapshot_hash_arg(raw: &str, label: &str) -> Result<String> {
    let trimmed = raw.trim_matches(|c: char| c.is_ascii_whitespace());
    if is_object_name(trimmed) {
        Ok(trimmed.to_string())
    } else {
        Err(usage(&format!("{label} must be a snapshot hash of 64 lowercase hex characters")))
    }
}

#[cfg(feature = "proto-merge")]
fn parse_request(args: &[String]) -> Result<Request> {
    let positionals = positionals_from(args, 1);
    let repair = has_switch(args, "--repair-head");
    let predict = has_switch(args, "--predict");
    let dry_run = has_switch(args, "--dry-run");
    let theirs = flag(args, "--theirs")?;
    if repair {
        if !positionals.is_empty() {
            return Err(usage("--repair-head takes no positional snapshots"));
        }
        if predict {
            return Err(usage("--predict cannot be combined with --repair-head"));
        }
        let theirs = theirs.map(|raw| snapshot_hash_arg(&raw, "--theirs")).transpose()?;
        return Ok(Request {
            mode: Mode::Repair,
            ours: None,
            theirs,
            dry_run,
        });
    }
    if theirs.is_some() || dry_run {
        return Err(usage("--theirs and --dry-run need --repair-head"));
    }
    let [ours, theirs] = positionals.as_slice() else {
        return Err(usage("napl merge needs --repair-head or exactly two snapshot hashes"));
    };
    Ok(Request {
        mode: if predict { Mode::Predict } else { Mode::Preview },
        ours: Some(snapshot_hash_arg(ours, "<ours>")?),
        theirs: Some(snapshot_hash_arg(theirs, "<theirs>")?),
        dry_run: false,
    })
}

#[cfg(feature = "proto-merge")]
fn run_merge(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let request = parse_request(args)?;
    let workspace = resolve_workspace(cwd, args)?;
    let outcome = match request.mode {
        Mode::Repair => repair_head(&workspace, &request),
        Mode::Preview | Mode::Predict => compare(&workspace, &request),
    };
    Ok(match outcome {
        Ok(value) => CliResult {
            stdout: canonical_bytes(&value),
            exit_code: 0,
        },
        Err(refused) => {
            let mut body = refused.extra;
            body.insert("v".into(), json!(RESULT_VERSION));
            body.insert("contractVersion".into(), json!(crate::version::CONTRACT_VERSION));
            body.insert("outcome".into(), json!(refused.outcome));
            body.insert("detail".into(), json!(refused.detail));
            body.insert("exitCode".into(), json!(refused.exit));
            body.insert("written".into(), json!(false));
            CliResult {
                stdout: canonical_bytes(&Value::Object(body)),
                exit_code: refused.exit,
            }
        }
    })
}

/// One snapshot as the merge reads it.
#[cfg(feature = "proto-merge")]
#[derive(Debug, Clone)]
struct SnapshotView {
    event: String,
    states: BTreeMap<(String, String), String>,
}

#[cfg(feature = "proto-merge")]
fn read_snapshot(source: &dyn ObjectSource, name: &str) -> Result<SnapshotView> {
    let event = crate::objects::snapshot_event(source, name)?;
    let states = crate::objects::snapshot_states(source, name)?;
    Ok(SnapshotView { event, states })
}

#[cfg(feature = "proto-merge")]
fn require_snapshot(source: &dyn ObjectSource, name: &str, absent: Refusal) -> Step<SnapshotView> {
    match source.envelope(name).map_err(from_error)? {
        None => Err(absent),
        Some(_) => read_snapshot(source, name).map_err(from_error),
    }
}

#[cfg(feature = "proto-merge")]
fn integrity_refusal(detail: String) -> Refusal {
    refusal(25, "store-integrity", detail, json!({}))
}

#[cfg(feature = "proto-merge")]
fn event_parents(source: &dyn ObjectSource, event: &str) -> Step<Vec<String>> {
    let value = get_json(source, event, ObjectKind::Event).map_err(from_error)?;
    let listed = value["parents"]
        .as_array()
        .ok_or_else(|| integrity_refusal(format!("event {event} has no parents list")))?;
    listed
        .iter()
        .map(|parent| {
            parent
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| integrity_refusal(format!("event {event} names a parent that is not a hash")))
        })
        .collect()
}

/// The event DAG as `relate` and `ancestors` walk it. Those walks cannot fail,
/// so the first unreadable event is kept here and `finish` turns it into the
/// refusal; a truncated ancestry never silently becomes a root.
#[cfg(feature = "proto-merge")]
struct Ancestry<'a> {
    source: &'a dyn ObjectSource,
    cache: BTreeMap<String, Vec<String>>,
    failure: Option<Refusal>,
}

#[cfg(feature = "proto-merge")]
impl<'a> Ancestry<'a> {
    fn new(source: &'a dyn ObjectSource) -> Self {
        Ancestry {
            source,
            cache: BTreeMap::new(),
            failure: None,
        }
    }

    fn parents(&mut self, event: &str) -> Vec<String> {
        if let Some(known) = self.cache.get(event) {
            return known.clone();
        }
        let parents = match event_parents(self.source, event) {
            Ok(parents) => parents,
            Err(refused) => {
                self.failure.get_or_insert(refused);
                Vec::new()
            }
        };
        self.cache.insert(event.to_string(), parents.clone());
        parents
    }

    fn finish<T>(self, value: T) -> Step<T> {
        match self.failure {
            Some(refused) => Err(refused),
            None => Ok(value),
        }
    }
}

#[cfg(feature = "proto-merge")]
fn relate_events(source: &dyn ObjectSource, ours: &str, theirs: &str) -> Step<Relation> {
    let mut ancestry = Ancestry::new(source);
    let relation = relate(ours, theirs, &mut |event: &str| ancestry.parents(event));
    ancestry.finish(relation)
}

/// Every snapshot the store holds, paired with the event it records.
#[cfg(feature = "proto-merge")]
fn snapshot_index(source: &dyn ObjectSource) -> Result<BTreeMap<String, String>> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for name in source.names()? {
        let Ok((kind, payload)) = get_object(source, &name) else {
            continue;
        };
        if kind != ObjectKind::Snapshot {
            continue;
        }
        if let Some(event) = serde_json::from_slice::<Value>(&payload)
            .ok()
            .and_then(|value| value["event"].as_str().map(str::to_string))
        {
            out.insert(name, event);
        }
    }
    Ok(out)
}

#[cfg(feature = "proto-merge")]
fn snapshot_of_event(index: &BTreeMap<String, String>, event: &str) -> Option<String> {
    index
        .iter()
        .find(|(_, recorded)| recorded.as_str() == event)
        .map(|(snapshot, _)| snapshot.clone())
}

/// The one snapshot tip that is not an ancestor of ours, or `None` when every
/// snapshot in the store is already part of ours' history.
#[cfg(feature = "proto-merge")]
fn infer_theirs(source: &dyn ObjectSource, ours: &SnapshotView, ours_name: &str) -> Step<Option<String>> {
    let index = snapshot_index(source).map_err(from_error)?;
    let mut ancestry = Ancestry::new(source);
    let ours_anc = ancestors(&ours.event, &mut |event: &str| ancestry.parents(event));
    let candidates: BTreeMap<String, String> = index
        .into_iter()
        .filter(|(snapshot, event)| snapshot != ours_name && !ours_anc.contains(event))
        .collect();
    let mut covered: BTreeSet<String> = BTreeSet::new();
    for event in candidates.values() {
        let mut above = ancestors(event, &mut |parent: &str| ancestry.parents(parent));
        above.remove(event);
        covered.extend(above);
    }
    ancestry.finish(())?;
    let tips: Vec<String> = candidates
        .iter()
        .filter(|(_, event)| !covered.contains(*event))
        .map(|(snapshot, _)| snapshot.clone())
        .collect();
    match tips.as_slice() {
        [] => Ok(None),
        [only] => Ok(Some(only.clone())),
        _ => Err(refusal(
            31,
            "theirs-ambiguous",
            format!("{} snapshot tips are not ancestors of ours", tips.len()),
            json!({
                "candidates": tips,
                "hint": format!("pass --theirs \"$(git show MERGE_HEAD:{HEAD_PATH})\""),
            }),
        )),
    }
}

#[cfg(feature = "proto-merge")]
fn module_key(target: &str, module: &str) -> String {
    format!("{target}:{module}")
}

#[cfg(feature = "proto-merge")]
fn split_key(key: &str) -> (String, String) {
    match key.split_once(':') {
        Some((target, module)) => (target.to_string(), module.to_string()),
        None => (String::new(), key.to_string()),
    }
}

/// A side's module states as merge inputs: the prompt blob's text is the
/// source, and the rest of the module state is the generated part.
#[cfg(feature = "proto-merge")]
fn side_modules(source: &dyn ObjectSource, states: &BTreeMap<(String, String), String>) -> Result<Modules> {
    let mut out = Modules::new();
    for ((target, module), state) in states {
        let mut value = get_json(source, state, ObjectKind::ModuleState)?;
        let prompt = value
            .as_object_mut()
            .and_then(|body| body.remove("prompt"))
            .and_then(|prompt| prompt.as_str().map(str::to_string));
        let text = match prompt {
            Some(blob) => String::from_utf8_lossy(&get_blob(source, &blob)?).into_owned(),
            None => String::new(),
        };
        let mut generated = BTreeMap::new();
        generated.insert(
            "state".to_string(),
            String::from_utf8_lossy(&canonical_bytes(&value)).into_owned(),
        );
        out.insert(
            module_key(target, module),
            ModuleInput {
                source: text,
                generated: Some(generated),
            },
        );
    }
    Ok(out)
}

/// The objects a merge writes, by name, with their kind and payload.
#[cfg(feature = "proto-merge")]
type Pending = BTreeMap<String, (ObjectKind, Vec<u8>)>;

#[cfg(feature = "proto-merge")]
fn pending_json(pending: &mut Pending, kind: ObjectKind, value: &Value) -> String {
    let (name, payload) = hash_json(kind, value);
    pending.insert(name.clone(), (kind, payload));
    name
}

#[cfg(feature = "proto-merge")]
type StateTable = BTreeMap<(String, String), String>;

#[cfg(feature = "proto-merge")]
fn merged_state(
    module: &ModuleInput,
    sides: &[(&Modules, &StateTable)],
    key: &str,
    pending: &mut Pending,
) -> Result<String> {
    let (target, name) = split_key(key);
    for (modules, states) in sides {
        if modules.get(key) == Some(module) {
            if let Some(state) = states.get(&(target.clone(), name.clone())) {
                return Ok(state.clone());
            }
        }
    }
    let body = module
        .generated
        .as_ref()
        .and_then(|files| files.get("state"))
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .ok_or_else(|| crate::error::error(OutcomeCode::StoreIntegrity, format!("module {key} has no state to merge into")))?;
    let mut body = body;
    let blob = object_name(ObjectKind::Blob, module.source.as_bytes());
    pending.insert(blob.clone(), (ObjectKind::Blob, module.source.as_bytes().to_vec()));
    if let Some(map) = body.as_object_mut() {
        map.insert("prompt".into(), json!(blob));
    }
    Ok(pending_json(pending, ObjectKind::ModuleState, &body))
}

/// What a diverged merge computed: the merged snapshot's name and the objects
/// that make it up.
#[cfg(feature = "proto-merge")]
struct MergedSnapshot {
    head: String,
    parents: Vec<String>,
    pending: Pending,
}

#[cfg(feature = "proto-merge")]
struct Sides {
    ours: String,
    theirs: String,
    ours_view: SnapshotView,
    theirs_view: SnapshotView,
}

#[cfg(feature = "proto-merge")]
fn base_view(source: &dyn ObjectSource, bases: &[String]) -> Step<SnapshotView> {
    let index = snapshot_index(source).map_err(from_error)?;
    let mut named: Vec<String> = bases
        .iter()
        .map(|event| snapshot_of_event(&index, event).unwrap_or_else(|| event.clone()))
        .collect();
    named.sort();
    match bases {
        [] => Ok(SnapshotView {
            event: String::new(),
            states: BTreeMap::new(),
        }),
        [only] => match snapshot_of_event(&index, only) {
            Some(snapshot) => read_snapshot(source, &snapshot).map_err(from_error),
            None => Err(refusal(
                25,
                "store-integrity",
                format!("the merge base event {only} has no snapshot in the store"),
                json!({}),
            )),
        },
        _ => Err(refusal(
            32,
            "criss-cross",
            format!("{} merge bases; a criss-cross history is refused in beta", bases.len()),
            json!({ "bases": named }),
        )),
    }
}

#[cfg(feature = "proto-merge")]
fn conflict_entry(conflict: &Conflict) -> Value {
    let (target, module) = split_key(conflict.module());
    let mut entry = napl_store::store_merge::conflict_json(conflict);
    entry["module"] = json!(module);
    entry["target"] = json!(target);
    entry["site"] = json!(site_token(&site_of(conflict)));
    let detail = match conflict {
        Conflict::Sentence { .. } => "the same sentence changed differently on both sides",
        Conflict::Atom { .. } => "the same block changed differently on both sides, or was deleted on one",
        Conflict::FrontmatterScalar { .. } => "a frontmatter scalar changed differently on both sides",
        Conflict::Generated { .. } => "both sides changed the module and its generated code moved",
        Conflict::Module { .. } => "the module was added differently on both sides, or deleted on one and changed on the other",
    };
    if let Some(map) = entry.as_object_mut() {
        if matches!(conflict, Conflict::Generated { .. } | Conflict::Module { .. }) {
            map.remove("base");
            map.remove("ours");
            map.remove("theirs");
        }
        map.insert("detail".into(), json!(detail));
    }
    entry
}

#[cfg(feature = "proto-merge")]
fn merge_snapshot(source: &dyn ObjectSource, sides: &Sides, base: &SnapshotView) -> Step<MergedSnapshot> {
    let base_modules = side_modules(source, &base.states).map_err(from_error)?;
    let ours_modules = side_modules(source, &sides.ours_view.states).map_err(from_error)?;
    let theirs_modules = side_modules(source, &sides.theirs_view.states).map_err(from_error)?;
    let merged = match merge_modules(&base_modules, &ours_modules, &theirs_modules) {
        Outcome::Merged(modules) => modules,
        Outcome::Conflicted { conflicts, .. } => {
            let entries: Vec<Value> = conflicts.iter().map(conflict_entry).collect();
            return Err(refusal(
                30,
                "merge-conflict",
                format!("{} conflict(s) between the two sides", conflicts.len()),
                json!({ "conflicts": entries }),
            ));
        }
    };
    let mut pending: Pending = BTreeMap::new();
    let side_list = [
        (&ours_modules, &sides.ours_view.states),
        (&theirs_modules, &sides.theirs_view.states),
        (&base_modules, &base.states),
    ];
    let mut states: BTreeMap<(String, String), String> = BTreeMap::new();
    for (key, module) in &merged {
        let state = merged_state(module, &side_list, key, &mut pending).map_err(from_error)?;
        states.insert(split_key(key), state);
    }
    let mut parents = vec![sides.ours.clone(), sides.theirs.clone()];
    parents.sort();
    let write_set: BTreeSet<String> = states
        .iter()
        .filter(|(key, state)| {
            sides.ours_view.states.get(*key) != Some(*state) || sides.theirs_view.states.get(*key) != Some(*state)
        })
        .map(|((target, module), _)| crate::objects::state_write_key(target, module))
        .collect();
    let transition = json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "derivedProjections": [],
        "installPaths": [],
        "kind": "merge",
        "readSet": parents,
        "writeSet": write_set,
    });
    let transition_id = pending_json(&mut pending, ObjectKind::Transition, &transition);
    let event_parents = vec![sides.ours_view.event.clone(), sides.theirs_view.event.clone()];
    let event = pending_json(
        &mut pending,
        ObjectKind::Event,
        &crate::objects::event_json(&transition_id, &event_parents),
    );
    let mut snapshot = crate::objects::snapshot_json(&event, &states);
    snapshot["parents"] = json!(parents);
    let head = pending_json(&mut pending, ObjectKind::Snapshot, &snapshot);
    Ok(MergedSnapshot { head, parents, pending })
}

/// The result of merging two sides: the relation, and the merged snapshot when
/// they diverged.
#[cfg(feature = "proto-merge")]
enum Merged {
    UpToDate,
    FastForward,
    Snapshot(MergedSnapshot),
}

#[cfg(feature = "proto-merge")]
fn merge_sides(source: &dyn ObjectSource, sides: &Sides) -> Step<Merged> {
    match relate_events(source, &sides.ours_view.event, &sides.theirs_view.event)? {
        Relation::Same | Relation::UpToDate => Ok(Merged::UpToDate),
        Relation::FastForward => Ok(Merged::FastForward),
        Relation::Diverged { bases } => {
            let base = base_view(source, &bases)?;
            merge_snapshot(source, sides, &base).map(Merged::Snapshot)
        }
    }
}

#[cfg(feature = "proto-merge")]
fn absent_theirs(theirs: &str) -> Refusal {
    refusal(
        33,
        "theirs-absent",
        format!("snapshot {theirs} is not in the store; check out its pack"),
        json!({ "theirs": theirs }),
    )
}

#[cfg(feature = "proto-merge")]
fn load_sides(source: &dyn ObjectSource, ours: &str, theirs: &str) -> Step<Sides> {
    let ours_absent = refusal(
        25,
        "store-integrity",
        format!("ours {ours} is not in the store"),
        json!({}),
    );
    let ours_view = require_snapshot(source, ours, ours_absent)?;
    let theirs_view = require_snapshot(source, theirs, absent_theirs(theirs))?;
    Ok(Sides {
        ours: ours.to_string(),
        theirs: theirs.to_string(),
        ours_view,
        theirs_view,
    })
}

#[cfg(feature = "proto-merge")]
fn compare(workspace: &Path, request: &Request) -> Step<Value> {
    let store = disk::open(workspace);
    let ours = request.ours.clone().unwrap_or_default();
    let theirs = request.theirs.clone().unwrap_or_default();
    let sides = load_sides(&store, &ours, &theirs)?;
    if request.mode == Mode::Predict {
        return predict_sides(&store, &sides);
    }
    let (result, head, parents) = match merge_sides(&store, &sides)? {
        Merged::UpToDate => ("up-to-date", ours.clone(), Vec::new()),
        Merged::FastForward => ("fast-forward", theirs.clone(), Vec::new()),
        Merged::Snapshot(merged) => ("merged", merged.head, merged.parents),
    };
    Ok(result_json(
        "preview",
        &sides,
        "argument",
        result,
        &head,
        &parents,
        &[],
        false,
    ))
}

#[cfg(feature = "proto-merge")]
fn predict_sides(source: &dyn ObjectSource, sides: &Sides) -> Step<Value> {
    let relation = relate_events(source, &sides.ours_view.event, &sides.theirs_view.event)?;
    let (result, sites) = match relation {
        Relation::Same | Relation::UpToDate => ("up-to-date", Vec::new()),
        Relation::FastForward => ("fast-forward", Vec::new()),
        Relation::Diverged { bases } => {
            let base = base_view(source, &bases)?;
            let modules = |states| side_modules(source, states).map_err(from_error);
            let found = predict(
                &modules(&base.states)?,
                &modules(&sides.ours_view.states)?,
                &modules(&sides.theirs_view.states)?,
            );
            let tokens: Vec<String> = found.iter().map(site_token).collect();
            (if tokens.is_empty() { "merged" } else { "conflict" }, tokens)
        }
    };
    Ok(json!({
        "conflicts": sites,
        "mode": "predict",
        "outcome": "success",
        "ours": sides.ours,
        "result": result,
        "theirs": sides.theirs,
        "v": RESULT_VERSION,
        "written": false,
    }))
}

#[cfg(feature = "proto-merge")]
#[allow(clippy::too_many_arguments)]
fn result_json(
    mode: &str,
    sides: &Sides,
    theirs_source: &str,
    result: &str,
    head: &str,
    parents: &[String],
    stage: &[String],
    written: bool,
) -> Value {
    json!({
        "head": head,
        "mode": mode,
        "ours": sides.ours,
        "outcome": "success",
        "parents": parents,
        "remove": [],
        "repairedFromStages": [],
        "result": result,
        "stage": stage,
        "theirs": sides.theirs,
        "theirsSource": theirs_source,
        "v": RESULT_VERSION,
        "written": written,
    })
}

#[cfg(feature = "proto-merge")]
fn loose_path(name: &str) -> String {
    format!("{OBJECTS_PREFIX}{}/{}", &name[..2], &name[2..])
}

/// What a repair does to the store once the merge has decided.
#[cfg(feature = "proto-merge")]
enum Action<'a> {
    Keep,
    FastForward(&'a str),
    Merge(&'a MergedSnapshot),
}

#[cfg(feature = "proto-merge")]
fn read_loose(store: &Store, name: &str) -> Step<Option<Vec<u8>>> {
    let path = store.root.join("objects").join(&name[..2]).join(&name[2..]);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(from_error(disk::io(&path, &err))),
    }
}

#[cfg(feature = "proto-merge")]
fn is_held_intact(store: &Store, source: &dyn ObjectSource, name: &str) -> Step<bool> {
    let loose = read_loose(store, name)?;
    let viewed = source.envelope(name).map_err(from_error)?;
    let mut held = false;
    for bytes in loose.iter().chain(viewed.iter()) {
        if verify_object(name, bytes).is_err() {
            return Err(integrity_refusal(format!(
                "object {name} is already in the store and its bytes do not hash to its name"
            )));
        }
        held = true;
    }
    Ok(held)
}

#[cfg(feature = "proto-merge")]
fn new_object_paths(store: &Store, source: &dyn ObjectSource, merged: &MergedSnapshot) -> Step<Vec<String>> {
    let mut paths: Vec<String> = Vec::new();
    for name in merged.pending.keys() {
        if !is_held_intact(store, source, name)? {
            paths.push(loose_path(name));
        }
    }
    Ok(paths)
}

#[cfg(feature = "proto-merge")]
fn publish_and_move(store: &Store, ours: &str, merged: &MergedSnapshot) -> Step<()> {
    for (kind, payload) in merged.pending.values() {
        disk::publish(store, *kind, payload, "merge").map_err(from_error)?;
    }
    disk::compare_and_set_head(store, Some(ours), &merged.head).map_err(from_error)
}

#[cfg(feature = "proto-merge")]
fn write_repair(store: &Store, ours: &str, action: &Action) -> Step<()> {
    let found = store.head().map_err(from_error)?;
    if found.as_deref() != Some(ours) {
        return Err(from_error(crate::error::error(
            OutcomeCode::LockContended,
            format!(
                "head moved under the pointer lock: expected {ours}, found {}",
                found.as_deref().unwrap_or("none")
            ),
        )));
    }
    match action {
        Action::Keep => Ok(()),
        Action::FastForward(theirs) => disk::compare_and_set_head(store, Some(ours), theirs).map_err(from_error),
        Action::Merge(merged) => publish_and_move(store, ours, merged),
    }
}

/// Apply a decided repair under the pointer lock: nothing is written before
/// the lock is held and HEAD is confirmed to still be ours.
#[cfg(feature = "proto-merge")]
fn apply_repair(workspace: &Path, ours: &str, action: &Action) -> Step<()> {
    let store = disk::init(workspace).map_err(from_error)?;
    let guard = disk::take_lock(&store, POINTER_LOCK).map_err(from_error)?;
    let outcome = write_repair(&store, ours, action);
    let released = disk::release_lock(guard).map_err(from_error);
    outcome.and(released)
}

#[cfg(feature = "proto-merge")]
fn repair_head(workspace: &Path, request: &Request) -> Step<Value> {
    let write = !request.dry_run;
    crate::git::guard_legacy_store_ref(workspace).map_err(from_error)?;
    let store = disk::open(workspace);
    let ours = store.head().map_err(from_error)?.ok_or_else(|| {
        refusal(25, "store-integrity", format!("{STORE_DIR}/HEAD names no snapshot"), json!({}))
    })?;
    let ours_absent = refusal(
        25,
        "store-integrity",
        format!("{STORE_DIR}/HEAD names {ours}, which the store does not hold"),
        json!({}),
    );
    let ours_view = require_snapshot(&store, &ours, ours_absent)?;
    let (theirs, theirs_source) = match &request.theirs {
        Some(theirs) => (theirs.clone(), "flag"),
        None => (infer_theirs(&store, &ours_view, &ours)?.unwrap_or_else(|| ours.clone()), "inferred"),
    };
    let sides = load_sides(&store, &ours, &theirs)?;
    let merged = merge_sides(&store, &sides)?;
    let mut stage: Vec<String> = Vec::new();
    let (result, head, parents, action) = match &merged {
        Merged::UpToDate => ("up-to-date", ours.clone(), Vec::new(), Action::Keep),
        Merged::FastForward => ("fast-forward", theirs.clone(), Vec::new(), Action::FastForward(&theirs)),
        Merged::Snapshot(snapshot) => {
            stage.extend(new_object_paths(&store, &store, snapshot)?);
            ("merged", snapshot.head.clone(), snapshot.parents.clone(), Action::Merge(snapshot))
        }
    };
    stage.push(HEAD_PATH.to_string());
    stage.sort();
    stage.dedup();
    let moves_store = result != "up-to-date";
    if write && moves_store {
        apply_repair(workspace, &ours, &action)?;
    }
    if write {
        eprintln!("napl merge: {result}; stage with git add -- {}", stage.join(" "));
    }
    Ok(result_json(
        "repair-head",
        &sides,
        theirs_source,
        result,
        &head,
        &parents,
        &stage,
        write && moves_store,
    ))
}
