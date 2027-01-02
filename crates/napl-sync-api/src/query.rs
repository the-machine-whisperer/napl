use crate::auth::{random_bytes, Caller};
use crate::cas::by_name;
use crate::db::{db_err, scoped};
use crate::records::{self, Records};
use crate::refname::{parse_ref, RefKind};
use crate::server::App;
use crate::wire::{ref_name_invalid, unavailable, usage, SyncError};
use napl::store_view::ObjectSource as _;
use napl_store::store_hash::{
    canonical_json, envelope_bytes, object_name, verify_object, ObjectKind,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_OUTPUT_LIMIT: usize = 16 * 1024 * 1024;
const MAX_CLOSURE_OBJECTS: usize = 100_000;
const MAX_CLOSURE_BYTES: usize = 256 * 1024 * 1024;
const FETCH_WIDTH: usize = 16;
const STDERR_LIMIT: usize = 64 * 1024;
const MEMORY_LIMIT: u64 = 2 * 1024 * 1024 * 1024;
const MAP_FILE: &str = ".q-map.json";
const DOCUMENT_FILE: &str = ".q-document.json";
const NO_DIFF: &str = "none";
const BASE_ABSENT: &str = "absent";
/// How many evaluations run at once, and how many of them may be one org's.
const SLOTS: usize = 4;
const SLOTS_OF_AN_ORG: usize = 2;
/// How long a question or a page waits for its place before it is refused.
const SLOT_WAIT: Duration = Duration::from_secs(5);

/// The places for `q` and for pages, and the share of each org in them.
pub struct QuerySlots {
    all: Arc<Semaphore>,
    orgs: Mutex<HashMap<String, Weak<Semaphore>>>,
}

/// One place, held until it is dropped.
struct Slot {
    _of_the_org: OwnedSemaphorePermit,
    _of_all: OwnedSemaphorePermit,
}

impl Default for QuerySlots {
    fn default() -> QuerySlots {
        QuerySlots {
            all: Arc::new(Semaphore::new(SLOTS)),
            orgs: Mutex::default(),
        }
    }
}

impl QuerySlots {
    /// The share of one org, kept for as long as somebody holds or waits for it.
    fn share(&self, org: &str) -> Arc<Semaphore> {
        let mut orgs = self.orgs.lock().unwrap_or_else(PoisonError::into_inner);
        orgs.retain(|_, share| share.strong_count() > 0);
        if let Some(share) = orgs.get(org).and_then(Weak::upgrade) {
            return share;
        }
        let share = Arc::new(Semaphore::new(SLOTS_OF_AN_ORG));
        orgs.insert(org.to_string(), Arc::downgrade(&share));
        share
    }

    /// Takes a place of the org's share first, so that no org has more than its
    /// share waiting among everybody's.
    async fn take(&self, org: &str) -> Result<Slot, SyncError> {
        let share = self.share(org);
        let both = async {
            let of_the_org = share.acquire_owned().await?;
            let of_all = self.all.clone().acquire_owned().await?;
            Ok::<Slot, tokio::sync::AcquireError>(Slot {
                _of_the_org: of_the_org,
                _of_all: of_all,
            })
        };
        tokio::time::timeout(SLOT_WAIT, both)
            .await
            .map_err(|_| unavailable("every place for a query is taken"))?
            .map_err(|error| unavailable(error.to_string()))
    }
}

const CLOSURE_SQL: &str = "
with recursive walk (hash) as (
    select $2::text
    union
    select e.dst from walk w
    cross join lateral (
        select x.dst from edges x where x.project = (select $1::text) and x.src = w.hash offset 0
    ) e
    where exists (
        select 1 from objects o
        where o.project = (select $1::text) and o.hash = w.hash and o.kind <> 'transition'
        offset 0
    )
)
select w.hash, (select o.kind from objects o where o.project = (select $1::text) and o.hash = w.hash),
    exists (select 1 from edges c where c.project = (select $1::text) and c.dst = w.hash and c.role = 'code' offset 0),
    exists (select 1 from edges c where c.project = (select $1::text) and c.dst = w.hash and not c.promisable offset 0)
from walk w";

const RECORDS_SQL: &str = "
with recursive walk (hash) as (
    select unnest($2::text[])
    union
    select e.dst from walk w
    cross join lateral (
        select x.dst from edges x
        where x.project = (select $1::text) and x.src = w.hash and x.role in ('proposal', 'decision', 'prompt')
        offset 0
    ) e
)
select w.hash from walk w
where exists (select 1 from objects o where o.project = (select $1::text) and o.hash = w.hash offset 0)";

const MAX_PLACED_PROPOSALS: i64 = 500;
const PLACED_SQL: &str = "
select l.dst, p.dst from unnest($2::text[]) t (hash)
cross join lateral (
    select x.src, x.dst from edges x where x.project = (select $1::text) and x.dst = t.hash and x.role = 'landing' offset 0
) l
cross join lateral (
    select x.dst from edges x where x.project = (select $1::text) and x.src = l.src and x.role = 'proposal' offset 0
) p
cross join lateral (
    select y.created_at from objects y where y.project = (select $1::text) and y.hash = p.dst offset 0
) o
order by o.created_at desc, p.dst limit $3";

#[derive(Debug, Clone)]
pub struct QueryConfig {
    pub evaluator: PathBuf,
    pub timeout: Duration,
    pub output_limit: usize,
}

impl QueryConfig {
    pub fn new(evaluator: PathBuf) -> QueryConfig {
        QueryConfig {
            evaluator,
            timeout: DEFAULT_TIMEOUT,
            output_limit: DEFAULT_OUTPUT_LIMIT,
        }
    }
}

#[derive(Debug, Default)]
pub struct Closure {
    pub head: Option<String>,
    pub objects: BTreeMap<String, (ObjectKind, Vec<u8>)>,
    pub promised: BTreeSet<String>,
    pub placed: BTreeMap<String, String>,
    pub records: Records,
}

fn too_large() -> SyncError {
    SyncError::new(
        413,
        "resource-limit",
        "the ref's closure is too large to evaluate",
    )
}

fn incomplete(detail: impl Into<String>) -> SyncError {
    unavailable(format!(
        "the stored closure is not readable: {}",
        detail.into()
    ))
}

async fn fetch(
    app: &App,
    project: &str,
    names: Vec<String>,
) -> Result<Vec<(String, Vec<u8>)>, SyncError> {
    let project: Arc<str> = Arc::from(project);
    let mut fetched = Vec::with_capacity(names.len());
    for chunk in names.chunks(FETCH_WIDTH) {
        let mut tasks = JoinSet::new();
        for name in chunk {
            let (store, project, name) = (app.store.clone(), project.clone(), name.clone());
            tasks.spawn(async move { store.get(&project, &name).await.map(|bytes| (name, bytes)) });
        }
        while let Some(done) = tasks.join_next().await {
            let (name, bytes) = done.map_err(|error| incomplete(error.to_string()))??;
            fetched.push((
                name.clone(),
                bytes.ok_or_else(|| incomplete(format!("object {name} is gone")))?,
            ));
        }
    }
    Ok(fetched)
}

async fn closure(
    app: &App,
    who: &Caller,
    project: &str,
    reference: &str,
) -> Result<Closure, SyncError> {
    let mut conn = app.db.conn().await?;
    let tx = scoped(&mut conn, &who.org).await?;
    let state = crate::cas::current_ref(&tx, project, reference).await?;
    let Some(head) = state.value else {
        tx.commit().await.map_err(db_err)?;
        return Ok(Closure::default());
    };
    by_name(&tx).await?;
    let rows = tx
        .query(CLOSURE_SQL, &[&project, &head])
        .await
        .map_err(db_err)?;
    let transitions: Vec<String> = rows
        .iter()
        .filter(|row| row.get::<_, Option<String>>(1).as_deref() == Some("transition"))
        .map(|row| row.get(0))
        .collect();
    let landed: Vec<(String, String)> = tx
        .query(PLACED_SQL, &[&project, &transitions, &MAX_PLACED_PROPOSALS])
        .await
        .map_err(db_err)?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let listed = records::stored(&tx, project, reference).await?;
    let recorded: Vec<String> = tx
        .query(RECORDS_SQL, &[&project, &records::object_names(&listed)])
        .await
        .map_err(db_err)?
        .iter()
        .map(|row| row.get(0))
        .collect();
    tx.commit().await.map_err(db_err)?;
    if rows.len() + recorded.len() > MAX_CLOSURE_OBJECTS {
        return Err(too_large());
    }
    let mut found = Closure {
        head: Some(head),
        records: listed,
        ..Closure::default()
    };
    let mut wanted = Vec::new();
    for row in &rows {
        let name: String = row.get(0);
        let kind: Option<String> = row.get(1);
        let (code, required): (bool, bool) = (row.get(2), row.get(3));
        match kind {
            Some(_) => wanted.push(name),
            None if code => {
                found.promised.insert(name);
            }
            None if required => return Err(incomplete(format!("object {name} was never stored"))),
            None => {}
        }
    }
    let walked: BTreeSet<&String> = wanted.iter().collect();
    let more: Vec<String> = recorded
        .into_iter()
        .filter(|name| !walked.contains(name))
        .collect();
    wanted.extend(more);
    let mut total = 0usize;
    for (name, bytes) in fetch(app, project, wanted).await? {
        total += bytes.len();
        if total > MAX_CLOSURE_BYTES {
            return Err(too_large());
        }
        let verified =
            verify_object(&name, &bytes).map_err(|error| incomplete(error.to_string()))?;
        found
            .objects
            .insert(name, (verified.kind, verified.payload));
    }
    found.placed = placed(app, project, &found, landed).await?;
    Ok(found)
}

fn module_of(value: &Value) -> Option<&str> {
    value.get("module").and_then(Value::as_str)
}

async fn placed(
    app: &App,
    project: &str,
    found: &Closure,
    landed: Vec<(String, String)>,
) -> Result<BTreeMap<String, String>, SyncError> {
    let names: BTreeSet<String> = landed
        .iter()
        .map(|(_, proposal)| proposal.clone())
        .collect();
    let mut proposals: HashMap<String, Value> = HashMap::new();
    for (name, bytes) in fetch(app, project, names.into_iter().collect()).await? {
        let body = verify_object(&name, &bytes)
            .ok()
            .filter(|verified| verified.kind == ObjectKind::Proposal)
            .and_then(|verified| serde_json::from_slice(&verified.payload).ok());
        proposals.extend(body.map(|body| (name, body)));
    }
    let mut out = BTreeMap::new();
    for (transition, proposal) in &landed {
        let landed_module = found
            .objects
            .get(transition)
            .and_then(|(_, payload)| serde_json::from_slice::<Value>(payload).ok());
        let Some(proposal) = proposals.get(proposal) else {
            continue;
        };
        let (Some(module), Some(path)) = (
            module_of(proposal),
            proposal.get("modulePath").and_then(Value::as_str),
        ) else {
            continue;
        };
        if landed_module.as_ref().and_then(module_of) == Some(module) {
            out.entry(module.to_string())
                .or_insert_with(|| path.to_string());
        }
    }
    Ok(out)
}

pub fn safe_relative(path: &str) -> bool {
    let candidate = Path::new(path);
    !path.is_empty()
        && !path.contains('\\')
        && candidate.components().all(|part| match part {
            Component::Normal(name) => name.to_str().is_some_and(|name| !name.starts_with('.')),
            _ => false,
        })
}

struct Workspace {
    objects: BTreeMap<String, (ObjectKind, Vec<u8>)>,
    promised: BTreeSet<String>,
    renamed: BTreeMap<String, String>,
    trees: HashMap<String, String>,
}

impl Workspace {
    fn rename(&mut self, new: String, old: String) {
        let original = self.renamed.get(&old).cloned().unwrap_or(old);
        self.renamed.insert(new, original);
    }

    /// Stand a placeholder in for every covered file of an anchored module, which
    /// the hosted copy never holds, and name the placeholder in the state, so
    /// what did not move reads as unmoved.
    fn cover(
        &mut self,
        dir: &Path,
        head: &str,
        promised: &mut BTreeMap<String, String>,
    ) -> Result<String, SyncError> {
        let mut snapshot = self.json(head)?;
        let states = snapshot
            .get("states")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut changed = false;
        let mut rewritten = Vec::with_capacity(states.len());
        for mut entry in states {
            let hash = entry
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mut state = self.json(&hash)?;
            let covered: Vec<(String, String)> = state
                .get("coverage")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(path, held)| {
                    Some((path.clone(), held.get("fileHash")?.as_str()?.to_string()))
                })
                .collect();
            if covered.is_empty() {
                rewritten.push(entry);
                continue;
            }
            for (path, original) in covered {
                if !safe_relative(&path) {
                    return Err(incomplete(format!(
                        "`{path}` is not a path the store may name"
                    )));
                }
                let bytes = match std::fs::read(dir.join(&path)) {
                    Ok(bytes) => bytes,
                    Err(_) => {
                        let bytes = canonical_json(&json!({ "promised": original }));
                        write_file(dir, &path, &bytes)?;
                        promised.insert(path.clone(), original);
                        bytes
                    }
                };
                state["coverage"][&path]["fileHash"] =
                    Value::String(napl::reanchor::file_hash_hex(&bytes));
            }
            let new = self.add(ObjectKind::ModuleState, canonical_json(&state));
            self.rename(new.clone(), hash);
            entry["state"] = Value::String(new);
            changed = true;
            rewritten.push(entry);
        }
        if !changed {
            return Ok(head.to_string());
        }
        snapshot["states"] = Value::Array(rewritten);
        let new = self.add(ObjectKind::Snapshot, canonical_json(&snapshot));
        self.rename(new.clone(), head.to_string());
        Ok(new)
    }

    fn json(&self, name: &str) -> Result<Value, SyncError> {
        let (_, payload) = self
            .objects
            .get(name)
            .ok_or_else(|| incomplete(format!("object {name} is missing")))?;
        serde_json::from_slice(payload).map_err(|error| incomplete(error.to_string()))
    }

    fn add(&mut self, kind: ObjectKind, payload: Vec<u8>) -> String {
        let name = object_name(kind, &payload);
        self.objects.insert(name.clone(), (kind, payload));
        name
    }

    fn placeholder(&mut self, hash: &str) -> String {
        self.add(
            ObjectKind::Blob,
            canonical_json(&json!({ "promised": hash })),
        )
    }

    fn rewrite_tree(&mut self, name: &str) -> Result<String, SyncError> {
        if let Some(done) = self.trees.get(name) {
            return Ok(done.clone());
        }
        let mut tree = self.json(name)?;
        let mut changed = false;
        let entries = tree
            .get_mut("entries")
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .unwrap_or_default();
        let mut rewritten = Vec::with_capacity(entries.len());
        for mut entry in entries {
            let hash = entry
                .get("hash")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let next = match entry.get("kind").and_then(Value::as_str) {
                Some("dir") => self.rewrite_tree(&hash)?,
                _ if self.promised.contains(&hash) => self.placeholder(&hash),
                _ => hash.clone(),
            };
            changed |= next != hash;
            entry["hash"] = Value::String(next);
            rewritten.push(entry);
        }
        let result = if changed {
            tree["entries"] = Value::Array(rewritten);
            let new = self.add(ObjectKind::Tree, canonical_json(&tree));
            self.renamed.insert(new.clone(), name.to_string());
            new
        } else {
            name.to_string()
        };
        self.trees.insert(name.to_string(), result.clone());
        Ok(result)
    }

    fn rewrite_head(&mut self, head: &str) -> Result<String, SyncError> {
        let mut snapshot = self.json(head)?;
        let states = snapshot
            .get("states")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut changed = false;
        let mut rewritten = Vec::with_capacity(states.len());
        for mut entry in states {
            let hash = entry
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mut state = self.json(&hash)?;
            let tree = state
                .get("outputTree")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if self.objects.contains_key(&tree) {
                let next = self.rewrite_tree(&tree)?;
                if next != tree {
                    state["outputTree"] = Value::String(next);
                    let new = self.add(ObjectKind::ModuleState, canonical_json(&state));
                    self.renamed.insert(new.clone(), hash.clone());
                    entry["state"] = Value::String(new);
                    changed = true;
                }
            }
            rewritten.push(entry);
        }
        if !changed {
            return Ok(head.to_string());
        }
        snapshot["states"] = Value::Array(rewritten);
        let new = self.add(ObjectKind::Snapshot, canonical_json(&snapshot));
        self.renamed.insert(new.clone(), head.to_string());
        Ok(new)
    }

    fn files(
        &self,
        tree: &str,
        prefix: &str,
        out: &mut BTreeMap<String, String>,
    ) -> Result<(), SyncError> {
        let value = self.json(tree)?;
        for entry in value
            .get("entries")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (Some(name), Some(hash)) = (
                entry.get("name").and_then(Value::as_str),
                entry.get("hash").and_then(Value::as_str),
            ) else {
                return Err(incomplete("a tree entry has no name or hash"));
            };
            let path = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            if entry.get("kind").and_then(Value::as_str) == Some("dir") {
                self.files(hash, &path, out)?;
            } else {
                out.insert(path, hash.to_string());
            }
        }
        Ok(())
    }
}

