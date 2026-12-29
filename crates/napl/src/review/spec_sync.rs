use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read as _};
use std::path::Path;

use napl_store::hash::content_hash;
use napl_store::store_hash::ObjectKind;
use serde_json::{json, Value};

use super::adopt::{self, Accepted};
use super::decisions::{judged_approved, policy_decisions, policy_subject, Judge};
use super::policy::{failure_json, parse_held_policy, policy_read, refused_values, POLICY_FILE};
use super::queue::satisfied;
use super::spec_gate::{self, Finding};
use super::staged::{self, repository_prefix, Staged};
use super::{emit, refusal_body, FINDINGS_EXIT};
use crate::amend::sentence_diff;
use crate::canon::is_object_name;
use crate::cli::{flag, has_switch, resolve_workspace, CliResult};
use crate::disk::{self, Store};
use crate::error::{error, OutcomeCode, Result};
use crate::objects::{
    event_transition, read_module_state, snapshot_event, snapshot_states, walk_events,
};
use crate::porcelain::{causal_order, fsck_store};
use crate::proposals::{self, Proposal, APPROVED, PROVENANCE_DIR};
use crate::reconcile::claims_only;
use crate::source::parse_source;
use crate::store_view::{get_blob, get_json, has_object, ObjectSource as _};
use crate::workspace::is_source_path;

