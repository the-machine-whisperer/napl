use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{json, Value};

use super::adopt::{self, Accepted};
use super::policy::load_policy_file;
use crate::disk::{self, Store};
use crate::error::{error, OutcomeCode, Result};
use crate::landing::fold;
use crate::objects::{read_module_state, snapshot_states};
use crate::proposals::Proposal;
use crate::source::{normalize_body, parse_source};
use crate::store_view::{get_blob, ObjectSource as _};
use crate::workspace::source_paths;

pub const UNEXPLAINED: &str = "spec-unexplained";
pub const NEW: &str = "spec-new";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    module: String,
    path: Option<String>,
    prompt: Option<String>,
    body: Option<String>,
    superseded: bool,
    stored: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub path: String,
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub module: Option<String>,
    pub path: Option<String>,
    pub deleted: bool,
    pub text: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Judged {
    pub unexplained: Vec<Finding>,
    pub new: Vec<Finding>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Staged,
    Workspace,
}

pub fn recorded_in(store: &Store, snapshot: Option<&str>) -> Result<Vec<Recorded>> {
    let accepted = match load_policy_file(&store.workspace) {
        Ok((effective, _)) => adopt::standing(store, &effective),
        Err(_) => Vec::new(),
    };
    recorded_beside(store, snapshot, &accepted)
}

pub fn recorded_beside(
    store: &Store,
    snapshot: Option<&str>,
    accepted: &[Accepted],
) -> Result<Vec<Recorded>> {
    let mut recorded = stored_in(store, snapshot)?;
    let marks = adopt::marks_in(store, snapshot)?;
    for one in accepted.iter().filter(|one| one.follows(&marks)) {
        for held in recorded
            .iter_mut()
            .filter(|held| held.stored && held.module == one.module)
        {
            held.superseded = true;
        }
        recorded.push(Recorded {
            module: one.module.clone(),
            path: Some(one.path.clone()),
            prompt: Some(one.text.clone()),
            body: None,
            superseded: false,
            stored: false,
        });
    }
    Ok(recorded)
}

fn stored_in(store: &Store, snapshot: Option<&str>) -> Result<Vec<Recorded>> {
    let Some(snapshot) = snapshot else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for ((_, module), state) in snapshot_states(store, snapshot)? {
        let state = read_module_state(store, &state)?;
        let prompt = match &state.prompt {
            Some(blob) => Some(String::from_utf8_lossy(&get_blob(store, blob)?).into_owned()),
            None => None,
        };
        out.push(Recorded {
            module,
            path: state.prompt_path,
            prompt,
            body: state.attribution.map(|held| held.prompt_hash),
            superseded: false,
            stored: true,
        });
    }
    Ok(out)
}

pub fn module_of(path: &str, text: &str) -> Option<String> {
    parse_source(path, text).ok().map(|parsed| parsed.module)
}

