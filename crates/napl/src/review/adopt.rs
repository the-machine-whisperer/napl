use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use napl_store::store_hash::{object_name, ObjectKind};
use serde_json::{json, Value};

use super::decisions::{approved_principals, decision_json, Subject};
use super::policy::{failure_json, load_policy_file, policy_read};
use super::presence::{probe, refusal};
use super::queue::{plain, satisfied};
use super::spec_gate::{self, Finding, Scope, Spec};
use super::spec_sync::{
    approved_changes, base_tree, holds_new_module, new_transitions, prompt_at, semantic_prompt,
    sentences_in, shared_proposals, uncovered_by, Approved, BaseTree, Since,
};
use super::{emit, refusal_body, REFUSED_EXIT};
use crate::canon::{canonical_bytes, is_object_name};
use crate::cli::{resolve_workspace, CliResult};
use crate::disk::{self, Store, STORE_DIR};
use crate::error::{error, OutcomeCode, Result};
use crate::event_store::clock;
use crate::git::{common_git_dir, git_dir};
use crate::objects::{
    event_transition, read_module_state, snapshot_event, snapshot_states, walk_events,
};
use crate::principal::principal;
use crate::proposals::{write_record, ADOPTED_DIR as RECORD_DIR};
use crate::store_view::{get_blob, get_json, has_object, ObjectSource as _};

pub const KIND: &str = "spec-text";
const SURFACE: &str = "tty";
const MAX_SYMBOLIC: usize = 5;
const NOT_RECORDED: &str = "not-recorded";
const DIFFERS: &str = "differs-from-record";
const LANDED: &str = "landed-without-approval";

pub type Marks = BTreeMap<String, BTreeSet<String>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted {
    pub module: String,
    pub path: String,
    pub text: String,
    statement: String,
    snapshot: Option<String>,
    recorded: BTreeSet<String>,
    replaces: BTreeSet<String>,
}

impl Accepted {
    pub fn follows(&self, marks: &Marks) -> bool {
        marks.get(&self.module).cloned().unwrap_or_default() == self.recorded
    }

    pub fn follows_base(&self, store: &Store, base: Option<&str>, marks: &Marks) -> bool {
        self.follows(marks)
            || base
                .and_then(|base| snapshot_event(store, base).ok())
                .is_some_and(|event| self.events(store).contains(&event))
    }

    fn events(&self, store: &Store) -> BTreeSet<String> {
        self.snapshot
            .as_deref()
            .filter(|snapshot| has_object(store, snapshot))
            .and_then(|snapshot| snapshot_event(store, snapshot).ok())
            .and_then(|event| walk_events(store, &event, None).ok())
            .map(|events| events.into_iter().collect())
            .unwrap_or_default()
    }
}

struct Statement {
    id: String,
    texts: Vec<Accepted>,
    decisions: Vec<Value>,
}

fn strings(value: &Value) -> Option<BTreeSet<String>> {
    value
        .as_array()?
        .iter()
        .map(|one| one.as_str().map(str::to_string))
        .collect()
}

fn texts_of(store: &Store, id: &str) -> Option<Vec<Accepted>> {
    let body: Value = serde_json::from_slice(&get_blob(store, id).ok()?).ok()?;
    if body["v"].as_u64() != Some(1) || body["kind"].as_str() != Some(KIND) {
        return None;
    }
    let snapshot = body["snapshot"].as_str().map(str::to_string);
    body["texts"]
        .as_array()?
        .iter()
        .map(|one| {
            let text = get_blob(store, one["text"].as_str()?).ok()?;
            Some(Accepted {
                module: one["module"].as_str()?.to_string(),
                path: one["path"].as_str()?.to_string(),
                text: String::from_utf8_lossy(&text).into_owned(),
                statement: id.to_string(),
                snapshot: snapshot.clone(),
                recorded: strings(&one["recorded"])?,
                replaces: strings(&one["replaces"])?,
            })
        })
        .collect()
}

fn record_files(store: &Store) -> Vec<(String, Vec<String>)> {
    let Ok(entries) = std::fs::read_dir(store.root.join(RECORD_DIR)) else {
        return Vec::new();
    };
    let mut found: Vec<(String, Vec<String>)> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let id = entry.file_name().into_string().ok()?;
            let names = String::from_utf8_lossy(&std::fs::read(entry.path()).ok()?)
                .split_whitespace()
                .filter(|word| is_object_name(word))
                .map(str::to_string)
                .collect();
            is_object_name(&id).then_some((id, names))
        })
        .collect();
    found.sort();
    found
}