const NOT_EVALUATED: [&str; 2] = ["transition-undecided", "fsck-failed"];
const REMOVAL_KIND: &str = "module-removed";
const VALUE_REFUSED: &str = "policy-value-refused";
const SHOWN: usize = 5;
const TREE_MODE: &str = "40000";
const FILE_MODE: &str = "100";
const NOT_COMPARED: &str = "the base commit was not compared";
const HELD: &str = "the base commit already holds this file unrecorded, so it warns until it is recorded with napl add and napl commit, or a person accepts it with napl adopt";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Since {
    Absent,
    Snapshot(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BasePolicy {
    pub source: &'static str,
    pub bytes: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyInput {
    None,
    Both,
    Given(BasePolicy),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Governing {
    pub source: &'static str,
    pub effective: Value,
    pub hash: Option<String>,
    pub head_changed: bool,
    pub warnings: Vec<Value>,
}

impl Governing {
    pub fn read(&self) -> Value {
        let mut read = policy_read(
            self.source,
            self.hash.as_deref(),
            &self.effective,
            Some(self.head_changed),
        );
        if !self.warnings.is_empty() {
            read["warnings"] = json!(self.warnings);
        }
        read
    }
}

fn read_input(cwd: &Path, location: &str) -> Result<Vec<u8>> {
    let mut bytes: Vec<u8> = Vec::new();
    if location == "-" {
        std::io::stdin().read_to_end(&mut bytes).map_err(|err| {
            error(
                OutcomeCode::IoError,
                format!("the base policy on standard input is unreadable: {err}"),
            )
        })?;
    } else {
        bytes = std::fs::read(cwd.join(location)).map_err(|err| {
            error(
                OutcomeCode::IoError,
                format!("{location} is unreadable: {err}"),
            )
        })?;
    }
    Ok(bytes)
}

pub fn base_policy_input(cwd: &Path, args: &[String]) -> Result<PolicyInput> {
    let location = flag(args, "--base-policy")?;
    let absent = has_switch(args, "--base-policy-absent");
    Ok(match (location, absent) {
        (Some(_), true) => PolicyInput::Both,
        (Some(path), false) => PolicyInput::Given(BasePolicy {
            source: "base-commit",
            bytes: Some(read_input(cwd, &path)?),
        }),
        (None, true) => PolicyInput::Given(BasePolicy {
            source: "base-absent",
            bytes: None,
        }),
        (None, false) => PolicyInput::None,
    })
}

pub fn policy_input_refusal() -> CliResult {
    emit(
        &refusal_body(
            "policy-input-absent",
            "base-policy-input",
            "give exactly one of --base-policy <file|-> and --base-policy-absent",
            2,
        ),
        2,
    )
}

pub fn govern(workspace: &Path, base: &BasePolicy) -> std::result::Result<Governing, CliResult> {
    let text: &[u8] = base.bytes.as_deref().unwrap_or(br#"{"v":1}"#);
    let effective = parse_held_policy(text)
        .map_err(|failure| emit(&failure_json(&failure, base.source), failure.exit_code))?;
    let hash = base
        .bytes
        .as_deref()
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .map(content_hash);
    let head = std::fs::read(workspace.join(POLICY_FILE)).ok();
    Ok(Governing {
        source: base.source,
        effective,
        hash,
        head_changed: head.as_deref() != base.bytes.as_deref(),
        warnings: refused_warnings(text),
    })
}

fn refused_warnings(base: &[u8]) -> Vec<Value> {
    refused_values(base)
        .into_iter()
        .map(|(field, why)| {
            json!({
                "code": VALUE_REFUSED,
                "level": "warn",
                "path": POLICY_FILE,
                "field": field,
                "detail": format!(
                    "the base policy holds a value of {field} that napl refuses, read here as its default: {why}"
                ),
            })
        })
        .collect()
}

fn policy_findings(workspace: &Path, governing: &Governing) -> Vec<Value> {
    let head = std::fs::read(workspace.join(POLICY_FILE)).ok();
    let subject = policy_subject(head.as_deref());
    let undecided = governing.head_changed
        && !satisfied(
            &governing.effective,
            &policy_decisions(workspace),
            subject.kind,
            &subject.id,
        );
    if undecided {
        vec![json!({
            "code": "policy-changed-undecided",
            "level": "fail",
            "path": POLICY_FILE,
        })]
    } else {
        Vec::new()
    }
}

fn level_of(effective: &Value, state: &str) -> String {
    effective["ci"]["pendingProposals"][state]
        .as_str()
        .unwrap_or("fail")
        .to_string()
}

fn judge_of(effective: &Value) -> Judge {
    Judge {
        auto: effective["mode"].as_str() == Some("auto"),
        effective: effective.clone(),
    }
}

pub(super) fn shared_proposals(workspace: &Path, effective: &Value) -> Result<Vec<Proposal>> {
    Ok(
        proposals::load_judged(workspace, &judge_of(effective), None)?
            .into_iter()
            .filter(|proposal| proposal.shared)
            .collect(),
    )
}

fn pending_findings(workspace: &Path, effective: &Value) -> Result<Vec<Value>> {
    let (claims, shared): (Vec<Proposal>, Vec<Proposal>) = shared_proposals(workspace, effective)?
        .into_iter()
        .partition(claims_only);
    let approved = shared
        .iter()
        .filter(|proposal| proposal.state == APPROVED)
        .count();
    Ok([
        (
            "proposed",
            shared.len() - approved,
            level_of(effective, "proposed"),
        ),
        (
            "approvedUnrealized",
            approved,
            level_of(effective, "approvedUnrealized"),
        ),
        ("claims-only", claims.len(), "warn".to_string()),
    ]
    .into_iter()
    .filter(|(_, count, _)| *count > 0)
    .map(|(state, count, level)| {
        json!({
            "code": "pending-proposals",
            "state": state,
            "count": count,
            "level": level,
        })
    })
    .collect())
}

pub fn semantic_prompt(module: &str, text: &str) -> String {
    parse_source(&format!("{module}.napl"), text)
        .map(|parsed| parsed.normalized_body)
        .unwrap_or_else(|_| text.to_string())
}

pub fn sentences_in(text: &str) -> Vec<String> {
    sentence_diff("", text).added
}

pub fn prompt_at(store: &Store, state: &str) -> Result<Option<String>> {
    if state.is_empty() || !has_object(store, state) {
        return Ok(None);
    }
    let Some(prompt) = read_module_state(store, state)?.prompt else {
        return Ok(None);
    };
    Ok(Some(
        String::from_utf8_lossy(&get_blob(store, &prompt)?).into_owned(),
    ))
}

pub fn new_transitions(store: &Store, since: &Since) -> Result<Vec<(String, Value)>> {
    let Some(head) = store.head()? else {
        return Ok(Vec::new());
    };
    let seen: BTreeSet<String> = match since {
        Since::Absent => BTreeSet::new(),
        Since::Snapshot(base) => {
            if !has_object(store, base) {
                return Err(error(
                    OutcomeCode::ReferenceUnresolvable,
                    format!("the base snapshot {base} is not in this store; fetch the full history of the base branch"),
                ));
            }
            walk_events(store, &snapshot_event(store, base)?, None)?
                .into_iter()
                .collect()
        }
    };
    causal_order(store, &head)?
        .into_iter()
        .filter(|event| !seen.contains(event))
        .map(|event| {
            let id = event_transition(store, &event)?;
            let body = get_json(store, &id, ObjectKind::Transition)?;
            Ok((id, body))
        })
        .collect()
}

fn names_listed(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|one| one.as_str().map(str::to_string))
        .collect()
}

pub fn provenance_records(store: &Store, transition: &str) -> Vec<Value> {
    let path = store.root.join(PROVENANCE_DIR).join(transition);
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&bytes)
        .split_whitespace()
        .filter(|name| is_object_name(name))
        .filter_map(|name| get_json(store, name, ObjectKind::Provenance).ok())
        .filter(|record| record["transition"].as_str() == Some(transition))
        .collect()
}

fn proposal_draft(store: &Store, object: &str) -> Option<Value> {
    let mut draft = get_json(store, object, ObjectKind::Proposal).ok()?;
    let text = |name: &Value| -> Option<String> {
        String::from_utf8(get_blob(store, name.as_str()?).ok()?).ok()
    };
    let (base, result) = (text(&draft["basePrompt"])?, text(&draft["resultPrompt"])?);
    draft["baseText"] = json!(base);
    draft["result"] = json!({"text": result});
    Some(draft)
}

#[derive(Debug, Default)]
pub(super) struct Approved {
    written: BTreeSet<String>,
    removed: BTreeSet<String>,
}

pub(super) fn approved_changes(
    store: &Store,
    effective: &Value,
    transitions: &[(String, Value)],
) -> BTreeMap<String, Approved> {
    let judge = judge_of(effective);
    let mut approved: BTreeMap<String, Approved> = BTreeMap::new();
    for (id, _) in transitions {
        for record in provenance_records(store, id) {
            let decisions: Vec<(String, Value)> = names_listed(&record["decisions"])
                .into_iter()
                .filter_map(|name| {
                    let decision = get_json(store, &name, ObjectKind::Decision).ok()?;
                    Some((name, decision))
                })
                .collect();
            for object in names_listed(&record["proposals"]) {
                let Some(draft) = proposal_draft(store, &object) else {
                    continue;
                };
                if !judged_approved(&judge, &decisions, &object, &draft) {
                    continue;
                }
                let module = draft["module"].as_str().unwrap_or_default().to_string();
                let base = semantic_prompt(&module, draft["baseText"].as_str().unwrap_or_default());
                let result = semantic_prompt(
                    &module,
                    draft["result"]["text"].as_str().unwrap_or_default(),
                );
                let entry = approved.entry(module).or_default();
                entry.written.extend(sentences_in(&result));
                entry.removed.extend(sentence_diff(&base, &result).removed);
            }
        }
    }
    approved
}

type Prompts = BTreeMap<String, BTreeSet<String>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleChange {
    pub module: String,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub gone: bool,
}

fn prompts_at(store: &Store, snapshot: Option<&str>) -> Result<Prompts> {
    let mut found = Prompts::new();
    let Some(snapshot) = snapshot else {
        return Ok(found);
    };
    for ((_, module), state) in snapshot_states(store, snapshot)? {
        if let Some(text) = prompt_at(store, &state)? {
            let text = semantic_prompt(&module, &text);
            found.entry(module).or_default().insert(text);
        }
    }
    Ok(found)
}

fn union_of<'a>(texts: impl Iterator<Item = &'a String>) -> Vec<String> {
    let mut have: BTreeMap<String, usize> = BTreeMap::new();
    let mut union = Vec::new();
    for text in texts {
        let mut local: BTreeMap<String, usize> = BTreeMap::new();
        for sentence in sentences_in(text) {
            let seen = local.entry(sentence.clone()).or_default();
            *seen += 1;
            let kept = have.entry(sentence.clone()).or_default();
            if *seen > *kept {
                *kept = *seen;
                union.push(sentence);
            }
        }
    }
    union
}

pub fn beyond(sentences: &[String], other: &[String]) -> Vec<String> {
    let mut left: BTreeMap<&str, usize> = BTreeMap::new();
    for sentence in other {
        *left.entry(sentence.as_str()).or_default() += 1;
    }
    sentences
        .iter()
        .filter(|sentence| match left.get_mut(sentence.as_str()) {
            Some(count) if *count > 0 => {
                *count -= 1;
                false
            }
            _ => true,
        })
        .cloned()
        .collect()
}

pub fn module_changes(
    store: &Store,
    base: Option<&str>,
    head: Option<&str>,
) -> Result<Vec<ModuleChange>> {
    let (before, after) = (prompts_at(store, base)?, prompts_at(store, head)?);
    let modules: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let none = BTreeSet::new();
    let mut changes = Vec::new();
    for module in modules {
        let old = before.get(module).unwrap_or(&none);
        let new = after.get(module).unwrap_or(&none);
        if old == new {
            continue;
        }
        let fresh: Vec<&String> = new.difference(old).collect();
        let was = union_of(old.iter());
        let now = if fresh.is_empty() {
            union_of(new.iter())
        } else {
            union_of(fresh.into_iter())
        };
        changes.push(ModuleChange {
            module: module.clone(),
            added: beyond(&now, &was),
            removed: beyond(&was, &now),
            gone: new.is_empty(),
        });
    }
    Ok(changes)
}

fn uncovered(sentences: &[String], covered: &BTreeSet<String>) -> Vec<String> {
    sentences
        .iter()
        .filter(|sentence| !covered.contains(*sentence))
        .cloned()
        .collect()
}

pub(super) fn uncovered_by(
    grant: &Approved,
    was: &[String],
    now: &[String],
) -> (Vec<String>, Vec<String>) {
    (
        uncovered(&beyond(now, was), &grant.written),
        uncovered(&beyond(was, now), &grant.removed),
    )
}

fn covered_from(
    one: &Accepted,
    grant: &Approved,
    before: Option<&BTreeSet<String>>,
    after: &BTreeSet<String>,
) -> bool {
    let start = semantic_prompt(&one.module, &one.text);
    let fresh: Vec<&String> = after
        .iter()
        .filter(|text| **text != start && !before.is_some_and(|before| before.contains(*text)))
        .collect();
    if fresh.is_empty() {
        return after.contains(&start);
    }
    let (added, removed) = uncovered_by(grant, &sentences_in(&start), &union_of(fresh.into_iter()));
    added.is_empty() && removed.is_empty()
}

fn verdict_on(since: &Since, gone_by_removal: bool) -> (&'static str, &'static str) {
    if *since == Since::Absent {
        ("warn", "the base has no napl store, so this is adoption")
    } else if gone_by_removal {
        ("warn", "a module removal records no decision")
    } else {
        (
            "fail",
            "no decision satisfying the base policy covers these sentences",
        )
    }
}

fn transition_findings(workspace: &Path, effective: &Value, since: &Since) -> Result<Vec<Value>> {
    let store = disk::open(workspace);
    let transitions = new_transitions(&store, since)?;
    let approved = approved_changes(&store, effective, &transitions);
    let base = match since {
        Since::Absent => None,
        Since::Snapshot(hash) => Some(hash.as_str()),
    };
    let head = store.head()?;
    let (before, after) = (
        prompts_at(&store, base)?,
        prompts_at(&store, head.as_deref())?,
    );
    let marks = adopt::marks_in(&store, base)?;
    let accepted: Vec<Accepted> = adopt::standing(&store, effective)
        .into_iter()
        .filter(|one| one.follows_base(&store, base, &marks))
        .collect();
    let none = Approved::default();
    let mut findings = Vec::new();
    for change in module_changes(&store, base, head.as_deref())? {
        let grant = approved.get(&change.module).unwrap_or(&none);
        let added = uncovered(&change.added, &grant.written);
        let removed = uncovered(&change.removed, &grant.removed);
        if added.is_empty() && removed.is_empty() {
            continue;
        }
        let adopted = after.get(&change.module).is_some_and(|after| {
            accepted
                .iter()
                .filter(|one| one.module == change.module)
                .any(|one| covered_from(one, grant, before.get(&change.module), after))
        });
        if adopted {
            continue;
        }
        let of_module: Vec<&(String, Value)> = transitions
            .iter()
            .filter(|(_, body)| body["module"].as_str() == Some(change.module.as_str()))
            .collect();
        let removed_by_verb = change.gone
            && of_module
                .iter()
                .any(|(_, body)| body["kind"].as_str() == Some(REMOVAL_KIND));
        let (level, reason) = verdict_on(since, removed_by_verb);
        findings.push(json!({
            "code": "transition-undecided",
            "level": level,
            "reason": reason,
            "module": change.module,
            "transitions": of_module.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            "added": added.iter().take(SHOWN).collect::<Vec<_>>(),
            "addedCount": added.len(),
            "removed": removed.iter().take(SHOWN).collect::<Vec<_>>(),
            "removedCount": removed.len(),
        }));
    }
    Ok(findings)
}

fn fsck_findings(workspace: &Path) -> Vec<Value> {
    match fsck_store(workspace) {
        Ok((true, _)) => Vec::new(),
        Ok((false, report)) => vec![json!({
            "code": "fsck-failed",
            "level": "fail",
            "findings": report["findings"],
        })],
        Err(err) => vec![json!({
            "code": "fsck-failed",
            "level": "fail",
            "detail": err.detail,
        })],
    }
}

fn unreadable(code: &str, detail: String) -> Value {
    json!({"code": code, "level": "fail", "detail": detail})
}

fn spec_fix(finding: &Finding) -> String {
    let path = finding.path.as_deref().unwrap_or("its prompt file");
    let module = finding.module.as_deref().unwrap_or_default();
    if finding.deleted {
        return format!(
            "the store still records module {module:?} and {path} is gone; run napl remove {module} and commit the result, or restore the file"
        );
    }
    format!(
        "{path} differs from the prompt napl records for module {module:?} and no shared proposal holds this text; call napl_propose with module \"{module}\" and fromWorkingTree: true, run napl proposal share <id> and commit .napl so this check sees it, or restore the recorded text"
    )
}

fn new_module_fix(finding: &Finding) -> String {
    let path = finding.path.as_deref().unwrap_or("its prompt file");
    let module = finding.module.as_deref().unwrap_or_default();
    format!(
        "{path} is a new module napl has no record of and no shared proposal holds its text; call napl_propose with module \"{module}\" and fromWorkingTree: true, run napl proposal share <id> and commit .napl so this check sees it, or land it with napl add and napl commit once a person approved it"
    )
}

pub(super) fn holds_new_module(finding: &Finding, shared: &[Proposal]) -> bool {
    let wanted = spec_gate::settled(finding.text.as_deref().unwrap_or_default());
    shared.iter().any(|proposal| {
        proposal.is_open()
            && !claims_only(proposal)
            && (finding.module.as_deref() == Some(proposal.module.as_str())
                || finding.path.as_deref() == Some(proposal.module_path.as_str()))
            && spec_gate::settled(&proposal.result) == wanted
    })
}

pub(super) struct BaseTree {
    git: Staged,
    commit: Vec<u8>,
    prefix: String,
}

enum Base {
    Storeless,
    Unnamed,
    Stored(std::result::Result<BaseTree, String>),
}

fn object_id(hex: &[u8]) -> Option<Vec<u8>> {
    let pairs = hex.chunks(2);
    matches!(hex.len(), 40 | 64)
        .then(|| {
            pairs
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
                .collect()
        })
        .flatten()
}

struct TreeEntry {
    mode: String,
    name: String,
    id: Vec<u8>,
}

fn next_entry(tree: &[u8], width: usize) -> Option<(TreeEntry, &[u8])> {
    let space = tree.iter().position(|byte| *byte == b' ')?;
    let end = tree.iter().position(|byte| *byte == 0)?;
    let after = end + 1 + width;
    let entry = TreeEntry {
        mode: String::from_utf8_lossy(tree.get(..space)?).into_owned(),
        name: String::from_utf8_lossy(tree.get(space + 1..end)?).into_owned(),
        id: tree.get(end + 1..after)?.to_vec(),
    };
    Some((entry, &tree[after..]))
}

fn entries_in(tree: &[u8], width: usize) -> Vec<TreeEntry> {
    let mut rest = tree;
    let mut found = Vec::new();
    while let Some((entry, after)) = next_entry(rest, width) {
        found.push(entry);
        rest = after;
    }
    found
}

fn entry_in(tree: &[u8], wanted: &str, width: usize) -> Option<Vec<u8>> {
    entries_in(tree, width)
        .into_iter()
        .find(|entry| entry.name == wanted)
        .map(|entry| entry.id)
}

impl BaseTree {
    fn read(&self, id: &[u8]) -> io::Result<Vec<u8>> {
        self.git.object(id, 0).map(|(_, payload)| payload)
    }

    fn find(&self, path: &str) -> io::Result<Option<Vec<u8>>> {
        let commit = self.read(&self.commit)?;
        let mut id = commit
            .strip_prefix(b"tree ")
            .and_then(|rest| object_id(rest.get(..2 * self.commit.len())?))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "the commit names no tree")
            })?;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            let tree = self.read(&id)?;
            let Some(found) = entry_in(&tree, name, id.len()) else {
                return Ok(None);
            };
            id = found;
        }
        Ok(Some(id))
    }

    pub(super) fn file(&self, path: &str) -> io::Result<Option<Vec<u8>>> {
        self.find(&format!("{}{path}", self.prefix))?
            .map(|id| self.read(&id))
            .transpose()
    }

    pub(super) fn sources(&self, workspace: &Path) -> io::Result<Vec<(String, Vec<u8>)>> {
        let mut found = Vec::new();
        let mut queue: Vec<(String, Vec<u8>)> = self
            .find(&self.prefix)?
            .map(|id| (String::new(), id))
            .into_iter()
            .collect();
        while let Some((below, id)) = queue.pop() {
            for entry in entries_in(&self.read(&id)?, id.len()) {
                let path = format!("{below}{}", entry.name);
                if entry.mode == TREE_MODE && !entry.name.starts_with('.') {
                    queue.push((format!("{path}/"), entry.id));
                } else if entry.mode.starts_with(FILE_MODE) && is_source_path(workspace, &path) {
                    found.push((path, self.read(&entry.id)?));
                }
            }
        }
        Ok(found)
    }

    fn holds(&self, finding: &Finding) -> io::Result<bool> {
        let Some(path) = finding.path.as_deref() else {
            return Ok(false);
        };
        let text = finding.text.as_deref().unwrap_or_default();
        Ok(self.file(path)?.is_some_and(|held| {
            spec_gate::settled(&String::from_utf8_lossy(&held)) == spec_gate::settled(text)
        }))
    }
}

