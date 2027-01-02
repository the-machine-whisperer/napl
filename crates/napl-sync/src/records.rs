use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use napl::verdicts::{ANSWER_DIR, VERDICT_DIR};
use napl_store::store_hash::{envelope_bytes, object_name, ObjectKind};
use napl_store::store_io::publish_object;
use serde_json::Value;

use crate::closure::{local_loader, Load};
use crate::objects::{is_hash, parse, Object};
use crate::outcome::{integrity, io_error, Result};
use crate::proposals::{prompts_of, record_files, Plan, PROVENANCE_DIR, REF_DIR};
use crate::remote::Remote;
use crate::workspace::{write_atomic, Workspace};

pub type Records = BTreeMap<String, Vec<String>>;

const POLICY: &str = "policy";
const ABSENT: &str = "absent";
const MAX_FILES: usize = 25_000;
const MAX_BYTES: usize = 3 * 1024 * 1024;
const PULLED: [&str; 3] = [PROVENANCE_DIR, VERDICT_DIR, ANSWER_DIR];

#[derive(Debug, Default)]
pub struct Held {
    pub files: Records,
    pub known: BTreeSet<String>,
    pub objects: Vec<Object>,
}

struct Reader<'a, 'b> {
    load: &'a mut Load<'b>,
    found: BTreeMap<String, Object>,
}

impl Reader<'_, '_> {
    fn take(&mut self, name: &str, kinds: &[ObjectKind]) -> Result<Option<Object>> {
        if let Some(object) = self.found.get(name) {
            return Ok(kinds.contains(&object.kind).then(|| object.clone()));
        }
        let Some(bytes) = (self.load)(name)? else {
            return Ok(None);
        };
        let object = parse(name, bytes)?;
        if !kinds.contains(&object.kind) {
            return Ok(None);
        }
        self.found.insert(name.to_string(), object.clone());
        Ok(Some(object))
    }

    fn proposal(&mut self, name: &str) -> Result<Option<Object>> {
        let Some(object) = self.take(name, &[ObjectKind::Proposal])? else {
            return Ok(None);
        };
        for prompt in prompts_of(&object)? {
            self.take(&prompt, &[ObjectKind::Blob])?;
        }
        Ok(Some(object))
    }
}

fn listed(value: &Value, key: &str) -> Vec<String> {
    value[key]
        .as_array()
        .into_iter()
        .flatten()
        .chain(
            [&value["decision"]]
                .into_iter()
                .filter(|_| key == "decisions"),
        )
        .filter_map(Value::as_str)
        .filter(|name| is_hash(name))
        .map(str::to_string)
        .collect()
}

fn provenance(reader: &mut Reader<'_, '_>, store: &Path, held: &mut Held) -> Result<()> {
    for (transition, names) in record_files(&store.join(PROVENANCE_DIR)) {
        if !is_hash(&transition) {
            continue;
        }
        let path = format!("{PROVENANCE_DIR}/{transition}");
        held.known.insert(path.clone());
        let mut kept = Vec::new();
        for name in names {
            let Some(record) = reader.take(&name, &[ObjectKind::Provenance])? else {
                continue;
            };
            let value = record.value()?;
            for decision in listed(&value, "decisions") {
                reader.take(&decision, &[ObjectKind::Decision])?;
            }
            for proposal in listed(&value, "proposals") {
                reader.proposal(&proposal)?;
            }
            kept.push(name);
        }
        if !kept.is_empty() {
            held.files.insert(path, kept);
        }
    }
    Ok(())
}

fn proposals(
    reader: &mut Reader<'_, '_>,
    store: &Path,
    plan: &Plan,
    held: &mut Held,
) -> Result<()> {
    for (id, names) in record_files(&store.join(REF_DIR)) {
        let path = format!("{REF_DIR}/{id}");
        held.known.insert(path.clone());
        let Some(approved) = plan.pending.iter().find(|proposal| proposal.id == id) else {
            continue;
        };
        reader.proposal(&approved.object.name)?;
        let mut kept = vec![approved.object.name.clone()];
        for name in names {
            let Some(decision) = reader.take(&name, &[ObjectKind::Decision])? else {
                continue;
            };
            if decision.value()?["subject"]["id"] == approved.object.name.as_str() {
                kept.push(name);
            }
        }
        held.files.insert(path, kept);
    }
    Ok(())
}