pub fn objects(store: &Store) -> Vec<String> {
    record_files(store)
        .into_iter()
        .flat_map(|(_, names)| names)
        .collect()
}

fn statements(store: &Store) -> Vec<Statement> {
    record_files(store)
        .into_iter()
        .filter_map(|(id, names)| {
            Some(Statement {
                texts: texts_of(store, &id)?,
                decisions: names
                    .iter()
                    .filter_map(|name| get_json(store, name, ObjectKind::Decision).ok())
                    .filter(|decision| decision["surface"].as_str() == Some(SURFACE))
                    .collect(),
                id,
            })
        })
        .collect()
}

pub fn standing(store: &Store, effective: &Value) -> Vec<Accepted> {
    let held: Vec<Accepted> = statements(store)
        .into_iter()
        .filter(|one| satisfied(effective, &one.decisions, KIND, &one.id))
        .flat_map(|one| one.texts)
        .collect();
    held.iter()
        .filter(|one| {
            !held
                .iter()
                .any(|later| later.module == one.module && later.replaces.contains(&one.statement))
        })
        .cloned()
        .collect()
}

pub fn marks_in(store: &Store, snapshot: Option<&str>) -> Result<Marks> {
    let mut marks = Marks::new();
    let Some(snapshot) = snapshot else {
        return Ok(marks);
    };
    for ((_, module), state) in snapshot_states(store, snapshot)? {
        marks
            .entry(module)
            .or_default()
            .extend(mark_of(store, &state)?);
    }
    Ok(marks)
}

fn mark_of(store: &Store, state: &str) -> Result<Option<String>> {
    let state = read_module_state(store, state)?;
    Ok(state
        .prompt
        .or(state.attribution.map(|held| held.prompt_hash)))
}

fn unreadable(err: &std::io::Error) -> crate::error::CompilerError {
    error(
        OutcomeCode::IoError,
        format!("the committed head is unreadable: {err}"),
    )
}

fn packed_ref(common: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(common.join("packed-refs"))
        .ok()?
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find(|(_, held)| held.trim() == name)
        .map(|(commit, _)| commit.to_string())
}

