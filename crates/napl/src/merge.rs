//! `napl merge`: the C-10 three-way merge over snapshots, the post-git
//! `--repair-head` flow and the conflict predictor (I-12).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use napl_store::store_hash::{envelope_bytes, object_name, verify_object, ObjectKind};
use napl_store::store_merge::{
    ancestors, merge_modules, predict, relate, site_of, site_token, Conflict, ConflictSite,
    ModuleInput, Modules, Outcome, Relation,
};
use serde_json::{json, Map, Value};

use crate::canon::{canonical_bytes, hash_json, is_object_name};
use crate::cli::CommandSpec;
use crate::cli::{
    flag, has_switch, positionals_from, resolve_workspace, switch, usage, value, CliResult,
    FlagSpec, WORKSPACE_FLAG,
};
use crate::disk::{self, Store, POINTER_LOCK, STORE_DIR};
use crate::error::{outcome_exit_code, outcome_slug, CompilerError, OutcomeCode, Result};
use crate::kinds::{rejoin, ModuleKind};
use crate::objects::Lineage;
use crate::paths::normalize_path_key;
use crate::source::SourceModule;
use crate::store_view::{get_blob, get_json, get_object, ObjectSource};
use crate::transaction::held_by_others;
use crate::workspace::discover_sources;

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

const RESULT_VERSION: u64 = 1;

const HEAD_PATH: &str = ".napl/store/HEAD";

const OBJECTS_PREFIX: &str = ".napl/store/objects/";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Repair,
    Preview,
    Predict,
}

#[derive(Debug, Clone)]
struct Request {
    mode: Mode,
    ours: Option<String>,
    theirs: Option<String>,
    dry_run: bool,
}

/// A refusal with its pinned exit code and the extra fields I-12 names.
#[derive(Debug, Clone)]
struct Refusal {
    exit: i32,
    outcome: &'static str,
    detail: String,
    extra: Map<String, Value>,
}

fn refusal(exit: i32, outcome: &'static str, detail: String, extra: Value) -> Refusal {
    Refusal {
        exit,
        outcome,
        detail,
        extra: extra.as_object().cloned().unwrap_or_default(),
    }
}

fn from_error(err: CompilerError) -> Refusal {
    refusal(
        outcome_exit_code(err.code),
        outcome_slug(err.code),
        err.detail,
        json!({}),
    )
}

type Step<T> = std::result::Result<T, Refusal>;

fn snapshot_hash_arg(raw: &str, label: &str) -> Result<String> {
    let trimmed = raw.trim_matches(|c: char| c.is_ascii_whitespace());
    if is_object_name(trimmed) {
        Ok(trimmed.to_string())
    } else {
        Err(usage(&format!(
            "{label} must be a snapshot hash of 64 lowercase hex characters"
        )))
    }
}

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
        let theirs = theirs
            .map(|raw| snapshot_hash_arg(&raw, "--theirs"))
            .transpose()?;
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
        return Err(usage(
            "napl merge needs --repair-head or exactly two snapshot hashes",
        ));
    };
    Ok(Request {
        mode: if predict {
            Mode::Predict
        } else {
            Mode::Preview
        },
        ours: Some(snapshot_hash_arg(ours, "<ours>")?),
        theirs: Some(snapshot_hash_arg(theirs, "<theirs>")?),
        dry_run: false,
    })
}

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
            body.insert(
                "contractVersion".into(),
                json!(crate::version::CONTRACT_VERSION),
            );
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
#[derive(Debug, Clone)]
struct SnapshotView {
    event: String,
    states: BTreeMap<(String, String), String>,
    contract: u32,
    migrations: Vec<String>,
}

fn read_snapshot(source: &dyn ObjectSource, name: &str) -> Result<SnapshotView> {
    Ok(SnapshotView {
        event: crate::objects::snapshot_event(source, name)?,
        states: crate::objects::snapshot_states(source, name)?,
        contract: crate::contract::snapshot_contract(source, name)?,
        migrations: crate::objects::snapshot_migrations(source, name)?,
    })
}