fn hex(text: &str, length: usize) -> bool {
    text.len() == length
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn verdict_key(name: &str) -> bool {
    hex(name, 32)
}

fn question_id(name: &str) -> bool {
    name.strip_prefix("q-").is_some_and(|id| hex(id, 16))
}

fn files_named(dir: &Path, named: fn(&str) -> bool) -> Vec<(String, Vec<String>)> {
    record_files(dir)
        .into_iter()
        .filter(|(name, _)| named(name))
        .collect()
}

fn verdicts(reader: &mut Reader<'_, '_>, workspace: &Workspace, held: &mut Held) -> Result<()> {
    let files = files_named(&workspace.store().join(VERDICT_DIR), verdict_key);
    if files.is_empty() {
        return Ok(());
    }
    let Ok(standing) = napl::verdicts::standing(&workspace.root) else {
        return Ok(());
    };
    let standing: BTreeSet<String> = standing.into_iter().map(|one| one.object).collect();
    for (key, names) in files {
        let path = format!("{VERDICT_DIR}/{key}");
        held.known.insert(path.clone());
        let mut kept = Vec::new();
        let mut latest = None;
        for name in names {
            let kinds = [ObjectKind::Verdict, ObjectKind::Decision];
            let Some(object) = reader.take(&name, &kinds)? else {
                continue;
            };
            if object.kind == ObjectKind::Verdict {
                latest = Some(name.clone());
            }
            kept.push(name);
        }
        if latest.is_some_and(|latest| standing.contains(&latest)) {
            held.files.insert(path, kept);
        }
    }
    Ok(())
}

fn questions(reader: &mut Reader<'_, '_>, store: &Path, held: &mut Held) -> Result<()> {
    for (id, names) in files_named(&store.join(ANSWER_DIR), question_id) {
        let path = format!("{ANSWER_DIR}/{id}");
        held.known.insert(path.clone());
        let mut kept = Vec::new();
        for name in names {
            if reader.take(&name, &[ObjectKind::Decision])?.is_some() {
                kept.push(name);
            }
        }
        if !kept.is_empty() {
            held.files.insert(path, kept);
        }
    }
    Ok(())
}

fn words(path: &Path) -> Result<Option<Vec<String>>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(
            text.split_whitespace()
                .filter(|word| *word == ABSENT || is_hash(word))
                .map(str::to_string)
                .collect(),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(path, &error)),
    }
}

/// The policy slot holds the policy file as it stands, which is what `napl q`
/// judges proposals by, then the decisions of the store's policy record.
fn policy(reader: &mut Reader<'_, '_>, workspace: &Workspace, held: &mut Held) -> Result<()> {
    let file = workspace.root.join(napl::review::POLICY_FILE);
    let working = match fs::read(&file) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(io_error(&file, &error)),
    };
    let recorded = words(&workspace.store().join(POLICY))?;
    if working.is_none() && recorded.is_none() {
        return Ok(());
    }
    held.known.insert(POLICY.to_string());
    let governing = match working {
        Some(bytes) => {
            let name = object_name(ObjectKind::Blob, &bytes);
            let envelope = envelope_bytes(ObjectKind::Blob, &bytes);
            reader.found.insert(name.clone(), parse(&name, envelope)?);
            name
        }
        None => ABSENT.to_string(),
    };
    let mut kept = vec![governing];
    for name in recorded.into_iter().flatten().skip(1) {
        if reader.take(&name, &[ObjectKind::Decision])?.is_some() {
            kept.push(name);
        }
    }
    held.files.insert(POLICY.to_string(), kept);
    Ok(())
}

pub(crate) fn rank(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Blob => 0,
        ObjectKind::Decision => 1,
        ObjectKind::Proposal => 2,
        ObjectKind::Provenance => 3,
        _ => 4,
    }
}

pub fn local(workspace: &Workspace, plan: &Plan, load: &mut Load<'_>) -> Result<Held> {
    let store = workspace.store();
    let mut held = Held::default();
    let mut reader = Reader {
        load,
        found: BTreeMap::new(),
    };
    provenance(&mut reader, &store, &mut held)?;
    proposals(&mut reader, &store, plan, &mut held)?;
    verdicts(&mut reader, workspace, &mut held)?;
    questions(&mut reader, &store, &mut held)?;
    policy(&mut reader, workspace, &mut held)?;
    let mut objects: Vec<Object> = reader.found.into_values().collect();
    objects.sort_by_key(|object| rank(object.kind));
    held.objects = objects;
    Ok(held)
}