pub(super) fn base_tree(
    workspace: &Path,
    commit: Option<&str>,
) -> std::result::Result<BaseTree, String> {
    let commit = commit.ok_or("no --base-commit was given")?;
    let commit = object_id(commit.as_bytes()).ok_or("--base-commit is not a commit id")?;
    let git = staged::open(workspace, None)
        .map_err(|err| err.to_string())?
        .ok_or("the workspace is not in a git repository")?;
    Ok(BaseTree {
        git,
        commit,
        prefix: repository_prefix(workspace),
    })
}

fn base_of(workspace: &Path, since: Option<&Since>, commit: Option<&str>) -> Base {
    match since {
        Some(Since::Absent) => Base::Storeless,
        Some(Since::Snapshot(_)) => Base::Stored(base_tree(workspace, commit)),
        None => Base::Unnamed,
    }
}

fn new_finding(base: &Base, finding: &Finding, shared: &[Proposal]) -> Value {
    let (fails, note) = match base {
        Base::Storeless => (false, None),
        Base::Unnamed => (
            false,
            Some(format!("{NOT_COMPARED}: this run was given no base")),
        ),
        Base::Stored(tree) => {
            let blocks = !holds_new_module(finding, shared);
            let held = tree
                .as_ref()
                .map_err(String::clone)
                .and_then(|tree| tree.holds(finding).map_err(|err| err.to_string()));
            match held {
                Ok(true) => (false, Some(HELD.to_string())),
                Ok(false) => (blocks, None),
                Err(why) => (blocks, Some(format!("{NOT_COMPARED}: {why}"))),
            }
        }
    };
    let detail: Vec<String> = fails
        .then(|| new_module_fix(finding))
        .into_iter()
        .chain(note)
        .collect();
    spec_gate::finding_json(
        finding,
        spec_gate::NEW,
        if fails { "fail" } else { "warn" },
        (!detail.is_empty()).then(|| detail.join("; ")).as_deref(),
    )
}