fn require_snapshot(source: &dyn ObjectSource, name: &str, absent: Refusal) -> Step<SnapshotView> {
    match source.envelope(name).map_err(from_error)? {
        None => Err(absent),
        Some(_) => read_snapshot(source, name).map_err(from_error),
    }
}

fn integrity_refusal(detail: String) -> Refusal {
    refusal(25, "store-integrity", detail, json!({}))
}

fn event_parents(source: &dyn ObjectSource, event: &str) -> Step<Vec<String>> {
    let value = get_json(source, event, ObjectKind::Event).map_err(from_error)?;
    let listed = value["parents"]
        .as_array()
        .ok_or_else(|| integrity_refusal(format!("event {event} has no parents list")))?;
    listed
        .iter()
        .map(|parent| {
            parent.as_str().map(str::to_string).ok_or_else(|| {
                integrity_refusal(format!("event {event} names a parent that is not a hash"))
            })
        })
        .collect()
}

/// The event DAG as `relate` and `ancestors` walk it. Those walks cannot fail,
/// so the first unreadable event is kept here and `finish` turns it into the
/// refusal; a truncated ancestry never silently becomes a root.
struct Ancestry<'a> {
    source: &'a dyn ObjectSource,
    cache: BTreeMap<String, Vec<String>>,
    failure: Option<Refusal>,
}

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

fn relate_events(source: &dyn ObjectSource, ours: &str, theirs: &str) -> Step<Relation> {
    let mut ancestry = Ancestry::new(source);
    let relation = relate(ours, theirs, &mut |event: &str| ancestry.parents(event));
    ancestry.finish(relation)
}

/// Every snapshot the store holds, paired with the event it records.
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

fn snapshot_of_event(index: &BTreeMap<String, String>, event: &str) -> Option<String> {
    index
        .iter()
        .find(|(_, recorded)| recorded.as_str() == event)
        .map(|(snapshot, _)| snapshot.clone())
}

/// The loose object names under this workspace's store that git's index holds,
/// read from the index file. `None` when there is no repository, the index is
/// split or unreadable, or it tracks no store object, so nothing can be said.
fn git_indexed_objects(workspace: &Path) -> Option<BTreeSet<String>> {
    let full = std::fs::canonicalize(workspace).ok()?;
    let within = full
        .strip_prefix(crate::git::enclosing_repository(&full)?)
        .ok()?
        .to_str()?
        .to_string();
    let prefix = crate::paths::join_root(&within, OBJECTS_PREFIX.trim_end_matches('/')) + "/";
    let index = std::fs::read(crate::git::git_dir(&full)?.join("index")).ok()?;
    let config = crate::git::common_git_dir(&full)?.join("config");
    let sha256 = std::fs::read_to_string(config)
        .is_ok_and(|text| text.to_ascii_lowercase().contains("objectformat = sha256"));
    let tracked: BTreeSet<String> = index_paths(&index, if sha256 { 32 } else { 20 })?
        .iter()
        .filter_map(|path| std::str::from_utf8(path).ok()?.strip_prefix(&prefix))
        .map(|rest| rest.replace('/', ""))
        .collect();
    (!tracked.is_empty()).then_some(tracked)
}

/// The entry paths of a git index, versions 2 to 4.
fn index_paths(bytes: &[u8], hash_len: usize) -> Option<Vec<Vec<u8>>> {
    let word = |at: usize| {
        let four: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
        usize::try_from(u32::from_be_bytes(four)).ok()
    };
    let version = word(4)?;
    if bytes.get(..4)? != b"DIRC" || !(2..=4).contains(&version) {
        return None;
    }
    let mut at = 12;
    let mut path: Vec<u8> = Vec::new();
    let mut paths = Vec::new();
    for _ in 0..word(8)? {
        let start = at;
        at += 40 + hash_len;
        let extended = version >= 3 && bytes.get(at)? & 0x40 != 0;
        at += if extended { 4 } else { 2 };
        if version == 4 {
            let mut byte = *bytes.get(at)?;
            let mut strip = usize::from(byte & 0x7f);
            at += 1;
            while byte & 0x80 != 0 {
                byte = *bytes.get(at)?;
                strip = ((strip + 1) << 7) | usize::from(byte & 0x7f);
                at += 1;
            }
            path.truncate(path.len().checked_sub(strip)?);
        } else {
            path.clear();
        }
        let end = at + bytes.get(at..)?.iter().position(|byte| *byte == 0)?;
        path.extend_from_slice(&bytes[at..end]);
        at = if version == 4 {
            end + 1
        } else {
            start + ((end - start) / 8 + 1) * 8
        };
        paths.push(path.clone());
    }
    while at + 8 + hash_len <= bytes.len() {
        if &bytes[at..at + 4] == b"link" {
            return None;
        }
        at += 8 + word(at + 4)?;
    }
    Some(paths)
}