fn area(path: &str) -> &str {
    path.split_once('/').map_or(path, |(area, _)| area)
}

fn union(ours: &[String], theirs: &[String]) -> Vec<String> {
    let all: BTreeSet<&String> = ours.iter().chain(theirs).collect();
    all.into_iter().cloned().collect()
}

fn after(theirs: &[String], ours: &[String]) -> Vec<String> {
    theirs
        .iter()
        .filter(|name| !ours.contains(name))
        .chain(ours)
        .cloned()
        .collect()
}

pub fn merged(held: &Held, hosted: &Records) -> Records {
    let mut out = held.files.clone();
    for (path, theirs) in hosted {
        match area(path) {
            PROVENANCE_DIR | ANSWER_DIR => {
                let ours = out.entry(path.clone()).or_default();
                *ours = union(ours, theirs);
            }
            VERDICT_DIR => match out.get_mut(path) {
                Some(ours) => *ours = after(theirs, ours),
                None if !held.known.contains(path) => {
                    out.insert(path.clone(), theirs.clone());
                }
                None => {}
            },
            _ => {}
        }
    }
    out
}

/// Whether the records fit one compare-and-swap body. Past it, a push still
/// moves the branch and leaves the hosted records as they were.
pub fn mirrorable(records: &Records) -> bool {
    records.len() <= MAX_FILES
        && records
            .iter()
            .map(|(path, names)| path.len() + 67 * names.len() + 8)
            .sum::<usize>()
            <= MAX_BYTES
}

fn pullable(path: &str) -> bool {
    path.split_once('/').is_some_and(|(area, leaf)| {
        PULLED.contains(&area)
            && !leaf.is_empty()
            && leaf.len() <= 128
            && !leaf.starts_with('.')
            && leaf
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    })
}

pub(crate) fn edges_of(object: &Object) -> Result<Vec<String>> {
    Ok(match object.kind {
        ObjectKind::Provenance => {
            let value = object.value()?;
            let mut names = listed(&value, "decisions");
            names.extend(listed(&value, "proposals"));
            names
        }
        ObjectKind::Proposal => prompts_of(object)?,
        _ => Vec::new(),
    })
}

pub fn download(remote: &Remote<'_>, store: &Path, hosted: &Records) -> Result<Vec<Object>> {
    let mut queue: Vec<String> = hosted
        .iter()
        .filter(|(path, _)| pullable(path))
        .flat_map(|(_, names)| names.clone())
        .filter(|name| is_hash(name))
        .collect();
    let mut seen = BTreeSet::new();
    let mut local = local_loader(store);
    let mut arrived = Vec::new();
    while let Some(name) = queue.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let object = match local(&name)? {
            Some(bytes) => parse(&name, bytes)?,
            None => {
                let Some(bytes) = remote.fetch(&name)? else {
                    continue;
                };
                let object = parse(&name, bytes)?;
                arrived.push(object.clone());
                object
            }
        };
        queue.extend(edges_of(&object)?);
    }
    Ok(arrived)
}

pub fn receive(store: &Path, hosted: &Records, arrived: &[Object]) -> Result<usize> {
    for object in arrived {
        let token = format!("sync-{}-{}", std::process::id(), object.name);
        publish_object(store, object.kind, object.payload(), &token)
            .map_err(|error| integrity(error.to_string()))?;
    }
    let mut local = local_loader(store);
    for (path, theirs) in hosted.iter().filter(|(path, _)| pullable(path)) {
        let mut present = Vec::new();
        for name in theirs {
            if local(name)?.is_some() {
                present.push(name.clone());
            }
        }
        let file = store.join(path);
        let ours = words(&file)?.unwrap_or_default();
        let next = if area(path) == VERDICT_DIR {
            let unpushed: Vec<String> = ours
                .iter()
                .filter(|name| !present.contains(name))
                .cloned()
                .collect();
            present.into_iter().chain(unpushed).collect()
        } else {
            union(&ours, &present)
        };
        if next.is_empty() || next == ours {
            continue;
        }
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent).map_err(|error| io_error(parent, &error))?;
        }
        let lines: String = next.iter().map(|name| format!("{name}\n")).collect();
        write_atomic(&file, lines.as_bytes())?;
    }
    Ok(arrived.len())
}