fn source_root<'a>(paths: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut roots = BTreeSet::new();
    for path in paths {
        if let Some(index) = path.find("/src/") {
            roots.insert(path[..index].to_string());
        } else if path.starts_with("src/") {
            roots.insert(String::new());
        }
    }
    (roots.len() == 1).then(|| roots.into_iter().next().unwrap_or_default())
}

fn installed_paths(workspace: &Workspace, state: &str) -> Vec<String> {
    workspace
        .objects
        .values()
        .filter(|(kind, _)| *kind == ObjectKind::Transition)
        .filter_map(|(_, payload)| serde_json::from_slice::<Value>(payload).ok())
        .filter(|transition| transition.get("newState").and_then(Value::as_str) == Some(state))
        .flat_map(|transition| {
            transition
                .get("installPaths")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        })
        .filter_map(|path| path.as_str().map(str::to_string))
        .collect()
}

fn prompt_file(root: &str, module: &str) -> String {
    let base = root.rsplit('/').next().unwrap_or_default();
    let stem = if base.replace('-', "_") == module {
        base
    } else {
        module
    };
    if root.is_empty() {
        format!("{stem}.napl")
    } else {
        format!("{root}/{stem}.napl")
    }
}

fn recorded_path(state: &Value, placed: Option<&String>, root: Option<&str>) -> Option<String> {
    let usable = |path: &&str| path.ends_with(".napl") && safe_relative(path);
    if let Some(path) = state
        .get("promptPath")
        .and_then(Value::as_str)
        .filter(usable)
    {
        return Some(path.to_string());
    }
    let path = placed.map(String::as_str).filter(usable)?;
    let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
    root.is_none_or(|root| root == folder)
        .then(|| path.to_string())
}

