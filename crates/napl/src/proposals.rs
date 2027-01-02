use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use napl_store::hash::content_hash;
use napl_store::store_hash::{object_name, ObjectKind};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::amend::{
    holds, rebase_with, sentence_diff, targets, Overlap, Readings, Rebase, SentenceDiff,
};
use crate::canon::{canonical_bytes, hash_json, is_object_name};
use crate::claim_lines;
use crate::cli::{
    positionals_from, resolve_workspace, usage, CliResult, CommandSpec, FlagSpec, WORKSPACE_FLAG,
};
use crate::disk::{self, Store};
use crate::error::{error, error_with, OutcomeCode, Result};
use crate::event_store::indexer::WARNING_MILLIS;
use crate::event_store::links::{self, EventLookup, PromptEvent};
use crate::event_store::retention;
use crate::event_store::{checkouts, layout};
use crate::review::{judge, judged_approved, Judge};
use crate::store_view::{get_blob, get_json, get_object, ObjectSource};
use crate::workspace::{discover_sources_by, read_listed};

pub const REF_DIR: &str = "proposals";
pub const PROVENANCE_DIR: &str = "provenance";
pub const ADOPTED_DIR: &str = "adopted";
const LOCK: &str = "proposals";
const DRAFTS: &str = "proposals";
const STATUSES: &str = "proposal-status";
const LOCAL_DECISIONS: &str = "decisions";
pub const DRAFT_EXPIRED_GAP: &str = "draft-expired";
const UNREADABLE_MODULE: &str = "unknown";
const MAX_ID: usize = 128;
const HMAC_BLOCK: usize = 64;

pub const PROPOSED: &str = "proposed";
pub const APPROVED: &str = "approved-unrealized";
pub const LANDED: &str = "landed";
pub const REJECTED: &str = "rejected";
pub const SUPERSEDED: &str = "superseded";
pub const CONFLICT: &str = "conflict";

const PROPOSAL_FLAGS: &[FlagSpec] = &[WORKSPACE_FLAG];