fn new_findings(
    workspace: &Path,
    effective: &Value,
    new: &[Finding],
    base: &Base,
) -> Result<Vec<Value>> {
    let shared = if matches!(base, Base::Stored(_)) && !new.is_empty() {
        shared_proposals(workspace, effective)?
    } else {
        Vec::new()
    };
    Ok(new
        .iter()
        .map(|finding| new_finding(base, finding, &shared))
        .collect())
}

fn spec_findings(workspace: &Path, effective: &Value, base: &Base) -> Result<Vec<Value>> {
    let store = disk::open(workspace);
    let accepted = adopt::standing(&store, effective);
    let recorded = spec_gate::recorded_beside(&store, store.head()?.as_deref(), &accepted)?;
    let judged = spec_gate::judge_workspace(workspace, &recorded, || {
        shared_proposals(workspace, effective)
    })?;
    let unexplained = judged.unexplained.iter().map(|finding| {
        spec_gate::finding_json(
            finding,
            spec_gate::UNEXPLAINED,
            "fail",
            Some(&spec_fix(finding)),
        )
    });
    let new = new_findings(workspace, effective, &judged.new, base)?;
    Ok(unexplained.chain(new).collect())
}

pub fn spec_sync(
    workspace: &Path,
    base: &BasePolicy,
    since: Option<&Since>,
    base_commit: Option<&str>,
) -> Result<CliResult> {
    let governing = match govern(workspace, base) {
        Ok(governing) => governing,
        Err(refused) => return Ok(refused),
    };
    let mut findings = policy_findings(workspace, &governing);
    findings.extend(governing.warnings.iter().cloned());
    match pending_findings(workspace, &governing.effective) {
        Ok(found) => findings.extend(found),
        Err(err) if since.is_some() => {
            findings.push(unreadable("pending-proposals", err.detail));
        }
        Err(err) => return Err(err),
    }
    if let Some(since) = since {
        match transition_findings(workspace, &governing.effective, since) {
            Ok(found) => findings.extend(found),
            Err(err) => findings.push(unreadable("transition-undecided", err.detail)),
        }
        findings.extend(fsck_findings(workspace));
    }
    let held = base_of(workspace, since, base_commit);
    match spec_findings(workspace, &governing.effective, &held) {
        Ok(found) => findings.extend(found),
        Err(err) => findings.push(unreadable(spec_gate::UNEXPLAINED, err.detail)),
    }
    let failing = findings.iter().any(|finding| finding["level"] == "fail");
    let body = json!({
        "v": 1,
        "outcome": if failing { "findings" } else { "success" },
        "policy": governing.read(),
        "findings": findings,
        "notEvaluated": if since.is_some() { &NOT_EVALUATED[..0] } else { &NOT_EVALUATED[..] },
    });
    Ok(emit(&body, if failing { FINDINGS_EXIT } else { 0 }))
}

pub fn run_spec_sync(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let base = match base_policy_input(cwd, args)? {
        PolicyInput::Given(base) => base,
        PolicyInput::None | PolicyInput::Both => return Ok(policy_input_refusal()),
    };
    let workspace = resolve_workspace(cwd, args)?;
    spec_sync(&workspace, &base, None, None)
}