/// The one snapshot tip that is not an ancestor of ours, or `None` when every
/// snapshot in the store is already part of ours' history.
///
/// In a repository that tracks the store, a loose snapshot git's index does not
/// hold came from neither the checked-out ref nor the merged head: a commit that
/// died left it, and it is no candidate.
fn infer_theirs(
    workspace: &Path,
    source: &dyn ObjectSource,
    ours: &SnapshotView,
    ours_name: &str,
) -> Step<Option<String>> {
    let index = snapshot_index(source).map_err(from_error)?;
    let mut ancestry = Ancestry::new(source);
    let ours_anc = ancestors(&ours.event, &mut |event: &str| ancestry.parents(event));
    let tracked = git_indexed_objects(workspace);
    let orphaned = |snapshot: &str| {
        tracked.as_ref().is_some_and(|tracked| {
            !tracked.contains(snapshot)
                && snapshot.split_at_checked(2).is_some_and(|(head, tail)| {
                    workspace
                        .join(OBJECTS_PREFIX)
                        .join(head)
                        .join(tail)
                        .is_file()
                })
        })
    };
    let candidates: BTreeMap<String, String> = index
        .into_iter()
        .filter(|(snapshot, event)| {
            snapshot != ours_name && !ours_anc.contains(event) && !orphaned(snapshot)
        })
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

fn module_key(target: &str, module: &str) -> String {
    format!("{target}:{module}")
}

fn split_key(key: &str) -> (String, String) {
    match key.split_once(':') {
        Some((target, module)) => (target.to_string(), module.to_string()),
        None => (String::new(), key.to_string()),
    }
}

/// A side's module states as merge inputs: the prompt blob's text is the
/// source, and the rest of the module state is the generated part, without the
/// contract it was written under, which is no change a side made. A state from
/// before the prompt path was recorded reads with the path the workspace holds,
/// which the migration would fill in, so that is no change a side made either.
fn side_modules(
    source: &dyn ObjectSource,
    states: &BTreeMap<(String, String), String>,
    sources: &[SourceModule],
) -> Result<Modules> {
    let mut out = Modules::new();
    for ((target, module), state) in states {
        let mut value = get_json(source, state, ObjectKind::ModuleState)?;
        if value.get("promptPath").is_none() {
            if let Some(declared) = sources.iter().find(|one| one.module == *module) {
                value["promptPath"] = json!(declared.path);
            }
        }
        let prompt = value
            .as_object_mut()
            .and_then(|body| {
                body.remove("contractVersion");
                body.remove("prompt")
            })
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
type Pending = BTreeMap<String, (ObjectKind, Vec<u8>)>;

fn pending_json(pending: &mut Pending, kind: ObjectKind, value: &Value) -> String {
    let (name, payload) = hash_json(kind, value);
    pending.insert(name.clone(), (kind, payload));
    name
}

type StateTable = BTreeMap<(String, String), String>;

fn merged_state(
    module: &ModuleInput,
    sides: &[(&Modules, &StateTable)],
    key: &str,
    pending: &mut Pending,
) -> Result<String> {
    let held = sides
        .iter()
        .filter(|(modules, _)| modules.get(key) == Some(module))
        .filter_map(|(_, states)| states.get(&split_key(key)))
        .min();
    if let Some(state) = held {
        return Ok(state.clone());
    }
    let body = module
        .generated
        .as_ref()
        .and_then(|files| files.get("state"))
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .ok_or_else(|| {
            crate::error::error(
                OutcomeCode::StoreIntegrity,
                format!("module {key} has no state to merge into"),
            )
        })?;
    let mut body = body;
    let blob = object_name(ObjectKind::Blob, module.source.as_bytes());
    pending.insert(
        blob.clone(),
        (ObjectKind::Blob, module.source.as_bytes().to_vec()),
    );
    if let Some(map) = body.as_object_mut() {
        map.insert("prompt".into(), json!(blob));
        map.insert(
            "contractVersion".into(),
            json!(crate::version::CONTRACT_VERSION),
        );
    }
    Ok(pending_json(pending, ObjectKind::ModuleState, &body))
}

/// The paths two or more recorded modules of these states hold, each with its
/// holders as target and name. Spellings that differ only in case are one path.
pub(crate) fn held_twice(
    source: &dyn ObjectSource,
    states: &StateTable,
) -> Result<BTreeMap<String, Vec<(String, String)>>> {
    let mut named: BTreeMap<String, (String, Vec<(String, String)>)> = BTreeMap::new();
    for (path, holders) in held_by_others(source, states, &Default::default())? {
        named
            .entry(normalize_path_key(&path))
            .or_insert_with(|| (path, Vec::new()))
            .1
            .extend(holders);
    }
    Ok(named
        .into_values()
        .filter(|(_, holders)| holders.len() > 1)
        .map(|(path, mut holders)| {
            holders.sort();
            (path, holders)
        })
        .collect())
}

/// The `heldTwice` member, as `status` and `merge` both say it.
pub(crate) fn held_twice_json(held: &BTreeMap<String, Vec<(String, String)>>) -> Vec<Value> {
    held.iter()
        .map(|(path, holders)| {
            let held_by: Vec<Value> = holders
                .iter()
                .map(|(target, module)| json!({ "module": module, "target": target }))
                .collect();
            json!({ "heldBy": held_by, "path": path })
        })
        .collect()
}

/// The store with the objects a merge has not published yet laid over it.
struct Unpublished<'a> {
    source: &'a dyn ObjectSource,
    pending: &'a Pending,
}

impl ObjectSource for Unpublished<'_> {
    fn envelope(&self, name: &str) -> Result<Option<Vec<u8>>> {
        match self.pending.get(name) {
            Some((kind, payload)) => Ok(Some(envelope_bytes(*kind, payload))),
            None => self.source.envelope(name),
        }
    }

    fn head(&self) -> Result<Option<String>> {
        self.source.head()
    }

    fn names(&self) -> Result<Vec<String>> {
        self.source.names()
    }
}

/// The paths the merged states hold twice that neither side alone held twice.
fn held_twice_by_merging(
    source: &dyn ObjectSource,
    merged: &StateTable,
    pending: &Pending,
    sides: &Sides,
) -> Result<BTreeMap<String, Vec<(String, String)>>> {
    let mut alone: BTreeSet<String> = BTreeSet::new();
    for view in [&sides.ours_view, &sides.theirs_view] {
        alone.extend(
            held_twice(source, &view.states)?
                .keys()
                .map(|path| normalize_path_key(path)),
        );
    }
    let mut held = held_twice(&Unpublished { source, pending }, merged)?;
    held.retain(|path, _| !alone.contains(&normalize_path_key(path)));
    Ok(held)
}

/// What a diverged merge computed: the merged snapshot's name, the objects that
/// make it up, and the paths it holds twice through the merge.
struct MergedSnapshot {
    head: String,
    parents: Vec<String>,
    pending: Pending,
    held_twice: Vec<Value>,
}

struct Sides {
    ours: String,
    theirs: String,
    ours_view: SnapshotView,
    theirs_view: SnapshotView,
}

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
            contract: crate::version::CONTRACT_VERSION,
            migrations: Vec::new(),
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
            format!(
                "{} merge bases; a criss-cross history is refused in beta",
                bases.len()
            ),
            json!({ "bases": named }),
        )),
    }
}