pub fn commands() -> &'static [CommandSpec] {
    &[CommandSpec {
        name: "proposal",
        example: "napl proposal list",
        summary: "list, show, share or withdraw the amendments drafted for this workspace",
        usage: "napl proposal list | show <id> | share <id> | withdraw <id> [--workspace <path>]",
        flags: PROPOSAL_FLAGS,
        passthrough: false,
        run: run_proposal,
    }]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposalView {
    pub id: String,
    pub module: String,
    pub state: &'static str,
    pub summary: String,
    pub prompt_event_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Proposal {
    pub id: String,
    pub module: String,
    pub module_path: String,
    pub draft: Value,
    pub base: String,
    pub result: String,
    pub object: String,
    pub shared: bool,
    pub approved: bool,
    pub decisions: Vec<(String, Value)>,
    pub state: &'static str,
    pub reason: Option<String>,
    pub current: Option<String>,
    pub rebase: Rebase,
}

impl Proposal {
    pub fn is_open(&self) -> bool {
        matches!(self.state, PROPOSED | APPROVED | CONFLICT)
    }

    pub fn held_by(&self, text: &str) -> bool {
        holds(&self.base, &self.result, text)
    }

    pub fn diff(&self) -> SentenceDiff {
        match (&self.current, &self.rebase) {
            (Some(current), Rebase::Clean { text, .. }) if text != current => {
                sentence_diff(current, text)
            }
            _ => sentence_diff(&self.base, &self.result),
        }
    }

    pub fn overlaps(&self) -> &[Overlap] {
        match &self.rebase {
            Rebase::Conflict(overlaps) => overlaps,
            Rebase::Clean { .. } => &[],
        }
    }

    pub fn is_altered(&self) -> bool {
        matches!(self.rebase, Rebase::Clean { altered: true, .. })
    }

    pub fn summary(&self) -> String {
        self.draft["rationale"]
            .as_str()
            .unwrap_or("an amendment with no rationale")
            .to_string()
    }

    pub fn prompt_event_ids(&self) -> Vec<String> {
        self.draft["promptRefs"]
            .as_array()
            .map(|refs| {
                refs.iter()
                    .filter_map(|one| one["id"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn decision_names(&self) -> Vec<String> {
        self.decisions
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    }

    pub fn naming(&self) -> Value {
        json!({
            "id": self.id,
            "object": self.object,
            "module": self.module,
            "decisions": self.decision_names(),
            "promptRefs": self.draft["promptRefs"],
            "resultHash": content_hash(&self.result),
        })
    }
}

fn id_is_safe(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID
        && !id.starts_with('.')
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

fn unwritable(path: &Path, err: &std::io::Error) -> crate::error::CompilerError {
    error(
        OutcomeCode::IoError,
        format!("{} is not writable: {err}", path.display()),
    )
}

fn local_dir(workspace: &Path, name: &str) -> Result<PathBuf> {
    links::data_dir(workspace)
        .map(|dir| dir.join(name))
        .map_err(|err| {
            error(
                OutcomeCode::IoError,
                format!("the local data directory is unavailable: {err}"),
            )
        })
}

fn write_local(workspace: &Path, area: &str, name: &str, value: &Value) -> Result<()> {
    let dir = local_dir(workspace, area)?;
    layout::make_dirs(&dir).map_err(|err| unwritable(&dir, &err))?;
    let path = dir.join(format!("{name}.json"));
    layout::write_private_atomic(&path, &canonical_bytes(value))
        .map_err(|err| unwritable(&path, &err))
}

fn read_local(workspace: &Path, area: &str) -> BTreeMap<String, Value> {
    local_dir(workspace, area)
        .map(|dir| json_files(&dir))
        .unwrap_or_default()
}

fn json_files(dir: &Path) -> BTreeMap<String, Value> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return BTreeMap::new();
    };
    entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .filter_map(|path| {
            let name = path.file_stem()?.to_str()?.to_string();
            let value = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
            Some((name, value))
        })
        .collect()
}

pub fn waiting_in(data: &Path) -> Vec<String> {
    let statuses = json_files(&data.join(STATUSES));
    json_files(&data.join(DRAFTS))
        .into_iter()
        .filter(|(name, draft)| {
            draft["id"].as_str() == Some(name)
                && statuses.get(name).and_then(settled_state).is_none()
        })
        .map(|(name, _)| name)
        .collect()
}

pub fn adopt(from: &Path, into: &Path, days: u64) -> std::io::Result<()> {
    let waiting = waiting_in(from);
    let decisions = json_files(&from.join(LOCAL_DECISIONS));
    let moves = waiting
        .iter()
        .flat_map(|id| [(STATUSES, id), (DRAFTS, id)])
        .chain(decisions.keys().map(|name| (LOCAL_DECISIONS, name)));
    let mut noted = Vec::new();
    for (area, name) in moves {
        let file = format!("{name}.json");
        let source = from.join(area).join(&file);
        let target = into.join(area).join(&file);
        if !source.exists() || target.exists() {
            continue;
        }
        retention::keep_taken(into, name, retention::kept_days(from, name, days))?;
        noted.push((area, source, target));
    }
    if noted.is_empty() {
        return Ok(());
    }
    retention::sync_taken(into)?;
    for (area, source, target) in noted {
        layout::make_dirs(&into.join(area))?;
        std::fs::rename(&source, &target)?;
    }
    Ok(())
}

pub fn local_drafts(workspace: &Path) -> Vec<Value> {
    read_local(workspace, DRAFTS)
        .into_iter()
        .filter(|(name, draft)| draft["id"].as_str() == Some(name))
        .map(|(_, draft)| draft)
        .collect()
}

pub fn local_decisions(workspace: &Path) -> Vec<(String, Value)> {
    read_local(workspace, LOCAL_DECISIONS).into_iter().collect()
}

pub fn write_local_decision(workspace: &Path, decision: &Value) -> Result<String> {
    let name = object_name(ObjectKind::Decision, &canonical_bytes(decision));
    write_local(workspace, LOCAL_DECISIONS, &name, decision)?;
    Ok(name)
}

pub(crate) fn hmac_hex(key: &[u8; 32], text: &str) -> String {
    let mut pads = ([0x36u8; HMAC_BLOCK], [0x5cu8; HMAC_BLOCK]);
    for (at, byte) in key.iter().enumerate() {
        pads.0[at] ^= byte;
        pads.1[at] ^= byte;
    }
    let inner = Sha256::new()
        .chain_update(pads.0)
        .chain_update(text.as_bytes())
        .finalize();
    Sha256::new()
        .chain_update(pads.1)
        .chain_update(inner)
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn prompt_ref(key: &[u8; 32], event: &PromptEvent) -> Value {
    let mut reference = json!({
        "id": event.id,
        "hmac": hmac_hex(key, &event.prompt),
        "harness": event.harness,
        "session": hmac_hex(key, &event.session),
    });
    for (name, value) in [("turn", &event.turn), ("parent", &event.parent)] {
        if let Some(value) = value {
            reference[name] = json!(value);
        }
    }
    reference
}

fn prompt_refs(workspace: &Path, given: &Value) -> Vec<Value> {
    let ids: Vec<String> = given
        .as_array()
        .map(|refs| {
            refs.iter()
                .filter_map(|one| one["id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let known: BTreeMap<String, Value> = match (
        links::lookup(workspace, &ids),
        links::workspace_secret(workspace),
    ) {
        (Ok(EventLookup::Known(events)), Ok(key)) => events
            .iter()
            .map(|event| (event.id.clone(), prompt_ref(&key, event)))
            .collect(),
        _ => BTreeMap::new(),
    };
    ids.iter()
        .map(|id| known.get(id).cloned().unwrap_or_else(|| json!({"id": id})))
        .collect()
}

pub fn linked_prompts(workspace: &Path, proposal: &Proposal) -> Vec<PromptEvent> {
    match links::lookup(workspace, &proposal.prompt_event_ids()) {
        Ok(EventLookup::Known(events)) => events,
        _ => Vec::new(),
    }
}

pub fn save_draft(workspace: &Path, id: &str, proposal: &Value, base_text: &str) -> Result<()> {
    if !id_is_safe(id) {
        return Err(usage(&format!("{id:?} is not a proposal id")));
    }
    let store = disk::open(workspace);
    let mut draft = proposal.clone();
    draft["id"] = json!(id);
    draft["baseText"] = json!(base_text);
    draft["snapshot"] = store.head()?.map_or(Value::Null, Value::String);
    draft["promptRefs"] = Value::Array(prompt_refs(workspace, &proposal["promptRefs"]));
    draft["excerpts"] = judge(workspace)
        .map(|judge| judge.effective["excerpts"].clone())
        .unwrap_or_else(|_| json!("none"));
    crate::landing::anchor_claims(workspace, &mut draft);
    let reopened = read_local(workspace, STATUSES)
        .get(id)
        .is_some_and(|status| status["state"].as_str() != Some(REJECTED));
    if reopened {
        remove_status(workspace, id)?;
    }
    write_local(workspace, DRAFTS, id, &draft)?;
    if let Err(err) = checkouts::register(workspace) {
        let _ = writeln!(
            std::io::stderr(),
            "napl: this checkout is not registered, so its drafts stay here if it is removed: {err}"
        );
    }
    discard_restated(workspace, &store, &draft)
}

fn prompt_ids_of(draft: &Value) -> BTreeSet<&str> {
    draft["promptRefs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|one| one["id"].as_str())
        .collect()
}

fn same_request(old: &Value, module: &Value, ops: &Value, prompt_ids: &BTreeSet<&str>) -> bool {
    &old["module"] == module && &old["ops"] == ops && prompt_ids_of(old).is_subset(prompt_ids)
}

fn discard_restated(workspace: &Path, store: &Store, draft: &Value) -> Result<()> {
    let shared: BTreeSet<String> = record_files(&store.root.join(REF_DIR))
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let statuses = read_local(workspace, STATUSES);
    let ids = prompt_ids_of(draft);
    for old in local_drafts(workspace) {
        let Some(name) = old["id"].as_str() else {
            continue;
        };
        let kept = Some(name) == draft["id"].as_str()
            || Some(name) == draft["resolves"].as_str()
            || shared.contains(name)
            || statuses.get(name).and_then(settled_state).is_some()
            || old["base"] != draft["base"]
            || !same_request(&old, &draft["module"], &draft["ops"], &ids);
        if !kept {
            remove_local(workspace, DRAFTS, name)?;
            remove_status(workspace, name)?;
        }
    }
    Ok(())
}

pub fn restated_settled(
    workspace: &Path,
    module: &str,
    ops: &Value,
    prompt_ids: &[String],
) -> Option<String> {
    let ids: BTreeSet<&str> = prompt_ids.iter().map(String::as_str).collect();
    if ids.is_empty() {
        return None;
    }
    let module = json!(module);
    local_drafts(workspace)
        .iter()
        .filter(|old| same_request(old, &module, ops, &ids))
        .filter_map(|old| old["id"].as_str())
        .find(|id| find(workspace, id).is_ok_and(|found| matches!(found.state, APPROVED | LANDED)))
        .map(str::to_string)
}

fn modified_millis(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let since = modified.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(since.as_millis()).ok()
}

fn shared_ids(workspace: &Path) -> BTreeSet<String> {
    record_files(&disk::open(workspace).root.join(REF_DIR))
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

fn last_written(workspace: &Path) -> BTreeMap<(&'static str, String), u64> {
    let mut written: BTreeMap<(&str, String), u64> = BTreeMap::new();
    for area in [DRAFTS, STATUSES, LOCAL_DECISIONS] {
        let Ok(entries) = local_dir(workspace, area)
            .and_then(|dir| std::fs::read_dir(&dir).map_err(|err| unwritable(&dir, &err)))
        else {
            continue;
        };
        let group = if area == LOCAL_DECISIONS {
            area
        } else {
            DRAFTS
        };
        for path in entries.filter_map(|entry| entry.ok().map(|entry| entry.path())) {
            let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let Some(modified) = modified_millis(&path) else {
                continue;
            };
            let latest = written.entry((group, name.to_string())).or_default();
            *latest = (*latest).max(modified);
        }
    }
    written
}

fn module_of(draft: &Value) -> &str {
    draft["module"].as_str().unwrap_or(UNREADABLE_MODULE)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expiring {
    pub id: String,
    pub module: String,
    pub gone_at_millis: u64,
}

pub fn expiring(workspace: &Path, now_millis: u64) -> Vec<Expiring> {
    let written = last_written(workspace);
    let shared = shared_ids(workspace);
    let Ok(data) = links::data_dir(workspace) else {
        return Vec::new();
    };
    let waiting = waiting_in(&data);
    if waiting.is_empty() {
        return Vec::new();
    }
    let drafts = read_local(workspace, DRAFTS);
    let days = retention::days_at(workspace, &data);
    let warned = now_millis.saturating_add(WARNING_MILLIS);
    waiting
        .into_iter()
        .filter(|id| !shared.contains(id))
        .filter_map(|id| {
            let modified = *written.get(&(DRAFTS, id.clone()))?;
            let gone = |days| modified.saturating_add(retention::millis(days));
            if gone(days) > warned {
                return None;
            }
            let gone_at_millis = gone(retention::kept_days(&data, &id, days));
            (gone_at_millis <= warned).then(|| Expiring {
                module: drafts
                    .get(&id)
                    .map_or(UNREADABLE_MODULE, module_of)
                    .to_string(),
                id,
                gone_at_millis,
            })
        })
        .collect()
}

pub fn expire_drafts(workspace: &Path, now_millis: u64) -> usize {
    let written = last_written(workspace);
    if written.is_empty() {
        return 0;
    }
    let Ok(data) = links::data_dir(workspace) else {
        return 0;
    };
    let days = retention::days_at(workspace, &data);
    let cutoff = |days| now_millis.saturating_sub(retention::millis(days));
    let shared = shared_ids(workspace);
    let due: Vec<(&str, String, u64)> = written
        .into_iter()
        .filter_map(|((group, name), modified)| {
            let draft = group == DRAFTS;
            let floor = |days| {
                cutoff(if draft {
                    days
                } else {
                    retention::waiting_days(days)
                })
            };
            if modified >= floor(days) || (draft && shared.contains(&name)) {
                return None;
            }
            let kept = retention::kept_days(&data, &name, days);
            (modified < floor(kept)).then_some((group, name, kept))
        })
        .collect();
    let drafts = local_dir(workspace, DRAFTS).ok();
    let statuses = read_local(workspace, STATUSES);
    let held = read_local(workspace, DRAFTS);
    let gaps: Vec<(&str, String)> = due
        .iter()
        .filter(|(group, name, _)| {
            *group == DRAFTS
                && statuses.get(name).and_then(settled_state).is_none()
                && drafts
                    .as_ref()
                    .is_some_and(|dir| dir.join(format!("{name}.json")).exists())
        })
        .map(|(_, name, days)| {
            let module = held.get(name).map_or(UNREADABLE_MODULE, module_of);
            let detail = format!("proposal {name} of module {module} was never landed and its draft is removed after {days} days without a change");
            (DRAFT_EXPIRED_GAP, detail)
        })
        .collect();
    if links::record_gaps(workspace, &gaps).is_err() {
        return 0;
    }
    let mut removed = 0;
    for (group, name, _) in due {
        let areas: &[&str] = if group == DRAFTS {
            &[DRAFTS, STATUSES]
        } else {
            &[LOCAL_DECISIONS]
        };
        let gone = areas
            .iter()
            .filter(|area| remove_local(workspace, area, &name).is_ok())
            .count();
        if gone == areas.len() {
            retention::drop_taken(&data, &name);
            removed += 1;
        }
    }
    removed
}

fn remove_local(workspace: &Path, area: &str, name: &str) -> Result<()> {
    let path = local_dir(workspace, area)?.join(format!("{name}.json"));
    match std::fs::remove_file(&path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(unwritable(&path, &err)),
        _ => Ok(()),
    }
}

fn remove_status(workspace: &Path, id: &str) -> Result<()> {
    remove_local(workspace, STATUSES, id)
}

fn payload_of(draft: &Value, base: &str, result: &str) -> Value {
    let rationale = if draft["excerpts"].as_str() == Some("none") {
        Value::Null
    } else {
        draft["rationale"].clone()
    };
    let mut payload = json!({
        "v": 1,
        "id": draft["id"],
        "base": draft["snapshot"],
        "basePrompt": object_name(ObjectKind::Blob, base.as_bytes()),
        "resultPrompt": object_name(ObjectKind::Blob, result.as_bytes()),
        "module": draft["module"],
        "modulePath": draft["modulePath"],
        "ops": draft["ops"],
        "attribution": draft["attribution"],
        "disposition": draft["disposition"],
        "promptRefs": draft["promptRefs"],
        "rationale": rationale,
        "resolves": draft["resolves"],
    });
    for (member, value) in claim_lines::members(draft) {
        payload[member] = value;
    }
    payload
}

struct StoredRef {
    proposal: Option<String>,
    decisions: Vec<String>,
}

fn ref_path(store: &Store, id: &str) -> PathBuf {
    store.root.join(REF_DIR).join(id)
}

fn names_in(bytes: &[u8]) -> Vec<String> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    String::from_utf8_lossy(bytes)
        .split_whitespace()
        .filter(|word| is_object_name(word))
        .filter(|word| seen.insert((*word).to_string()))
        .map(str::to_string)
        .collect()
}

fn record_files(dir: &Path) -> Vec<(String, Vec<String>)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(String, Vec<String>)> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_str()?.to_string();
            let bytes = std::fs::read(entry.path()).ok()?;
            id_is_safe(&name).then(|| (name, names_in(&bytes)))
        })
        .collect();
    files.sort();
    files
}

fn stored_refs(store: &Store) -> BTreeMap<String, StoredRef> {
    record_files(&store.root.join(REF_DIR))
        .into_iter()
        .map(|(id, names)| {
            let mut entry = StoredRef {
                proposal: None,
                decisions: Vec::new(),
            };
            for name in names {
                match get_object(store, &name) {
                    Ok((ObjectKind::Proposal, _)) if entry.proposal.is_none() => {
                        entry.proposal = Some(name)
                    }
                    Ok((ObjectKind::Decision, _)) => entry.decisions.push(name),
                    _ => {}
                }
            }
            (id, entry)
        })
        .collect()
}

pub fn write_record(store: &Store, path: &Path, names: &[String]) -> Result<()> {
    let text: String = names.iter().map(|name| format!("{name}\n")).collect();
    napl_store::store_io::replace_file(&store.root, path, "record", text.as_bytes())
        .map_err(crate::maintenance::pack_store_error)
}

fn draft_from_store(store: &Store, id: &str, object: &str) -> Result<Value> {
    let mut draft = get_json(store, object, ObjectKind::Proposal)?;
    let text = |name: &Value| -> Result<String> {
        let bytes = get_blob(store, name.as_str().unwrap_or_default())?;
        String::from_utf8(bytes).map_err(|_| {
            error(
                OutcomeCode::StoreIntegrity,
                format!("proposal {id:?} names a prompt that is not UTF-8"),
            )
        })
    };
    let (base, result) = (text(&draft["basePrompt"])?, text(&draft["resultPrompt"])?);
    draft["snapshot"] = draft["base"].clone();
    draft["base"] = json!(content_hash(&base));
    draft["baseText"] = json!(base);
    draft["result"] = json!({"hash": content_hash(&result), "text": result});
    draft["excerpts"] = json!("rationale");
    let records = claim_lines::stored(store, &draft);
    if !records.is_empty() {
        draft["claimRecords"] = Value::Object(records);
    }
    Ok(draft)
}

#[derive(Default)]
struct Listing {
    readings: Readings,
    prompts: PromptTexts,
    declared: Option<BTreeMap<String, String>>,
}

type PromptTexts = BTreeMap<String, Result<Option<String>>>;

fn prompt_text(workspace: &Path, prompts: &mut PromptTexts, path: &str) -> Result<Option<String>> {
    prompts
        .entry(path.to_string())
        .or_insert_with(|| read_listed(&workspace.join(path)))
        .clone()
}

fn declared_paths(workspace: &Path, prompts: &mut PromptTexts) -> BTreeMap<String, String> {
    let sources = discover_sources_by(workspace, |path| prompt_text(workspace, prompts, path));
    let mut declared = BTreeMap::new();
    for source in sources.unwrap_or_default() {
        declared.entry(source.module).or_insert(source.path);
    }
    declared
}

fn module_text(
    workspace: &Path,
    listing: &mut Listing,
    module: &str,
    path: &str,
) -> (String, Option<String>) {
    let prompts = &mut listing.prompts;
    let direct = prompt_text(workspace, prompts, path)
        .ok()
        .flatten()
        .filter(|text| {
            crate::source::parse_source(path, text).map_or(true, |parsed| parsed.module == module)
        });
    if direct.is_some() {
        return (path.to_string(), direct);
    }
    listing
        .declared
        .get_or_insert_with(|| declared_paths(workspace, prompts))
        .get(module)
        .map_or((path.to_string(), None), |found| {
            let text = prompt_text(workspace, prompts, found).ok().flatten();
            (found.clone(), text)
        })
}

struct Known {
    draft: Value,
    object: String,
    shared: bool,
    decisions: Vec<(String, Value)>,
}

fn object_of(draft: &Value) -> Option<String> {
    let (base, result) = (
        draft["baseText"].as_str()?,
        draft["result"]["text"].as_str()?,
    );
    Some(crate::canon::json_hash(
        ObjectKind::Proposal,
        &payload_of(draft, base, result),
    ))
}

fn decisions_on(store: &Store, names: Vec<String>, object: &str) -> Result<Vec<(String, Value)>> {
    let mut decisions = Vec::with_capacity(names.len());
    for name in names {
        let decision = get_json(store, &name, ObjectKind::Decision)?;
        if decision["subject"]["id"].as_str() == Some(object) {
            decisions.push((name, decision));
        }
    }
    Ok(decisions)
}

fn known(workspace: &Path, store: &Store, module: Option<&str>) -> Result<BTreeMap<String, Known>> {
    let of_module =
        |draft: &Value| module.is_none_or(|name| draft["module"].as_str() == Some(name));
    let mut found: BTreeMap<String, Known> = BTreeMap::new();
    for draft in local_drafts(workspace)
        .into_iter()
        .filter(|draft| of_module(draft))
    {
        let (Some(id), Some(object)) =
            (draft["id"].as_str().map(str::to_string), object_of(&draft))
        else {
            continue;
        };
        found.insert(
            id,
            Known {
                draft,
                object,
                shared: false,
                decisions: Vec::new(),
            },
        );
    }
    for (id, entry) in stored_refs(store) {
        let Some(object) = entry.proposal else {
            continue;
        };
        let local = found
            .get(&id)
            .filter(|known| known.object == object)
            .map(|known| known.draft.clone());
        let draft = match local {
            Some(draft) => draft,
            None => draft_from_store(store, &id, &object)?,
        };
        if !of_module(&draft) {
            continue;
        }
        let decisions = decisions_on(store, entry.decisions, &object)?;
        found.insert(
            id,
            Known {
                draft,
                object,
                shared: true,
                decisions,
            },
        );
    }
    Ok(found)
}

fn settled_state(status: &Value) -> Option<&'static str> {
    [LANDED, REJECTED, SUPERSEDED]
        .into_iter()
        .find(|state| status["state"].as_str() == Some(state))
}

fn assemble(
    workspace: &Path,
    judge: &Judge,
    listing: &mut Listing,
    id: String,
    known: Known,
    status: Option<&Value>,
) -> Option<Proposal> {
    let module = known.draft["module"].as_str()?.to_string();
    let base = known.draft["baseText"].as_str()?.to_string();
    let result = known.draft["result"]["text"].as_str()?.to_string();
    let (module_path, current) = module_text(
        workspace,
        listing,
        &module,
        known.draft["modulePath"].as_str()?,
    );
    let settled = status
        .filter(|status| !known.shared && status["object"].as_str() == Some(known.object.as_str()))
        .and_then(|status| {
            Some((
                settled_state(status)?,
                status["reason"].as_str().map(str::to_string),
            ))
        });
    let rebased = match &current {
        Some(current) => rebase_with(&mut listing.readings, &module_path, &base, current, &result),
        None => Rebase::Conflict(vec![Overlap {
            level: "module",
            base: format!("module {module:?} has no prompt file in the workspace"),
            current: None,
            proposed: None,
        }]),
    };
    let refused = status
        .filter(|status| {
            !known.shared
                && status["object"].as_str() == Some(known.object.as_str())
                && status["state"].as_str() == Some(PROPOSED)
        })
        .and_then(|status| status["reason"].as_str().map(str::to_string));
    let altered = matches!(rebased, Rebase::Clean { altered: true, .. });
    let approved =
        !altered && judged_approved(judge, &known.decisions, &known.object, &known.draft);
    let (state, reason) = match (settled, &rebased) {
        (Some((state, reason)), _) => (state, reason),
        (None, Rebase::Conflict(_)) => (CONFLICT, None),
        (None, _) if approved => (APPROVED, None),
        (None, _) if altered => (
            PROPOSED,
            Some("the module changed text the approver saw".to_string()),
        ),
        (None, _) => (PROPOSED, refused),
    };
    Some(Proposal {
        approved: approved && !matches!(state, LANDED | REJECTED | SUPERSEDED),
        id,
        module,
        module_path,
        draft: known.draft,
        base,
        result,
        object: known.object,
        shared: known.shared,
        decisions: known.decisions,
        state,
        reason,
        current,
        rebase: rebased,
    })
}

fn judged(workspace: &Path, judge: &Judge, found: BTreeMap<String, Known>) -> Vec<Proposal> {
    let statuses = read_local(workspace, STATUSES);
    let mut listing = Listing::default();
    found
        .into_iter()
        .filter_map(|(id, known)| {
            let status = statuses.get(&id);
            assemble(workspace, judge, &mut listing, id, known, status)
        })
        .collect()
}

pub fn load_judged(workspace: &Path, judge: &Judge, module: Option<&str>) -> Result<Vec<Proposal>> {
    let found = known(workspace, &disk::open(workspace), module)?;
    Ok(judged(workspace, judge, found))
}

pub fn load(workspace: &Path, module: Option<&str>) -> Result<Vec<Proposal>> {
    let found = known(workspace, &disk::open(workspace), module)?;
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let judge = judge(workspace).map_err(|failure| {
        error(
            OutcomeCode::InvalidReceipt,
            format!(
                "the policy file is invalid, so no proposal can be judged approved: {}",
                failure.detail
            ),
        )
    })?;
    Ok(judged(workspace, &judge, found))
}

pub struct Pending {
    pub id: String,
    pub module: String,
    pub base: String,
    pub result: String,
    pub elsewhere: bool,
}

fn pending_of(id: &str, draft: &Value, elsewhere: bool) -> Option<Pending> {
    Some(Pending {
        id: id.to_string(),
        module: draft["module"].as_str()?.to_string(),
        base: draft["baseText"].as_str()?.to_string(),
        result: draft["result"]["text"].as_str()?.to_string(),
        elsewhere,
    })
}

pub fn pending_in(workspace: &Path, modules: &BTreeSet<&str>) -> Result<Vec<Pending>> {
    let Ok(judge) = judge(workspace) else {
        return load(workspace, None).map(|_| Vec::new());
    };
    let store = disk::open(workspace);
    let mut refs = stored_refs(&store);
    refs.retain(|_, entry| entry.proposal.is_some());
    let mut drafts = read_local(workspace, DRAFTS);
    drafts.retain(|id, draft| draft["id"].as_str() == Some(id));
    let statuses = read_local(workspace, STATUSES);
    let ids: BTreeSet<String> = drafts.keys().chain(refs.keys()).cloned().collect();
    let wanted = |draft: &Value| {
        draft["module"]
            .as_str()
            .is_some_and(|module| modules.contains(module))
    };
    let mut pending = Vec::new();
    let mut listing = Listing::default();
    for id in ids {
        let local = drafts.remove(&id);
        let Some((object, names)) = refs
            .remove(&id)
            .and_then(|entry| Some((entry.proposal?, entry.decisions)))
        else {
            let Some(draft) = local.filter(|draft| wanted(draft)) else {
                continue;
            };
            let settled = statuses.get(&id).is_some_and(|status| {
                settled_state(status).is_some()
                    && status["object"].as_str() == object_of(&draft).as_deref()
            });
            if !settled {
                pending.extend(pending_of(&id, &draft, false));
            }
            continue;
        };
        let here = local
            .as_ref()
            .and_then(|draft| draft["result"]["text"].as_str().map(str::to_string));
        let draft = match local {
            Some(draft) if object_of(&draft).as_ref() == Some(&object) => draft,
            _ => draft_from_store(&store, &id, &object)?,
        };
        if !wanted(&draft) {
            continue;
        }
        let elsewhere = here.as_deref() != draft["result"]["text"].as_str();
        let decisions = decisions_on(&store, names, &object)?;
        let one = pending_of(&id, &draft, elsewhere);
        let waits = decisions.is_empty() || {
            let known = Known {
                draft,
                object,
                shared: true,
                decisions,
            };
            assemble(workspace, &judge, &mut listing, id, known, None)
                .is_some_and(|proposal| [PROPOSED, CONFLICT].contains(&proposal.state))
        };
        pending.extend(one.filter(|_| waits));
    }
    Ok(pending)
}

pub fn find(workspace: &Path, id: &str) -> Result<Proposal> {
    load(workspace, None)?
        .into_iter()
        .find(|proposal| proposal.id == id)
        .ok_or_else(|| {
            error(
                OutcomeCode::ReferenceUnresolvable,
                format!("no proposal has the id {id:?}; napl proposal list names the ones this workspace knows"),
            )
        })
}

pub fn exists(workspace: &Path, id: &str) -> bool {
    known(workspace, &disk::open(workspace), None).is_ok_and(|known| known.contains_key(id))
}

pub fn list(workspace: &Path) -> Result<Vec<ProposalView>> {
    Ok(load(workspace, None)?
        .into_iter()
        .map(|proposal| ProposalView {
            summary: proposal.summary(),
            prompt_event_ids: proposal.prompt_event_ids(),
            id: proposal.id,
            module: proposal.module,
            state: proposal.state,
        })
        .collect())
}

fn under_lock<T>(store: &Store, act: impl FnOnce() -> Result<T>) -> Result<T> {
    let guard = disk::take_lock(store, LOCK)?;
    let done = act();
    disk::release_lock(guard)?;
    done
}

pub fn record(
    workspace: &Path,
    proposal: &Proposal,
    decision: Option<&Value>,
) -> Result<Option<String>> {
    let store = disk::init(workspace)?;
    let payload = payload_of(&proposal.draft, &proposal.base, &proposal.result);
    let (object, bytes) = hash_json(ObjectKind::Proposal, &payload);
    let publication = disk::hold_publication(&store)?;
    let name = under_lock(&store, || {
        for text in [&proposal.base, &proposal.result] {
            disk::publish(&store, ObjectKind::Blob, text.as_bytes(), &object)?;
        }
        for lines in claim_lines::published(&proposal.draft, &payload) {
            disk::publish(&store, ObjectKind::ClaimLines, &lines, &object)?;
        }
        if get_object(&store, &proposal.object).is_err() {
            disk::publish(&store, ObjectKind::Proposal, &bytes, &object)?;
        }
        let name = decision
            .map(|decision| {
                disk::publish(
                    &store,
                    ObjectKind::Decision,
                    &canonical_bytes(decision),
                    &object,
                )
            })
            .transpose()?;
        let prior = stored_refs(&store)
            .remove(&proposal.id)
            .filter(|entry| entry.proposal.as_deref() == Some(proposal.object.as_str()))
            .map(|entry| entry.decisions)
            .unwrap_or_default();
        let mut names = vec![proposal.object.clone()];
        names.extend(prior);
        names.extend(
            name.iter()
                .filter(|name| !names.contains(name))
                .cloned()
                .collect::<Vec<String>>(),
        );
        write_record(&store, &ref_path(&store, &proposal.id), &names)?;
        Ok(name)
    })?;
    drop(publication);
    crate::porcelain::repack_if_loose(&store)?;
    Ok(name)
}

pub fn settle(
    workspace: &Path,
    proposal: &Proposal,
    state: &str,
    reason: Option<&str>,
    extra: Value,
) -> Result<()> {
    let mut status = json!({"v": 1, "state": state, "object": proposal.object});
    if let Some(reason) = reason {
        status["reason"] = json!(reason);
    }
    if let (Some(into), Some(from)) = (status.as_object_mut(), extra.as_object()) {
        into.extend(from.clone());
    }
    write_local(workspace, STATUSES, &proposal.id, &status)?;
    if read_local(workspace, DRAFTS)
        .get(&proposal.id)
        .is_none_or(|draft| *draft != proposal.draft)
    {
        write_local(workspace, DRAFTS, &proposal.id, &proposal.draft)?;
    }
    drop_ref(workspace, &proposal.id)
}

pub fn landed_unclaimed(workspace: &Path, id: &str) -> Option<Value> {
    read_local(workspace, STATUSES)
        .get(id)?
        .get("unclaimed")
        .cloned()
}

fn drop_ref(workspace: &Path, id: &str) -> Result<()> {
    let store = disk::open(workspace);
    let path = ref_path(&store, id);
    if !path.exists() {
        return Ok(());
    }
    let _publication = disk::hold_publication(&store)?;
    under_lock(&store, || match std::fs::remove_file(&path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(unwritable(&path, &err)),
        _ => Ok(()),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    Unknown,
    Closed,
    Decided,
    Open,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Replaced {
    pub superseded: Vec<String>,
    pub overlapping: Vec<String>,
}

fn decided(proposal: &Proposal, local: &[(String, Value)]) -> bool {
    proposal.approved
        || !proposal.decisions.is_empty()
        || proposal.draft["revised"] == true
        || local
            .iter()
            .any(|(_, decision)| decision["subject"]["id"].as_str() == Some(&proposal.object))
}

pub fn standing(workspace: &Path, id: &str) -> Result<Standing> {
    let Some(proposal) = load(workspace, None)?
        .into_iter()
        .find(|proposal| proposal.id == id)
    else {
        return Ok(Standing::Unknown);
    };
    Ok(if !proposal.is_open() {
        Standing::Closed
    } else if decided(&proposal, &local_decisions(workspace)) {
        Standing::Decided
    } else {
        Standing::Open
    })
}

fn changes(proposal: &Proposal) -> BTreeSet<(String, String)> {
    targets(&proposal.base, &proposal.result, &proposal.draft["ops"])
}

pub fn replace_older(workspace: &Path, id: &str, named: &[String]) -> Result<Replaced> {
    let proposals = load(workspace, None)?;
    let mut replaced = Replaced::default();
    let Some(newer) = proposals
        .iter()
        .find(|proposal| proposal.id == id && !matches!(proposal.state, SUPERSEDED | REJECTED))
    else {
        return Ok(replaced);
    };
    let wanted = changes(newer);
    let local = local_decisions(workspace);
    for older in proposals
        .iter()
        .filter(|proposal| proposal.id != id && proposal.is_open())
    {
        let own = changes(older);
        let beside = older.module == newer.module;
        let covered = beside && !older.shared && !own.is_empty() && own.is_subset(&wanted);
        if (covered || named.contains(&older.id)) && !decided(older, &local) {
            settle(workspace, older, SUPERSEDED, Some(id), json!({}))?;
            replaced.superseded.push(older.id.clone());
        } else if beside && !own.is_disjoint(&wanted) {
            replaced.overlapping.push(older.id.clone());
        }
    }
    Ok(replaced)
}

fn take(from: &mut Vec<String>, taken: &[String]) {
    for one in taken {
        if let Some(at) = from.iter().position(|sentence| sentence == one) {
            from.remove(at);
        }
    }
}

pub fn approved_holding(
    workspace: &Path,
    module: &str,
    recorded: &str,
    text: &str,
) -> Result<Vec<String>> {
    let mut left = sentence_diff(recorded, text);
    if left.is_empty() {
        return Ok(Vec::new());
    }
    let mut holding = Vec::new();
    for proposal in load(workspace, Some(module))?
        .into_iter()
        .filter(|proposal| proposal.approved && proposal.held_by(text))
    {
        let own = sentence_diff(&proposal.base, &proposal.result);
        take(&mut left.added, &own.added);
        take(&mut left.removed, &own.removed);
        holding.push(proposal.id);
    }
    Ok(if left.is_empty() { holding } else { Vec::new() })
}

fn follow_in_file(workspace: &Path, proposal: &Proposal, text: &str) -> Result<()> {
    let holds_it = proposal.draft["fromWorkingTree"] == true
        && proposal.current.as_deref() == Some(proposal.result.as_str());
    if !holds_it || text == proposal.result {
        return Ok(());
    }
    let path = workspace.join(&proposal.module_path);
    let staging = path.with_extension("napl.sas-tmp");
    std::fs::write(&staging, text.as_bytes())
        .and_then(|()| std::fs::rename(&staging, &path))
        .map_err(|err| unwritable(&path, &err))
}

pub fn revise(
    workspace: &Path,
    proposal: &Proposal,
    changes: Value,
    base: &str,
) -> Result<Proposal> {
    let mut draft = proposal.draft.clone();
    if let (Some(into), Some(from)) = (draft.as_object_mut(), changes.as_object()) {
        into.extend(from.clone());
    }
    draft["revised"] = json!(true);
    if let Some(text) = changes["result"]["text"].as_str() {
        follow_in_file(workspace, proposal, text)?;
    }
    let store = disk::open(workspace);
    draft["base"] = json!(content_hash(base));
    draft["baseText"] = json!(base);
    draft["snapshot"] = store.head()?.map_or(Value::Null, Value::String);
    write_local(workspace, DRAFTS, &proposal.id, &draft)?;
    remove_status(workspace, &proposal.id)?;
    drop_ref(workspace, &proposal.id)?;
    find(workspace, &proposal.id)
}

pub fn write_provenance(store: &Store, transition: &str, provenance: &Value) -> Result<String> {
    let _publication = disk::hold_publication(store)?;
    let name = disk::publish(
        store,
        ObjectKind::Provenance,
        &canonical_bytes(provenance),
        transition,
    )?;
    under_lock(store, || {
        let path = store.root.join(PROVENANCE_DIR).join(transition);
        let mut names = std::fs::read(&path)
            .map(|bytes| names_in(&bytes))
            .unwrap_or_default();
        if !names.contains(&name) {
            names.push(name.clone());
            names.sort();
        }
        write_record(store, &path, &names)
    })?;
    Ok(name)
}

fn closure(
    source: &dyn ObjectSource,
    roots: Vec<String>,
    wanted: &dyn Fn(&str) -> bool,
    with_claim_lines: bool,
) -> BTreeSet<String> {
    let mut reached: BTreeSet<String> = BTreeSet::new();
    let mut queue = roots;
    while let Some(name) = queue.pop() {
        if !wanted(&name) || !reached.insert(name.clone()) {
            continue;
        }
        let Ok((kind, payload)) = get_object(source, &name) else {
            continue;
        };
        let value: Value = match kind {
            ObjectKind::Proposal | ObjectKind::Provenance => {
                serde_json::from_slice(&payload).unwrap_or(Value::Null)
            }
            _ => continue,
        };
        for key in ["basePrompt", "resultPrompt"] {
            queue.extend(value[key].as_str().map(str::to_string));
        }
        if with_claim_lines {
            queue.extend(
                value["claimLines"]
                    .as_object()
                    .into_iter()
                    .flat_map(Map::values)
                    .filter_map(|one| one.as_str().map(str::to_string)),
            );
        }
        for key in ["proposals", "decisions"] {
            let listed = value[key].as_array().cloned().unwrap_or_default();
            queue.extend(
                listed
                    .iter()
                    .filter_map(|one| one.as_str().map(str::to_string)),
            );
        }
    }
    reached
}

fn open_roots(store: &Store) -> Vec<String> {
    let mut roots: Vec<String> = record_files(&store.root.join(REF_DIR))
        .into_iter()
        .flat_map(|(_, names)| names)
        .collect();
    roots.extend(crate::review::policy_objects(store));
    roots.extend(crate::verdicts::roots(store));
    roots
}

pub fn provenance_files(store: &Store) -> Vec<String> {
    record_files(&store.root.join(PROVENANCE_DIR))
        .into_iter()
        .map(|(file, _)| format!("{}/{PROVENANCE_DIR}/{file}", disk::STORE_DIR))
        .collect()
}

pub fn recorded_objects(store: &Store) -> BTreeSet<String> {
    let mut roots = open_roots(store);
    roots.extend(
        record_files(&store.root.join(PROVENANCE_DIR))
            .into_iter()
            .flat_map(|(_, names)| names),
    );
    closure(store, roots, &|_| true, true)
}

pub fn loose_recorded_objects(store: &Store, loose: &BTreeSet<String>) -> BTreeSet<String> {
    let mut roots = open_roots(store);
    roots.extend(
        loose
            .iter()
            .filter(|name| matches!(get_object(store, name), Ok((ObjectKind::Provenance, _))))
            .cloned(),
    );
    closure(store, roots, &|name| loose.contains(name), true)
}

pub fn record_findings(store: &Store) -> Vec<Value> {
    let listed = [
        REF_DIR,
        PROVENANCE_DIR,
        crate::verdicts::VERDICT_DIR,
        crate::verdicts::ANSWER_DIR,
        ADOPTED_DIR,
    ]
    .into_iter()
    .flat_map(|dir| {
        record_files(&store.root.join(dir))
            .into_iter()
            .map(move |(file, names)| (format!("{dir}/{file}"), names))
    });
    let policy = (
        crate::review::POLICY_RECORD.to_string(),
        crate::review::policy_record_objects(store),
    );
    listed
        .chain([policy])
        .flat_map(|(file, names)| {
            closure(store, names, &|_| true, false)
                .into_iter()
                .filter(|name| !matches!(store.envelope(name), Ok(Some(_))))
                .map(|name| {
                    json!({"from": format!("{}/{file}", disk::STORE_DIR), "kind": "missing-object", "missing": name})
                })
                .collect::<Vec<Value>>()
        })
        .collect()
}

pub fn status_view(workspace: &Path) -> Option<(&'static str, Value)> {
    match load(workspace, None) {
        Ok(proposals) => {
            let open: Vec<Value> = proposals
                .iter()
                .filter(|proposal| proposal.is_open())
                .map(|proposal| {
                    json!({
                        "id": proposal.id,
                        "module": proposal.module,
                        "state": proposal.state,
                        "shared": proposal.shared,
                    })
                })
                .collect();
            (!open.is_empty()).then_some(("proposals", Value::Array(open)))
        }
        Err(err) => Some(("proposalsRefused", Value::String(err.detail))),
    }
}

pub fn pending_view(workspace: &Path) -> Result<Value> {
    let pending: Vec<Value> = load(workspace, None)?
        .iter()
        .filter(|proposal| proposal.is_open())
        .map(|proposal| {
            let mut entry = proposal.naming();
            entry["state"] = json!(proposal.state);
            entry["files"] = if proposal.shared {
                json!([format!("{}/{REF_DIR}/{}", disk::STORE_DIR, proposal.id)])
            } else {
                json!([])
            };
            if let Some(fields) = entry.as_object_mut() {
                fields.remove("promptRefs");
            }
            entry
        })
        .collect();
    Ok(json!(pending))
}

fn view_json(proposal: &Proposal) -> Value {
    json!({
        "id": proposal.id,
        "module": proposal.module,
        "state": proposal.state,
        "summary": proposal.summary(),
        "promptEventIds": proposal.prompt_event_ids(),
        "shared": proposal.shared,
        "reason": proposal.reason,
    })
}

fn detail_json(proposal: &Proposal) -> Value {
    let diff = proposal.diff();
    let mut body = view_json(proposal);
    body["v"] = json!(1);
    body["outcome"] = json!("success");
    body["object"] = json!(proposal.object);
    body["modulePath"] = json!(proposal.module_path);
    body["ops"] = proposal.draft["ops"].clone();
    body["attribution"] = proposal.draft["attribution"].clone();
    body["promptRefs"] = proposal.draft["promptRefs"].clone();
    body["resolves"] = proposal.draft["resolves"].clone();
    body["sentences"] = json!({"removed": diff.removed, "added": diff.added});
    body["conflicts"] = proposal.overlaps().iter().map(Overlap::to_json).collect();
    body["decisions"] = proposal
        .decisions
        .iter()
        .map(|(_, decision)| decision.clone())
        .collect();
    body
}

fn closed(proposal: &Proposal, verb: &str) -> crate::error::CompilerError {
    error_with(
        OutcomeCode::InvalidCandidate,
        format!(
            "proposal {:?} is {}, so there is nothing to {verb}",
            proposal.id, proposal.state
        ),
        json!({"id": proposal.id, "state": proposal.state}),
    )
}

fn share(workspace: &Path, proposal: &Proposal) -> Result<Value> {
    if !proposal.is_open() {
        return Err(closed(proposal, "share"));
    }
    record(workspace, proposal, None)?;
    Ok(json!({
        "v": 1,
        "outcome": "shared",
        "id": proposal.id,
        "state": proposal.state,
        "object": proposal.object,
        "files": [format!("{}/{REF_DIR}/{}", disk::STORE_DIR, proposal.id)],
    }))
}

fn withdraw(workspace: &Path, proposal: &Proposal) -> Result<Value> {
    if !proposal.is_open() {
        return Err(closed(proposal, "withdraw"));
    }
    settle(
        workspace,
        proposal,
        SUPERSEDED,
        Some("withdrawn"),
        json!({}),
    )?;
    let written = proposal.approved
        && proposal
            .current
            .as_deref()
            .is_some_and(|text| proposal.held_by(text));
    Ok(json!({
        "v": 1,
        "outcome": "withdrawn",
        "id": proposal.id,
        "state": SUPERSEDED,
        "proseInWorkingTree": written,
    }))
}

fn run_proposal(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let words = positionals_from(args, 1);
    let workspace = resolve_workspace(cwd, args)?;
    let body = match words
        .iter()
        .map(String::as_str)
        .collect::<Vec<&str>>()
        .as_slice()
    {
        ["list"] => {
            let proposals: Vec<Value> = load(&workspace, None)?.iter().map(view_json).collect();
            json!({"v": 1, "outcome": "success", "proposals": proposals})
        }
        ["show", id] => detail_json(&find(&workspace, id)?),
        ["share", id] => share(&workspace, &find(&workspace, id)?)?,
        ["withdraw", id] => withdraw(&workspace, &find(&workspace, id)?)?,
        _ => {
            return Err(usage(
                "napl proposal takes list, show <id>, share <id> or withdraw <id>",
            ))
        }
    };
    Ok(CliResult {
        stdout: canonical_bytes(&body),
        exit_code: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_reference_is_keyed_and_carries_no_prompt_text() {
        let mut key = [0u8; 32];
        key[..4].copy_from_slice(b"Jefe");
        assert_eq!(
            hmac_hex(&key, "what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        let event = PromptEvent {
            id: "e1".to_string(),
            harness: "claude-code".to_string(),
            session: "session-one".to_string(),
            turn: None,
            parent: None,
            prompt: "make shipping free".to_string(),
            at: "2026-01-01T00:00:00Z".to_string(),
            edited_paths: Vec::new(),
        };
        let reference = prompt_ref(&key, &event);
        assert_eq!(reference["id"], "e1");
        assert_eq!(reference["harness"], "claude-code");
        let text = reference.to_string();
        assert!(
            !text.contains("shipping") && !text.contains("session-one"),
            "{text}"
        );
        key[0] ^= 1;
        assert_ne!(prompt_ref(&key, &event)["hmac"], reference["hmac"]);
    }

    #[test]
    fn one_listing_reads_a_moved_prompt_and_walks_for_it_once() {
        let root =
            std::env::temp_dir().join(format!("napl-unit-{}-moved-prompt", std::process::id()));
        std::fs::create_dir_all(root.join("new")).unwrap();
        let text = "---\nmodule: m\ndeps: []\ntargets: [rust]\n---\n# M\n";
        std::fs::write(root.join("new/m.napl"), text).unwrap();
        let mut listing = Listing::default();
        let first = module_text(&root, &mut listing, "m", "old/m.napl");
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(first, ("new/m.napl".to_string(), Some(text.to_string())));
        assert_eq!(module_text(&root, &mut listing, "m", "old/m.napl"), first);
    }
}