fn write_file(dir: &Path, relative: &str, bytes: &[u8]) -> Result<(), SyncError> {
    if !safe_relative(relative) {
        return Err(incomplete(format!(
            "`{relative}` is not a path the store may name"
        )));
    }
    let path = dir.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| incomplete(error.to_string()))?;
    }
    std::fs::write(path, bytes).map_err(|error| incomplete(error.to_string()))
}

#[derive(Debug, Default)]
struct Mapping {
    renamed: BTreeMap<String, String>,
    promised: BTreeMap<String, String>,
}

fn claims_stay_inside(record: &[u8]) -> bool {
    napl::attribution::parse(&String::from_utf8_lossy(record)).is_none_or(|record| {
        record
            .entries
            .iter()
            .filter_map(|entry| entry.file.as_deref())
            .all(safe_relative)
    })
}

fn publish(dir: &Path, workspace: &Workspace, head: Option<&str>) -> Result<(), SyncError> {
    let store = dir.join(napl::disk::STORE_DIR);
    let failed = |error: std::io::Error| incomplete(error.to_string());
    std::fs::create_dir_all(store.join("objects")).map_err(failed)?;
    for (name, (kind, payload)) in &workspace.objects {
        let fanout = store.join("objects").join(&name[..2]);
        std::fs::create_dir_all(&fanout).map_err(failed)?;
        std::fs::write(fanout.join(&name[2..]), envelope_bytes(*kind, payload)).map_err(failed)?;
    }
    if let Some(head) = head {
        std::fs::write(store.join("HEAD"), format!("{head}\n")).map_err(failed)?;
    }
    Ok(())
}