/// What became of a module both sides changed: one joined state, or the reason
/// its conflict stands.
enum Join {
    State(String, String),
    Refused(Option<String>),
}

/// An anchored or spec module holds no generated code, so two sides that each
/// landed it are joined claim by claim once their prose merged, and only a
/// generated module stays a conflict.
fn join_states(
    source: &dyn ObjectSource,
    key: &str,
    merged: Option<&ModuleInput>,
    views: [&StateTable; 3],
    pending: &mut Pending,
) -> Result<Join> {
    let (target, module) = split_key(key);
    let kind = [ModuleKind::Anchored, ModuleKind::Spec]
        .into_iter()
        .find(|kind| kind.as_str() == target);
    let (Some(kind), Some(prose)) = (kind, merged) else {
        return Ok(Join::Refused(None));
    };
    let mut bodies = Vec::with_capacity(views.len());
    for view in views {
        let Some(state) = view.get(&split_key(key)) else {
            return Ok(Join::Refused(None));
        };
        bodies.push(get_json(source, state, ObjectKind::ModuleState)?);
    }
    let Some(path) = bodies.iter().find_map(|body| body["promptPath"].as_str()) else {
        return Ok(Join::Refused(Some(
            "no side records the prompt's path".to_string(),
        )));
    };
    let path = path.to_string();
    let [was, mine, yours] = [&bodies[0], &bodies[1], &bodies[2]];
    match rejoin(&module, kind, &path, &prose.source, [was, mine, yours]) {
        Ok(joined) => {
            for object in joined.objects {
                pending.insert(object.name, (object.kind, object.payload));
            }
            let state = pending_json(pending, ObjectKind::ModuleState, &joined.body);
            Ok(Join::State(key.to_string(), state))
        }
        Err(why) => Ok(Join::Refused(Some(why))),
    }
}