pub fn settled(text: &str) -> String {
    let mut out = String::new();
    let mut gap = false;
    for line in normalize_body(text).lines() {
        if line.is_empty() {
            gap = !out.is_empty();
            continue;
        }
        if gap {
            out.push('\n');
            gap = false;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn comparable(recorded: &Recorded) -> bool {
    recorded.prompt.is_some() || recorded.body.is_some()
}

fn same(recorded: &Recorded, path: &str, text: &str) -> bool {
    if recorded.superseded {
        return false;
    }
    match &recorded.prompt {
        Some(prompt) => settled(prompt) == settled(text),
        None => parse_source(path, text)
            .is_ok_and(|parsed| Some(&parsed.normalized_source_hash) == recorded.body.as_ref()),
    }
}

fn records_of<'a>(recorded: &'a [Recorded], path: &str, module: Option<&str>) -> Vec<&'a Recorded> {
    recorded
        .iter()
        .filter(|one| comparable(one))
        .filter(|one| one.path.as_deref() == Some(path) || module == Some(one.module.as_str()))
        .collect()
}

pub fn records(recorded: &[Recorded], path: &str, text: &str) -> bool {
    records_of(recorded, path, module_of(path, text).as_deref())
        .iter()
        .any(|one| same(one, path, text))
}

fn explained(records: &[&Recorded], text: &str, open: &[&Proposal]) -> bool {
    let wanted = settled(text);
    let starts: Vec<&str> = records
        .iter()
        .filter_map(|one| one.prompt.as_deref())
        .collect();
    if starts.is_empty() {
        return open.iter().any(|one| settled(&one.result) == wanted);
    }
    let held: Vec<&Proposal> = open
        .iter()
        .filter(|one| one.held_by(text))
        .copied()
        .collect();
    if held.is_empty() {
        return false;
    }
    std::iter::once(held.as_slice())
        .chain(held.iter().map(std::slice::from_ref))
        .any(|set| {
            starts
                .iter()
                .any(|start| fold(start, set).is_some_and(|folded| settled(&folded) == wanted))
        })
}

fn vanished(recorded: &[&Recorded], declared: &BTreeSet<String>) -> Vec<Finding> {
    recorded
        .iter()
        .filter(|one| one.stored && !declared.contains(&one.module))
        .map(|one| (one.module.clone(), one.path.clone()))
        .collect::<BTreeMap<_, _>>()
        .into_iter()
        .map(|(module, path)| Finding {
            module: Some(module),
            path,
            deleted: true,
            text: None,
        })
        .collect()
}

pub fn judge(
    recorded: &[Recorded],
    specs: &[Spec],
    declared: &BTreeSet<String>,
    scope: Scope,
    proposals: impl FnOnce() -> Result<Vec<Proposal>>,
) -> Result<Judged> {
    let mut judged = Judged::default();
    let mut differing: Vec<(Finding, Vec<&Recorded>)> = Vec::new();
    for spec in specs {
        let Some(text) = &spec.text else {
            let gone: Vec<&Recorded> = recorded
                .iter()
                .filter(|one| one.path.as_deref() == Some(spec.path.as_str()))
                .collect();
            judged.unexplained.extend(vanished(&gone, declared));
            continue;
        };
        let module = module_of(&spec.path, text);
        let records = records_of(recorded, &spec.path, module.as_deref());
        let finding = Finding {
            module: module.or_else(|| records.first().map(|one| one.module.clone())),
            path: Some(spec.path.clone()),
            deleted: false,
            text: Some(text.clone()),
        };
        if records.is_empty() {
            judged.new.push(finding);
        } else if !records.iter().any(|one| same(one, &spec.path, text)) {
            differing.push((finding, records));
        }
    }
    if scope == Scope::Workspace {
        let gone: Vec<&Recorded> = recorded
            .iter()
            .filter(|one| {
                !specs
                    .iter()
                    .any(|spec| one.path.as_deref() == Some(spec.path.as_str()))
            })
            .collect();
        judged.unexplained.extend(vanished(&gone, declared));
    }
    if differing.is_empty() {
        return Ok(judged);
    }
    let proposals = proposals()?;
    for (finding, records) in differing {
        let open: Vec<&Proposal> = proposals
            .iter()
            .filter(|one| one.is_open())
            .filter(|one| {
                finding.module.as_deref() == Some(one.module.as_str())
                    || finding.path.as_deref() == Some(one.module_path.as_str())
            })
            .collect();
        let text = finding.text.as_deref().unwrap_or_default();
        if !explained(&records, text, &open) {
            judged.unexplained.push(finding);
        }
    }
    Ok(judged)
}

pub fn judge_workspace(
    workspace: &Path,
    recorded: &[Recorded],
    proposals: impl FnOnce() -> Result<Vec<Proposal>>,
) -> Result<Judged> {
    let mut specs = Vec::new();
    let mut declared = BTreeSet::new();
    for path in source_paths(workspace)? {
        let text = std::fs::read(workspace.join(&path))
            .map_err(|err| error(OutcomeCode::IoError, format!("{path} is unreadable: {err}")))?;
        let text = String::from_utf8_lossy(&text).into_owned();
        declared.extend(module_of(&path, &text));
        specs.push(Spec {
            path,
            text: Some(text),
        });
    }
    judge(recorded, &specs, &declared, Scope::Workspace, proposals)
}

pub struct HandEdits {
    pub unexplained: Vec<Value>,
    pub new: Vec<Value>,
}

pub fn hand_edits(
    workspace: &Path,
    proposals: impl FnOnce() -> Result<Vec<Proposal>>,
) -> Option<HandEdits> {
    let store = disk::open(workspace);
    let head = store.head().ok()??;
    let parses = source_paths(workspace).ok()?.iter().all(|path| {
        std::fs::read(workspace.join(path))
            .is_ok_and(|bytes| module_of(path, &String::from_utf8_lossy(&bytes)).is_some())
    });
    if !parses {
        return None;
    }
    let recorded = recorded_in(&store, Some(&head)).ok()?;
    let judged = judge_workspace(workspace, &recorded, proposals).ok()?;
    let named = |findings: &[Finding]| {
        findings
            .iter()
            .map(|finding| json!({"module": finding.module, "path": finding.path}))
            .collect()
    };
    Some(HandEdits {
        unexplained: named(&judged.unexplained),
        new: named(&judged.new),
    })
}

pub fn finding_json(finding: &Finding, code: &str, level: &str, detail: Option<&str>) -> Value {
    let mut body = json!({
        "code": code,
        "level": level,
        "module": finding.module,
        "path": finding.path,
    });
    if let Some(detail) = detail {
        body["detail"] = json!(detail);
    }
    body
}