fn committed_head(workspace: &Path) -> Option<String> {
    let (own, common) = (git_dir(workspace)?, common_git_dir(workspace)?);
    let mut held = std::fs::read_to_string(own.join("HEAD")).ok()?;
    for _ in 0..MAX_SYMBOLIC {
        let Some(name) = held.trim().strip_prefix("ref:").map(str::trim) else {
            return Some(held.trim().to_string());
        };
        held = std::fs::read_to_string(common.join(name))
            .or_else(|_| std::fs::read_to_string(own.join(name)))
            .ok()
            .or_else(|| packed_ref(&common, name))?;
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Listed {
    module: String,
    path: String,
    bytes: Vec<u8>,
    why: &'static str,
}

impl Listed {
    fn text(&self) -> String {
        object_name(ObjectKind::Blob, &self.bytes)
    }

    fn to_json(&self) -> Value {
        json!({
            "module": self.module,
            "path": self.path,
            "bytes": self.bytes.len(),
            "text": self.text(),
            "why": self.why,
        })
    }
}

struct Listing {
    commit: String,
    snapshot: Option<String>,
    listed: Vec<Listed>,
    left_out: Vec<Value>,
}

type Refused = (&'static str, String);

fn committed_tree(workspace: &Path) -> std::result::Result<(String, BaseTree), Refused> {
    let commit = committed_head(workspace).ok_or_else(|| {
        (
            "no-commit",
            "napl adopt accepts the spec text of the committed head, and this workspace has no commit napl can read"
                .to_string(),
        )
    })?;
    let tree = base_tree(workspace, Some(&commit)).map_err(|why| ("no-commit", why))?;
    Ok((commit, tree))
}

fn left_out(module: Option<&str>, path: Option<&str>, reason: &str, detail: &str) -> Value {
    json!({"module": module, "path": path, "reason": reason, "detail": detail})
}

fn waits(module: Option<&str>, path: &str) -> Value {
    left_out(
        module,
        Some(path),
        "proposal-waits",
        "a shared proposal holds this text; decide it in napl review",
    )
}

fn listing(
    workspace: &Path,
    store: &Store,
    effective: &Value,
) -> Result<std::result::Result<Listing, Refused>> {
    let (commit, tree) = match committed_tree(workspace) {
        Ok(found) => found,
        Err(refused) => return Ok(Err(refused)),
    };
    let snapshot = store.head()?;
    let committed = tree
        .file(&format!("{STORE_DIR}/HEAD"))
        .map_err(|err| unreadable(&err))?
        .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
        .filter(|head| !head.is_empty());
    if committed != snapshot {
        return Ok(Err((
            "store-uncommitted",
            format!("{STORE_DIR}/HEAD differs from the one the committed head holds; commit .napl, or restore it, and run napl adopt again"),
        )));
    }
    let files: BTreeMap<String, Vec<u8>> = tree
        .sources(workspace)
        .map_err(|err| unreadable(&err))?
        .into_iter()
        .collect();
    let mut out = Listing {
        commit,
        snapshot: snapshot.clone(),
        listed: Vec::new(),
        left_out: Vec::new(),
    };
    let (mut specs, mut declared) = (Vec::new(), BTreeSet::new());
    for (path, bytes) in &files {
        let text = String::from_utf8_lossy(bytes).into_owned();
        match spec_gate::module_of(path, &text) {
            Some(module) => {
                declared.insert(module);
                specs.push(Spec {
                    path: path.clone(),
                    text: Some(text),
                });
            }
            None => out.left_out.push(left_out(
                None,
                Some(path),
                "unreadable-prompt",
                "napl cannot read this file as a prompt; run napl check on it",
            )),
        }
    }
    let accepted = standing(store, effective);
    let recorded = spec_gate::recorded_beside(store, snapshot.as_deref(), &accepted)?;
    let shared = shared_proposals(workspace, effective)?;
    let judged = spec_gate::judge(&recorded, &specs, &declared, Scope::Workspace, || {
        Ok(shared.clone())
    })?;
    let unapproved = unapproved_landings(store, effective, &accepted, snapshot.as_deref())?;
    for finding in judged.unexplained.iter().filter(|one| one.deleted) {
        let module = finding.module.as_deref().unwrap_or_default();
        out.left_out.push(left_out(
            Some(module),
            finding.path.as_deref(),
            "file-gone",
            &format!("the store records it and its file is gone; run napl remove {module}"),
        ));
    }
    for spec in &specs {
        let text = spec.text.as_deref().unwrap_or_default();
        let module = spec_gate::module_of(&spec.path, text).unwrap_or_default();
        let among = |found: &[Finding]| {
            found
                .iter()
                .any(|one| one.path.as_ref() == Some(&spec.path))
        };
        let new = judged
            .new
            .iter()
            .find(|one| one.path.as_ref() == Some(&spec.path));
        let why = match new {
            Some(finding) if holds_new_module(finding, &shared) => None,
            Some(_) => Some(NOT_RECORDED),
            None if among(&judged.unexplained) => Some(DIFFERS),
            None if !spec_gate::records(&recorded, &spec.path, text) => None,
            None if unapproved.contains(&module) => Some(LANDED),
            None => continue,
        };
        match why {
            Some(why) => out.listed.push(Listed {
                module,
                path: spec.path.clone(),
                bytes: files.get(&spec.path).cloned().unwrap_or_default(),
                why,
            }),
            None => out.left_out.push(waits(Some(&module), &spec.path)),
        }
    }
    Ok(Ok(out))
}

fn unapproved_landings(
    store: &Store,
    effective: &Value,
    accepted: &[Accepted],
    head: Option<&str>,
) -> Result<BTreeSet<String>> {
    let mut found = BTreeSet::new();
    if head.is_none() {
        return Ok(found);
    }
    let transitions = new_transitions(store, &Since::Absent)?;
    let approved = approved_changes(store, effective, &transitions);
    let none = Approved::default();
    let mut before_adoption: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for one in accepted {
        for event in one.events(store) {
            before_adoption
                .entry(one.module.as_str())
                .or_default()
                .insert(event_transition(store, &event)?);
        }
    }
    let mut latest: BTreeMap<String, String> = BTreeMap::new();
    for (id, body) in &transitions {
        let Some(module) = body["module"].as_str() else {
            continue;
        };
        let base = body["baseStateKey"].as_str().unwrap_or_default();
        let was = prompt_at(store, base)?
            .map(|text| semantic_prompt(module, &text))
            .or_else(|| latest.get(module).cloned());
        let Some(now) = prompt_at(store, body["newState"].as_str().unwrap_or_default())?
            .map(|text| semantic_prompt(module, &text))
        else {
            latest.remove(module);
            continue;
        };
        latest.insert(module.to_string(), now.clone());
        if before_adoption
            .get(module)
            .is_some_and(|settled| settled.contains(id))
        {
            continue;
        }
        let grant = approved.get(module).unwrap_or(&none);
        let covers = |start: &str| {
            let (added, removed) = uncovered_by(grant, &sentences_in(start), &sentences_in(&now));
            added.is_empty() && removed.is_empty()
        };
        let mark: BTreeSet<String> = if has_object(store, base) {
            mark_of(store, base)?.into_iter().collect()
        } else {
            BTreeSet::new()
        };
        let adopted = accepted
            .iter()
            .filter(|one| one.module == module)
            .filter(|one| mark.is_subset(&one.recorded))
            .any(|one| covers(&semantic_prompt(module, &one.text)));
        if !adopted && !covers(was.as_deref().unwrap_or_default()) {
            found.insert(module.to_string());
        }
    }
    Ok(found)
}

fn statement_body(store: &Store, listing: &Listing, accepted: &[Accepted]) -> Result<Value> {
    let marks = marks_in(store, listing.snapshot.as_deref())?;
    let texts: Vec<Value> = listing
        .listed
        .iter()
        .map(|one| {
            let replaced: BTreeSet<&String> = accepted
                .iter()
                .filter(|held| held.module == one.module)
                .map(|held| &held.statement)
                .collect();
            json!({
                "module": one.module,
                "path": one.path,
                "text": one.text(),
                "recorded": marks.get(&one.module).cloned().unwrap_or_default(),
                "replaces": replaced,
            })
        })
        .collect();
    Ok(json!({"v": 1, "kind": KIND, "snapshot": listing.snapshot, "texts": texts}))
}

fn begun(store: &Store, body: &Value) -> Option<Vec<u8>> {
    record_files(store).into_iter().find_map(|(id, _)| {
        let held = get_blob(store, &id).ok()?;
        let begun: Value = serde_json::from_slice(&held).ok()?;
        (begun["kind"] == body["kind"] && begun["texts"] == body["texts"]).then_some(held)
    })
}

fn accepters(store: &Store, statement: &str) -> BTreeSet<String> {
    let decisions: Vec<Value> = statements(store)
        .into_iter()
        .filter(|one| one.id == statement)
        .flat_map(|one| one.decisions)
        .collect();
    approved_principals(&decisions, KIND, statement)
}

fn record(
    workspace: &Path,
    listed: &[Listed],
    statement: &[u8],
    decision: &Value,
) -> Result<(String, String)> {
    let store = disk::init(workspace)?;
    let publication = disk::hold_publication(&store)?;
    let guard = disk::take_lock(&store, RECORD_DIR)?;
    let written = locked_record(&store, listed, statement, decision);
    disk::release_lock(guard)?;
    let written = written?;
    drop(publication);
    crate::porcelain::repack_if_loose(&store)?;
    Ok(written)
}

fn locked_record(
    store: &Store,
    listed: &[Listed],
    statement: &[u8],
    decision: &Value,
) -> Result<(String, String)> {
    let id = disk::publish(store, ObjectKind::Blob, statement, RECORD_DIR)?;
    let mut names = vec![id.clone()];
    for one in listed {
        names.push(disk::publish(
            store,
            ObjectKind::Blob,
            &one.bytes,
            RECORD_DIR,
        )?);
    }
    let bytes = canonical_bytes(decision);
    let name = disk::publish(store, ObjectKind::Decision, &bytes, RECORD_DIR)?;
    let held = record_files(store)
        .into_iter()
        .find(|(file, _)| *file == id)
        .map(|(_, names)| names)
        .unwrap_or_default();
    names.extend(held);
    names.push(name.clone());
    let kept: BTreeSet<String> = names.into_iter().collect();
    let path: PathBuf = store.root.join(RECORD_DIR).join(&id);
    write_record(store, &path, &kept.into_iter().collect::<Vec<String>>())?;
    Ok((id, name))
}

fn say(screen: &mut dyn Write, line: &str) {
    let _ = writeln!(screen, "{line}");
}

fn told(why: &str) -> &'static str {
    match why {
        NOT_RECORDED => "napl has no record of it",
        DIFFERS => "differs from what napl records",
        _ => "landed without an approval",
    }
}

fn show(screen: &mut dyn Write, listing: &Listing) {
    say(
        screen,
        &format!(
            "commit {} holds the spec text of {} module(s) that no approval explains:",
            listing.commit,
            listing.listed.len()
        ),
    );
    for one in &listing.listed {
        say(
            screen,
            &format!(
                "  {}  {}  {} bytes, {}",
                plain(&one.module),
                plain(&one.path),
                one.bytes.len(),
                told(one.why)
            ),
        );
    }
    show_left_out(screen, listing);
    say(
        screen,
        "Accepting makes these texts the starting point: napl ci spec-sync stops asking who approved them, and any later change to them needs its own approval.",
    );
}

fn show_left_out(screen: &mut dyn Write, listing: &Listing) {
    for one in &listing.left_out {
        let name = one["path"].as_str().or(one["module"].as_str());
        say(
            screen,
            &format!(
                "  left out: {}: {}",
                plain(name.unwrap_or_default()),
                plain(one["detail"].as_str().unwrap_or_default())
            ),
        );
    }
}

fn accepts(input: &mut dyn BufRead, screen: &mut dyn Write, count: usize, principal: &str) -> bool {
    let _ = write!(
        screen,
        "accept these {count} text(s) as {} (y), or leave them (n)? ",
        plain(principal)
    )
    .and_then(|()| screen.flush());
    let mut answer = String::new();
    matches!(input.read_line(&mut answer), Ok(read) if read > 0)
        && matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

pub fn adopt(
    workspace: &Path,
    principal: &str,
    input: &mut dyn BufRead,
    screen: &mut dyn Write,
) -> Result<CliResult> {
    let (effective, policy_hash) = match load_policy_file(workspace) {
        Ok(read) => read,
        Err(failure) => {
            return Ok(emit(
                &failure_json(&failure, "working-tree"),
                failure.exit_code,
            ))
        }
    };
    let store = disk::open(workspace);
    let listing = match listing(workspace, &store, &effective)? {
        Ok(listing) => listing,
        Err((reason, detail)) => return Ok(refused(reason, &detail)),
    };
    let mut body = json!({
        "v": 1,
        "commit": listing.commit,
        "principal": principal,
        "modules": listing.listed.iter().map(Listed::to_json).collect::<Vec<Value>>(),
        "leftOut": listing.left_out,
        "policy": policy_read("working-tree", policy_hash.as_deref(), &effective, None),
    });
    let mut done = |outcome: &str| {
        body["outcome"] = json!(outcome);
        emit(&body, 0)
    };
    if listing.listed.is_empty() {
        show_left_out(screen, &listing);
        return Ok(done("nothing-to-adopt"));
    }
    let accepted = standing(&store, &effective);
    let fresh = statement_body(&store, &listing, &accepted)?;
    let statement = begun(&store, &fresh).unwrap_or_else(|| canonical_bytes(&fresh));
    let id = object_name(ObjectKind::Blob, &statement);
    show(screen, &listing);
    if accepters(&store, &id).contains(principal) {
        say(
            screen,
            "you accepted these texts already; the policy waits for another approver",
        );
        return Ok(done("waiting"));
    }
    if let Some(skew) = crate::requires::range_refusal(workspace) {
        return Err(skew);
    }
    let shown = clock::now_millis();
    if !accepts(input, screen, listing.listed.len(), principal) {
        return Ok(done("declined"));
    }
    let subject = Subject {
        kind: KIND,
        id: id.clone(),
    };
    let taken = clock::now_millis().saturating_sub(shown);
    let decision = decision_json(&subject, "approved", principal, SURFACE, Some(taken));
    let (id, name) = record(workspace, &listing.listed, &statement, &decision)?;
    let counts = statements(&store)
        .iter()
        .any(|one| one.id == id && satisfied(&effective, &one.decisions, KIND, &id));
    say(
        screen,
        if counts {
            "accepted; commit .napl so that every clone and the pull request check see it"
        } else {
            "recorded; the policy needs another approver, who commits and runs napl adopt as well"
        },
    );
    body["record"] = json!(format!("{STORE_DIR}/{RECORD_DIR}/{id}"));
    body["decision"] = json!(name);
    body["satisfied"] = json!(counts);
    body["outcome"] = json!("adopted");
    Ok(emit(&body, 0))
}

fn refused(reason: &str, detail: &str) -> CliResult {
    emit(
        &refusal_body("adopt-refused", reason, detail, REFUSED_EXIT),
        REFUSED_EXIT,
    )
}

pub fn run_adopt(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    if let Some((reason, detail)) = refusal(&probe(&workspace)) {
        let detail = detail.replacen("napl review", "napl adopt", 1);
        return Ok(refused(reason, &detail));
    }
    adopt(
        &workspace,
        &principal(&workspace).id,
        &mut std::io::stdin().lock(),
        &mut std::io::stderr(),
    )
}