fn joins(
    source: &dyn ObjectSource,
    key: &str,
    sides: [&Modules; 3],
    views: [&StateTable; 3],
) -> bool {
    let [base, ours, theirs] = sides;
    let merged = match merge_modules(base, ours, theirs) {
        Outcome::Merged(modules) => modules,
        Outcome::Conflicted { merged, .. } => merged,
    };
    let mut unused = BTreeMap::new();
    matches!(
        join_states(source, key, merged.get(key), views, &mut unused),
        Ok(Join::State(..))
    )
}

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
        if matches!(
            conflict,
            Conflict::Generated { .. } | Conflict::Module { .. }
        ) {
            map.remove("base");
            map.remove("ours");
            map.remove("theirs");
        }
        map.insert("detail".into(), json!(detail));
    }
    entry
}

/// A side as the merge joins it: a side from before this contract stands on its
/// own migration, whose objects the merge publishes with its own.
fn converted(
    source: &dyn ObjectSource,
    sources: &[SourceModule],
    name: &str,
    view: &SnapshotView,
    pending: &mut Pending,
) -> Result<(String, SnapshotView)> {
    if view.contract == crate::version::CONTRACT_VERSION {
        return Ok((name.to_string(), view.clone()));
    }
    let done = crate::migrate::convert(source, name, sources)?;
    for object in done.objects {
        pending.insert(object.name, (object.kind, object.payload));
    }
    let view = SnapshotView {
        event: done.event,
        states: done.states,
        contract: crate::version::CONTRACT_VERSION,
        migrations: done.lineage.migrations,
    };
    Ok((done.snapshot, view))
}