/// Lay down the record files the branch's last push mirrored, and the policy
/// its record says governs.
fn write_records(dir: &Path, workspace: &Workspace, listed: &Records) -> Result<(), SyncError> {
    let store = dir.join(napl::disk::STORE_DIR);
    for (path, names) in listed {
        if !records::safe_path(path) {
            return Err(incomplete("a record names a file the store does not keep"));
        }
        let file = store.join(path);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).map_err(|error| incomplete(error.to_string()))?;
        }
        let lines: String = names.iter().map(|name| format!("{name}\n")).collect();
        std::fs::write(file, lines).map_err(|error| incomplete(error.to_string()))?;
    }
    let governing = listed
        .get(records::POLICY)
        .and_then(|names| names.first())
        .and_then(|name| workspace.objects.get(name));
    if let Some((ObjectKind::Blob, bytes)) = governing {
        std::fs::write(dir.join(napl::review::POLICY_FILE), bytes)
            .map_err(|error| incomplete(error.to_string()))?;
    }
    Ok(())
}

fn materialize(dir: &Path, closure: Closure) -> Result<(), SyncError> {
    let mut workspace = Workspace {
        objects: closure.objects,
        promised: closure.promised,
        renamed: BTreeMap::new(),
        trees: HashMap::new(),
    };
    let placed = closure.placed;
    let original = closure.head.clone();
    let head = match &original {
        Some(head) => Some(workspace.rewrite_head(head)?),
        None => None,
    };
    let mut mapping = Mapping::default();
    let mut written = BTreeSet::new();
    let states = match &head {
        Some(head) => workspace
            .json(head)?
            .get("states")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let originals = match &original {
        Some(original) => workspace
            .json(original)?
            .get("states")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        None => Vec::new(),
    };
    for (entry, before) in states.iter().zip(&originals) {
        let (Some(module), Some(state_hash), Some(original_hash)) = (
            entry.get("module").and_then(Value::as_str),
            entry.get("state").and_then(Value::as_str),
            before.get("state").and_then(Value::as_str),
        ) else {
            return Err(incomplete("a snapshot state names no module or state"));
        };
        let state = workspace.json(state_hash)?;
        let record = state.pointer("/attribution/record").and_then(Value::as_str);
        if let Some((_, payload)) = record.and_then(|record| workspace.objects.get(record)) {
            if !claims_stay_inside(payload) {
                return Err(incomplete(
                    "an attribution claims a path outside the workspace",
                ));
            }
        }
        let mut files = BTreeMap::new();
        let tree = state
            .get("outputTree")
            .and_then(Value::as_str)
            .unwrap_or("");
        if workspace.objects.contains_key(tree) {
            workspace.files(tree, "", &mut files)?;
        }
        let mut original_files = BTreeMap::new();
        let original_tree = workspace.json(original_hash)?;
        let original_tree = original_tree
            .get("outputTree")
            .and_then(Value::as_str)
            .unwrap_or("");
        if workspace.objects.contains_key(original_tree) {
            workspace.files(original_tree, "", &mut original_files)?;
        }
        for (path, hash) in &original_files {
            if workspace.promised.contains(hash) {
                mapping.promised.insert(path.clone(), hash.clone());
            }
        }
        for (path, hash) in &files {
            let (_, payload) = workspace
                .objects
                .get(hash)
                .ok_or_else(|| incomplete(format!("blob {hash} is missing")))?;
            write_file(dir, path, payload)?;
        }
        let root = source_root(files.keys().map(String::as_str)).or_else(|| {
            source_root(
                installed_paths(&workspace, original_hash)
                    .iter()
                    .map(String::as_str),
            )
        });
        let recorded = recorded_path(&state, placed.get(module), root.as_deref());
        let root = root.unwrap_or_default();
        let prompt = state.get("prompt").and_then(Value::as_str);
        if let Some((_, payload)) = prompt.and_then(|prompt| workspace.objects.get(prompt)) {
            let relative = recorded.unwrap_or_else(|| prompt_file(&root, module));
            if module.contains('/') {
                return Err(incomplete(format!("module `{module}` is not a file name")));
            }
            if written.insert(relative.clone()) {
                write_file(dir, &relative, payload)?;
            }
            if !root.is_empty() && !dir.join(&root).join("Cargo.toml").exists() {
                write_file(dir, &format!("{root}/Cargo.toml"), b"")?;
            }
        }
    }
    let head = match head {
        Some(head) => Some(workspace.cover(dir, &head, &mut mapping.promised)?),
        None => None,
    };
    publish(dir, &workspace, head.as_deref())?;
    write_records(dir, &workspace, &closure.records)?;
    mapping.renamed = workspace.renamed;
    let map = json!({"renamed": mapping.renamed, "promised": mapping.promised}).to_string();
    std::fs::write(dir.join(MAP_FILE), map).map_err(|error| incomplete(error.to_string()))
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch() -> Result<Scratch, SyncError> {
    let unique: String = random_bytes::<12>()?
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let path = std::env::temp_dir().join(format!("napl-sync-q-{unique}"));
    std::fs::create_dir_all(&path).map_err(|error| incomplete(error.to_string()))?;
    Ok(Scratch(path))
}

async fn read_capped<R: AsyncRead + Unpin>(reader: R, limit: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = reader.take(limit as u64 + 1).read_to_end(&mut out).await;
    out
}

fn query_error(status: u16, outcome: &'static str, exit: Option<i32>, detail: String) -> SyncError {
    let error = SyncError::new(status, outcome, detail);
    match exit {
        Some(exit) => error.with("exitCode", json!(exit)),
        None => error,
    }
}

fn refused(exit: Option<i32>, stderr: &[u8]) -> SyncError {
    let detail = serde_json::from_slice::<Value>(stderr)
        .ok()
        .and_then(|value| {
            value
                .get("detail")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "the evaluation failed".to_string());
    match exit {
        Some(2..=4) => query_error(400, "query-error", exit, detail),
        Some(23) => query_error(413, "resource-limit", exit, detail),
        Some(_) => query_error(500, "query-error", exit, detail),
        None => query_error(
            413,
            "resource-limit",
            None,
            "the evaluation exceeded its resource limit".to_string(),
        ),
    }
}

async fn evaluate(
    config: &QueryConfig,
    dir: &Path,
    mode: &str,
    argument: &str,
) -> Result<Vec<u8>, SyncError> {
    let seconds = config.timeout.as_secs().max(1);
    let mut child = tokio::process::Command::new(&config.evaluator)
        .arg(mode)
        .arg(dir)
        .arg(seconds.to_string())
        .arg(argument)
        .env_clear()
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| incomplete(format!("evaluator: {error}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| incomplete("no evaluator output"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| incomplete("no evaluator errors"))?;
    let limit = config.output_limit;
    let outcome = tokio::time::timeout(config.timeout, async {
        let errors = tokio::spawn(read_capped(stderr, STDERR_LIMIT));
        let out = read_capped(stdout, limit).await;
        if out.len() > limit {
            return Err(query_error(
                413,
                "resource-limit",
                Some(23),
                format!("output exceeds {limit} bytes"),
            ));
        }
        let status = child
            .wait()
            .await
            .map_err(|error| incomplete(error.to_string()))?;
        Ok((out, status.code(), errors.await.unwrap_or_default()))
    })
    .await;
    match outcome {
        Err(_) => Err(query_error(
            413,
            "resource-limit",
            None,
            format!("the evaluation exceeded {seconds} seconds"),
        )),
        Ok(Err(error)) => Err(error),
        Ok(Ok((out, Some(0), _))) => Ok(out),
        Ok(Ok((_, exit, errors))) => Err(refused(exit, &errors)),
    }
}

fn parameters(params: &[(String, String)]) -> Result<(String, String), SyncError> {
    let mut reference = None;
    let mut expr = None;
    for (name, value) in params {
        match name.as_str() {
            "ref" if reference.is_none() => reference = Some(value.clone()),
            "expr" if expr.is_none() => expr = Some(value.clone()),
            other => return Err(usage(format!("bad query parameter `{other}`"))),
        }
    }
    let expr = expr
        .filter(|expr| !expr.is_empty())
        .ok_or_else(|| usage("`expr` is required"))?;
    Ok((
        reference.unwrap_or_else(|| "branches/main".to_string()),
        expr,
    ))
}

pub async fn answer(
    app: &App,
    who: &Caller,
    project: &str,
    params: &[(String, String)],
) -> Result<Vec<u8>, SyncError> {
    let (reference, expr) = parameters(params)?;
    if parse_ref(&reference) != Some(RefKind::Branch) {
        return Err(ref_name_invalid(&reference));
    }
    let _slot = app.query_slots.take(&who.org).await?;
    let found = closure(app, who, project, &reference).await?;
    let dir = laid_down(found).await?;
    evaluate(&app.settings.query, &dir.0, "evaluate", &expr).await
}

async fn laid_down(found: Closure) -> Result<Scratch, SyncError> {
    let dir = scratch()?;
    let path = dir.0.clone();
    tokio::task::spawn_blocking(move || materialize(&path, found))
        .await
        .map_err(|error| incomplete(error.to_string()))??;
    Ok(dir)
}

/// The document `q` evaluates against, with the prompts and sentences of the
/// branch and, when `base` names a second branch, the intent diff from its head.
pub async fn view(
    app: &App,
    who: &Caller,
    project: &str,
    reference: &str,
    base: Option<&str>,
) -> Result<Value, SyncError> {
    let branch = |name: &str| parse_ref(name) == Some(RefKind::Branch);
    if let Some(name) = [Some(reference), base]
        .into_iter()
        .flatten()
        .find(|name| !branch(name))
    {
        return Err(ref_name_invalid(name));
    }
    let _slot = app.query_slots.take(&who.org).await?;
    let mut found = closure(app, who, project, reference).await?;
    let since = match base {
        None => NO_DIFF.to_string(),
        Some(base) => {
            let earlier = closure(app, who, project, base).await?;
            found.objects.extend(earlier.objects);
            found.promised.extend(earlier.promised);
            earlier.head.unwrap_or_else(|| BASE_ABSENT.to_string())
        }
    };
    let dir = laid_down(found).await?;
    let out = evaluate(&app.settings.query, &dir.0, "view", &since).await?;
    serde_json::from_slice(&out).map_err(|error| incomplete(error.to_string()))
}

fn restore(value: &mut Value, renamed: &Map<String, Value>) {
    match value {
        Value::String(text) => {
            if let Some(original) = renamed.get(text.as_str()).and_then(Value::as_str) {
                *text = original.to_string();
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| restore(item, renamed)),
        Value::Object(map) => map.values_mut().for_each(|item| restore(item, renamed)),
        _ => {}
    }
}

fn mark_promised(document: &mut Value, promised: &Map<String, Value>) {
    let Some(modules) = document.get_mut("modules").and_then(Value::as_array_mut) else {
        return;
    };
    for module in modules {
        if let Some(files) = module.get_mut("files").and_then(Value::as_array_mut) {
            for file in files {
                let Some(path) = file.as_str().map(str::to_string) else {
                    continue;
                };
                if let Some(hash) = promised.get(&path) {
                    *file = json!({"path": path, "promised": hash});
                }
            }
        }
        let sections = module.get_mut("sections").and_then(Value::as_array_mut);
        for section in sections.into_iter().flatten() {
            let files = section.get_mut("files").and_then(Value::as_array_mut);
            for file in files.into_iter().flatten() {
                let hash = file
                    .get("path")
                    .and_then(Value::as_str)
                    .and_then(|path| promised.get(path));
                if let Some(hash) = hash.cloned() {
                    file["promised"] = hash;
                }
            }
        }
    }
}

fn limit_resources(seconds: u64) {
    let apply = |resource, limit: u64| {
        let bounds = libc::rlimit {
            rlim_cur: limit,
            rlim_max: limit,
        };
        unsafe {
            libc::setrlimit(resource, &bounds);
        }
    };
    apply(libc::RLIMIT_AS, MEMORY_LIMIT);
    apply(libc::RLIMIT_CPU, seconds + 1);
}

fn failed(error: napl::error::CompilerError) -> (i32, String) {
    (napl::error::outcome_exit_code(error.code), error.detail)
}

/// A transition names the state it installed by the name the store gives it, and
/// not by the one the copy laid down here gives it, so the reasons of a pending
/// module are read under the stored name.
fn stored_reasons(
    dir: &Path,
    renamed: &Map<String, Value>,
    state: &mut Value,
) -> napl::error::Result<()> {
    let store = napl::disk::open(dir);
    let Some(head) = store.head()? else {
        return Ok(());
    };
    let stored = renamed.get(&head).and_then(Value::as_str).unwrap_or(&head);
    let states = napl::compile::head_states(&store, Some(stored))?;
    let installs = napl::compile::install_index(&store, Some(stored))?;
    let sources = napl::scrub::sources(dir)?;
    let target = napl::target::builtin_target(state["target"].as_str().unwrap_or_default())?;
    let rows = state["modules"].as_array_mut().into_iter().flatten();
    for row in rows.filter(|row| row["pending"] == true && row.get("kind").is_none()) {
        let module = row["module"].as_str().unwrap_or_default().to_string();
        let frontier = BTreeSet::from([module.clone()]);
        let verdict = napl::compile::verdict(
            &store, &sources, &target, &module, &states, &installs, &frontier, false,
        )?;
        let (reason, reasons, _) = verdict.json_fields(true);
        row["pendingReason"] = reason;
        row["pendingReasons"] = reasons;
    }
    Ok(())
}

fn document_of(dir: &Path) -> Result<(Value, Map<String, Value>), (i32, String)> {
    let map: Value = std::fs::read(dir.join(MAP_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or((4, "the evaluation map is unreadable".to_string()))?;
    let object = |key: &str| {
        map.get(key)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    let (renamed, promised) = (object("renamed"), object("promised"));
    let mut document =
        napl::document::build_document_for(dir, false, napl::records::Audience::Shared)
            .map_err(failed)?;
    stored_reasons(dir, &renamed, &mut document["state"]).map_err(failed)?;
    document["state"]["awaitingDirection"] =
        Value::Array(napl::verdicts::awaiting_on_spec(dir).map_err(failed)?);
    restore(&mut document, &renamed);
    mark_promised(&mut document, &promised);
    Ok((document, renamed))
}

fn intent_diff(dir: &Path, since: &str) -> Result<Value, (i32, String)> {
    let workspace = dir.to_string_lossy().into_owned();
    let base: Vec<String> = match since {
        BASE_ABSENT => vec!["--base-absent".to_string()],
        hash => vec!["--base".to_string(), hash.to_string()],
    };
    let mut argv = vec!["ci".to_string(), "intent-diff".to_string()];
    argv.extend(base);
    argv.extend(["--workspace".to_string(), workspace]);
    let result = napl::cli::run_cli(dir, &argv);
    if result.exit_code != 0 {
        return Err((result.exit_code, "the intent diff failed".to_string()));
    }
    serde_json::from_slice(&result.stdout).map_err(|error| (20, error.to_string()))
}

fn awaited_sentences(dir: &Path, document: &Value, shown: bool) -> Map<String, Value> {
    let awaited: BTreeSet<&str> = document["state"]["awaitingDirection"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|verdict| verdict["sentence"].as_str())
        .collect();
    if !shown || awaited.is_empty() {
        return Map::new();
    }
    let modules: BTreeSet<String> = awaited
        .iter()
        .filter_map(|reference| reference.split_once('#'))
        .map(|(module, _)| module.to_string())
        .collect();
    napl::verdicts::sentences(dir, Some(&modules))
        .unwrap_or_default()
        .into_iter()
        .filter(|judged| awaited.contains(judged.sentence.as_str()))
        .map(|judged| (judged.sentence, Value::String(judged.text)))
        .collect()
}

fn view_of(dir: &Path, since: &str) -> Result<Vec<u8>, (i32, String)> {
    let (mut document, renamed) = document_of(dir)?;
    if let Some(members) = document.as_object_mut() {
        members.remove("history");
    }
    let shown = since == NO_DIFF;
    let mut prompts = Map::new();
    for module in document["modules"].as_array().into_iter().flatten() {
        let (Some(name), Some(path)) = (module["name"].as_str(), module["promptPath"].as_str())
        else {
            continue;
        };
        if shown && safe_relative(path) {
            let text = std::fs::read_to_string(dir.join(path)).map_err(|e| (20, e.to_string()))?;
            prompts.insert(name.to_string(), Value::String(text));
        }
    }
    let sentences = awaited_sentences(dir, &document, shown);
    let diff = match since {
        NO_DIFF => Value::Null,
        since => {
            let mut diff = intent_diff(dir, since)?;
            restore(&mut diff, &renamed);
            diff
        }
    };
    let view = json!({
        "document": document,
        "prompts": prompts,
        "sentences": sentences,
        "diff": diff,
    });
    Ok(napl::canon::canonical_bytes(&view))
}

pub fn run_viewer(args: &[String]) -> i32 {
    use std::io::Write as _;

    let [dir, seconds, since] = args else {
        return 2;
    };
    limit_resources(seconds.parse().unwrap_or(DEFAULT_TIMEOUT.as_secs()));
    match view_of(&PathBuf::from(dir), since) {
        Ok(bytes) => match std::io::stdout().write_all(&bytes) {
            Ok(()) => 0,
            Err(_) => 20,
        },
        Err((code, detail)) => {
            eprintln!("{}", json!({ "detail": detail }));
            code
        }
    }
}

pub fn run_evaluator(args: &[String]) -> i32 {
    use std::io::Write as _;

    let [dir, seconds, expr] = args else {
        return 2;
    };
    let dir = PathBuf::from(dir);
    limit_resources(seconds.parse().unwrap_or(DEFAULT_TIMEOUT.as_secs()));
    let input = dir.join(DOCUMENT_FILE);
    let prepared = document_of(&dir).and_then(|(document, _)| {
        std::fs::write(&input, napl::canon::canonical_bytes(&document))
            .map_err(|e| (20, e.to_string()))
    });
    if let Err((code, detail)) = prepared {
        eprintln!("{}", json!({ "detail": detail }));
        return code;
    }
    let argv = [
        "q".to_string(),
        "--".to_string(),
        expr.clone(),
        input.to_string_lossy().into_owned(),
    ];
    let result = napl::cli::run_cli(&dir, &argv);
    let written = std::io::stdout().write_all(&result.stdout);
    match written {
        Ok(()) => result.exit_code,
        Err(_) => 20,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_from_the_store_never_leaves_the_scratch_directory() {
        for bad in [
            "",
            "../x",
            "/etc/passwd",
            "a/../b",
            "a/.napl/x",
            ".hidden",
            "a\\b",
        ] {
            assert!(!safe_relative(bad), "{bad}");
        }
        assert!(safe_relative("crates/base/src/api.rs"));
    }

    #[test]
    fn a_record_claiming_a_file_outside_the_workspace_is_rejected() {
        let record = |file: &str| {
            format!("module: \"m\"\ntarget: \"rust\"\nstale: false\nentries:\n  - promptLines: [1, 1]\n    file: \"{file}\"\n    lines: [1, 1]\n")
        };
        assert!(claims_stay_inside(record("crates/m/src/a.rs").as_bytes()));
        for bad in ["/etc/passwd", "../../secrets", "crates/../../x"] {
            assert!(!claims_stay_inside(record(bad).as_bytes()), "{bad}");
        }
    }

    #[test]
    fn a_recorded_prompt_path_beats_the_module_name_and_a_moved_or_unsafe_one_is_ignored() {
        let state = |path: &str| json!({ "module": "m", "promptPath": path });
        let landed = "docs/intro.napl".to_string();
        let choose = |state: &Value, root: Option<&str>| recorded_path(state, Some(&landed), root);
        assert_eq!(
            choose(&state("spec/other.napl"), Some("crates/m")).as_deref(),
            Some("spec/other.napl")
        );
        assert_eq!(
            choose(&json!({"module": "m"}), None).as_deref(),
            Some("docs/intro.napl")
        );
        assert_eq!(choose(&json!({"module": "m"}), Some("crates/m")), None);
        assert_eq!(
            choose(&state("../../x.napl"), None).as_deref(),
            Some("docs/intro.napl")
        );
    }

    #[test]
    fn i14_query_parameter_fixtures_are_read_or_refused_with_their_outcome() {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/contracts/I-14");
        let mut counted = (0, 0);
        for entry in std::fs::read_dir(dir).expect("the fixtures are readable") {
            let path = entry.expect("an entry").path();
            let name = path
                .file_name()
                .expect("a name")
                .to_string_lossy()
                .into_owned();
            let valid = name.starts_with("valid-");
            assert!(valid || name.starts_with("invalid-"), "{name}");
            counted = (
                counted.0 + usize::from(valid),
                counted.1 + usize::from(!valid),
            );
            let fixture: Value =
                serde_json::from_str(&std::fs::read_to_string(path).expect("readable"))
                    .expect("JSON");
            let params: Vec<(String, String)> =
                serde_json::from_value(fixture["params"].clone()).expect("pairs");
            let read = parameters(&params).and_then(|(reference, _)| match parse_ref(&reference) {
                Some(RefKind::Branch) => Ok(()),
                _ => Err(ref_name_invalid(&reference)),
            });
            match read {
                Ok(()) => assert!(valid, "{name} was accepted"),
                Err(error) => {
                    assert!(!valid, "{name} was refused: {}", error.detail);
                    assert_eq!(Some(error.outcome), fixture["outcome"].as_str(), "{name}");
                }
            }
        }
        assert!(counted.0 >= 5 && counted.1 >= 5, "{counted:?}");
    }

    #[test]
    fn a_prompt_file_takes_the_crate_name_when_the_module_is_its_underscored_form() {
        assert_eq!(
            prompt_file("crates/napl-store", "napl_store"),
            "crates/napl-store/napl-store.napl"
        );
        assert_eq!(
            prompt_file("crates/base", "other"),
            "crates/base/other.napl"
        );
        assert_eq!(prompt_file("", "m"), "m.napl");
    }
}