fn merge_snapshot(
    source: &dyn ObjectSource,
    sources: &[SourceModule],
    sides: &Sides,
    base: &SnapshotView,
) -> Step<MergedSnapshot> {
    let base_modules = side_modules(source, &base.states, sources).map_err(from_error)?;
    let ours_modules =
        side_modules(source, &sides.ours_view.states, sources).map_err(from_error)?;
    let theirs_modules =
        side_modules(source, &sides.theirs_view.states, sources).map_err(from_error)?;
    let mut pending: Pending = BTreeMap::new();
    let (mut merged, conflicts) = match merge_modules(&base_modules, &ours_modules, &theirs_modules)
    {
        Outcome::Merged(modules) => (modules, Vec::new()),
        Outcome::Conflicted { conflicts, merged } => (merged, conflicts),
    };
    let mut rejoined: BTreeMap<String, String> = BTreeMap::new();
    let mut entries: Vec<Value> = Vec::new();
    for conflict in &conflicts {
        let joined = match conflict {
            Conflict::Generated { module: key, .. } => {
                let views = [
                    &base.states,
                    &sides.ours_view.states,
                    &sides.theirs_view.states,
                ];
                join_states(source, key, merged.get(key), views, &mut pending)
                    .map_err(from_error)?
            }
            _ => Join::Refused(None),
        };
        match joined {
            Join::State(key, state) => {
                merged.remove(&key);
                rejoined.insert(key, state);
            }
            Join::Refused(why) => {
                let mut entry = conflict_entry(conflict);
                if let Some(why) = why {
                    entry["detail"] = json!(format!(
                        "{}: {why}",
                        entry["detail"].as_str().unwrap_or_default()
                    ));
                }
                entries.push(entry);
            }
        }
    }
    if !entries.is_empty() {
        return Err(refusal(
            30,
            "merge-conflict",
            format!("{} conflict(s) between the two sides", entries.len()),
            json!({ "conflicts": entries }),
        ));
    }
    let mut join = |name: &str, view: &SnapshotView| {
        converted(source, sources, name, view, &mut pending).map_err(from_error)
    };
    let (ours, ours_view) = join(&sides.ours, &sides.ours_view)?;
    let (theirs, theirs_view) = join(&sides.theirs, &sides.theirs_view)?;
    let base_states = if base.contract == crate::version::CONTRACT_VERSION {
        base.states.clone()
    } else {
        let (placed, objects) =
            crate::migrate::placed_states(source, &base.states, sources).map_err(from_error)?;
        for object in objects {
            pending.insert(object.name, (object.kind, object.payload));
        }
        placed
    };
    let side_list = [
        (&ours_modules, &ours_view.states),
        (&theirs_modules, &theirs_view.states),
        (&base_modules, &base_states),
    ];
    let mut states: BTreeMap<(String, String), String> = rejoined
        .iter()
        .map(|(key, state)| (split_key(key), state.clone()))
        .collect();
    for (key, module) in &merged {
        let state = merged_state(module, &side_list, key, &mut pending).map_err(from_error)?;
        states.insert(split_key(key), state);
    }
    let mut parents = vec![ours, theirs];
    parents.sort();
    let write_set: BTreeSet<String> = states
        .iter()
        .filter(|(key, state)| {
            sides.ours_view.states.get(*key) != Some(*state)
                || sides.theirs_view.states.get(*key) != Some(*state)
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
    let event_parents = vec![ours_view.event, theirs_view.event];
    let event = pending_json(
        &mut pending,
        ObjectKind::Event,
        &crate::objects::event_json(&transition_id, &event_parents),
    );
    let migrations: BTreeSet<String> = ours_view
        .migrations
        .into_iter()
        .chain(theirs_view.migrations)
        .collect();
    let lineage = Lineage {
        parents: parents.clone(),
        migrations: migrations.into_iter().collect(),
    };
    let snapshot = crate::objects::snapshot_json(&event, &states, &lineage);
    let head = pending_json(&mut pending, ObjectKind::Snapshot, &snapshot);
    let held = held_twice_by_merging(source, &states, &pending, sides).map_err(from_error)?;
    Ok(MergedSnapshot {
        head,
        parents,
        pending,
        held_twice: held_twice_json(&held),
    })
}

/// The result of merging two sides: the relation, and the merged snapshot when
/// they diverged.
enum Merged {
    UpToDate,
    FastForward,
    Snapshot(MergedSnapshot),
}

fn merge_sides(workspace: &Path, source: &dyn ObjectSource, sides: &Sides) -> Step<Merged> {
    match relate_events(source, &sides.ours_view.event, &sides.theirs_view.event)? {
        Relation::Same | Relation::UpToDate => Ok(Merged::UpToDate),
        Relation::FastForward => Ok(Merged::FastForward),
        Relation::Diverged { bases } => {
            let base = base_view(source, &bases)?;
            let sources = discover_sources(workspace).unwrap_or_default();
            merge_snapshot(source, &sources, sides, &base).map(Merged::Snapshot)
        }
    }
}

fn absent_theirs(theirs: &str) -> Refusal {
    refusal(
        33,
        "theirs-absent",
        format!("snapshot {theirs} is not in the store; check out its pack"),
        json!({ "theirs": theirs }),
    )
}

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

fn compare(workspace: &Path, request: &Request) -> Step<Value> {
    let store = disk::open(workspace);
    let ours = request.ours.clone().unwrap_or_default();
    let theirs = request.theirs.clone().unwrap_or_default();
    let sides = load_sides(&store, &ours, &theirs)?;
    if request.mode == Mode::Predict {
        let sources = discover_sources(workspace).unwrap_or_default();
        return predict_sides(&store, &sources, &sides);
    }
    let (result, head, parents, held) = match merge_sides(workspace, &store, &sides)? {
        Merged::UpToDate => ("up-to-date", ours.clone(), Vec::new(), Vec::new()),
        Merged::FastForward => ("fast-forward", theirs.clone(), Vec::new(), Vec::new()),
        Merged::Snapshot(merged) => ("merged", merged.head, merged.parents, merged.held_twice),
    };
    Ok(result_json(
        "preview",
        &sides,
        "argument",
        result,
        &head,
        &parents,
        &[],
        &held,
        false,
    ))
}

fn predict_sides(
    source: &dyn ObjectSource,
    sources: &[SourceModule],
    sides: &Sides,
) -> Step<Value> {
    let relation = relate_events(source, &sides.ours_view.event, &sides.theirs_view.event)?;
    let mut held = Vec::new();
    let (result, sites) = match relation {
        Relation::Same | Relation::UpToDate => ("up-to-date", Vec::new()),
        Relation::FastForward => ("fast-forward", Vec::new()),
        Relation::Diverged { bases } => {
            let base = base_view(source, &bases)?;
            let modules = |states| side_modules(source, states, sources).map_err(from_error);
            let (was, mine, yours) = (
                modules(&base.states)?,
                modules(&sides.ours_view.states)?,
                modules(&sides.theirs_view.states)?,
            );
            let mut found = predict(&was, &mine, &yours);
            let views = [
                &base.states,
                &sides.ours_view.states,
                &sides.theirs_view.states,
            ];
            found.retain(|site| match site {
                ConflictSite::Generated(key) => !joins(source, key, [&was, &mine, &yours], views),
                _ => true,
            });
            let tokens: Vec<String> = found.iter().map(site_token).collect();
            if tokens.is_empty() {
                if let Ok(merged) = merge_snapshot(source, sources, sides, &base) {
                    held = merged.held_twice;
                }
            }
            (
                if tokens.is_empty() {
                    "merged"
                } else {
                    "conflict"
                },
                tokens,
            )
        }
    };
    Ok(say_held_twice(
        json!({
            "conflicts": sites,
            "mode": "predict",
            "outcome": "success",
            "ours": sides.ours,
            "result": result,
            "theirs": sides.theirs,
            "v": RESULT_VERSION,
            "written": false,
        }),
        &held,
    ))
}

/// The `heldTwice` member, said only when there is something to say.
fn say_held_twice(mut body: Value, held: &[Value]) -> Value {
    if !held.is_empty() {
        body["heldTwice"] = json!(held);
    }
    body
}

#[allow(clippy::too_many_arguments)]
fn result_json(
    mode: &str,
    sides: &Sides,
    theirs_source: &str,
    result: &str,
    head: &str,
    parents: &[String],
    stage: &[String],
    held: &[Value],
    written: bool,
) -> Value {
    let body = json!({
        "head": head,
        "mode": mode,
        "ours": sides.ours,
        "outcome": "success",
        "parents": parents,
        "remove": [],
        "result": result,
        "stage": stage,
        "theirs": sides.theirs,
        "theirsSource": theirs_source,
        "v": RESULT_VERSION,
        "written": written,
    });
    say_held_twice(body, held)
}

fn loose_path(name: &str) -> String {
    format!("{OBJECTS_PREFIX}{}/{}", &name[..2], &name[2..])
}

/// What a repair does to the store once the merge has decided.
enum Action<'a> {
    Keep,
    FastForward(&'a str),
    Merge(&'a MergedSnapshot),
}

fn read_loose(store: &Store, name: &str) -> Step<Option<Vec<u8>>> {
    let path = store.root.join("objects").join(&name[..2]).join(&name[2..]);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(from_error(disk::io(&path, &err))),
    }
}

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

fn new_object_paths(
    store: &Store,
    source: &dyn ObjectSource,
    merged: &MergedSnapshot,
) -> Step<Vec<String>> {
    let mut paths: Vec<String> = Vec::new();
    for name in merged.pending.keys() {
        if !is_held_intact(store, source, name)? {
            paths.push(loose_path(name));
        }
    }
    Ok(paths)
}

fn publish_and_move(store: &Store, ours: &str, merged: &MergedSnapshot) -> Step<()> {
    for (kind, payload) in merged.pending.values() {
        disk::publish(store, *kind, payload, "merge").map_err(from_error)?;
    }
    disk::compare_and_set_head(store, Some(ours), &merged.head).map_err(from_error)
}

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
        Action::FastForward(theirs) => {
            disk::compare_and_set_head(store, Some(ours), theirs).map_err(from_error)
        }
        Action::Merge(merged) => publish_and_move(store, ours, merged),
    }
}

/// Apply a decided repair under the pointer lock: nothing is written before
/// the lock is held and HEAD is confirmed to still be ours.
fn apply_repair(workspace: &Path, ours: &str, action: &Action) -> Step<()> {
    let store = disk::skeleton(workspace).map_err(from_error)?;
    let guard = disk::take_lock(&store, POINTER_LOCK).map_err(from_error)?;
    let outcome = crate::commit::recover(&store)
        .map_err(from_error)
        .and_then(|_| write_repair(&store, ours, action));
    let released = disk::release_lock(guard).map_err(from_error);
    outcome.and(released)
}

fn repair_head(workspace: &Path, request: &Request) -> Step<Value> {
    let write = !request.dry_run;
    crate::git::guard_legacy_store_ref(workspace).map_err(from_error)?;
    let store = disk::open(workspace);
    if write {
        crate::commit::recover(&store).map_err(from_error)?;
    }
    let ours = store.head().map_err(from_error)?.ok_or_else(|| {
        refusal(
            25,
            "store-integrity",
            format!("{STORE_DIR}/HEAD names no snapshot"),
            json!({}),
        )
    })?;
    let _publication = write
        .then(|| disk::hold_publication(&store))
        .transpose()
        .map_err(from_error)?;
    let ours_absent = refusal(
        25,
        "store-integrity",
        format!("{STORE_DIR}/HEAD names {ours}, which the store does not hold"),
        json!({}),
    );
    let ours_view = require_snapshot(&store, &ours, ours_absent)?;
    let (theirs, theirs_source) = match &request.theirs {
        Some(theirs) => (theirs.clone(), "flag"),
        None => (
            infer_theirs(workspace, &store, &ours_view, &ours)?.unwrap_or_else(|| ours.clone()),
            "inferred",
        ),
    };
    let sides = load_sides(&store, &ours, &theirs)?;
    let merged = merge_sides(workspace, &store, &sides)?;
    let mut stage: Vec<String> = Vec::new();
    let (result, head, parents, action) = match &merged {
        Merged::UpToDate => ("up-to-date", ours.clone(), Vec::new(), Action::Keep),
        Merged::FastForward => (
            "fast-forward",
            theirs.clone(),
            Vec::new(),
            Action::FastForward(&theirs),
        ),
        Merged::Snapshot(snapshot) => {
            stage.extend(new_object_paths(&store, &store, snapshot)?);
            (
                "merged",
                snapshot.head.clone(),
                snapshot.parents.clone(),
                Action::Merge(snapshot),
            )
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
        eprintln!(
            "napl merge: {result}; stage with git add -- {}",
            stage.join(" ")
        );
    }
    let mut body = result_json(
        "repair-head",
        &sides,
        theirs_source,
        result,
        &head,
        &parents,
        &stage,
        match &merged {
            Merged::Snapshot(snapshot) => &snapshot.held_twice,
            _ => &[],
        },
        write && moves_store,
    );
    if write && moves_store {
        crate::interop::agents_block::refresh_after_landing(workspace, &mut body);
    }
    Ok(body)
}
