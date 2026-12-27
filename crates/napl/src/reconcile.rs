use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use napl_store::store_linemap::align::Alignment;
use napl_store::store_linemap::fingerprint::{LineMap, Syntax};
use napl_store::store_linemap::object;
use serde_json::{json, Value};

use crate::compile::head_states;
use crate::disk::{self, Store};
use crate::error::{error, OutcomeCode, Result};
use crate::kinds::{self, lines_json, LiveClaim, ModuleKind, Observed, Recorded, Statement};
use crate::landing::placed_lines;
use crate::proposals::Proposal;
use crate::reanchor::file_hash_hex;
use crate::source::SourceModule;
use crate::store_view::ObjectSource as _;
use crate::workspace::{covered_files, discover_sources, read_listed};

pub type Lines = (u32, u32);

#[derive(Debug, Clone)]
pub struct Module {
    pub source: SourceModule,
    pub text: String,
    pub files: BTreeMap<String, Vec<u8>>,
}

pub struct Basis<'a> {
    store: &'a Store,
    states: BTreeMap<(String, String), String>,
    proposals: &'a [Proposal],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub module: String,
    pub path: String,
    pub lines: Lines,
    pub deleted: u32,
    pub sentences: Vec<Statement>,
    pub proposal: Option<String>,
}

impl Change {
    pub fn to_json(&self) -> Value {
        let sentences: Vec<&str> = self.sentences.iter().map(|one| one.id.as_str()).collect();
        let mut out = json!({
            "module": self.module,
            "path": self.path,
            "lines": self.lines,
            "sentences": sentences,
        });
        if self.deleted > 0 {
            out["deleted"] = json!(self.deleted);
        }
        if let Some(proposal) = &self.proposal {
            out["proposal"] = json!(proposal);
        }
        out
    }
}

impl<'a> Basis<'a> {
    pub fn new(store: &'a Store, head: Option<&str>, proposals: &'a [Proposal]) -> Result<Self> {
        Ok(Basis {
            store,
            states: head_states(store, head)?,
            proposals,
        })
    }
}

fn reached(lines: Lines, deleted: u32, claimed: Option<Lines>) -> bool {
    if deleted > 0 {
        kinds::reaches(claimed, lines.0)
    } else {
        claimed.is_none_or(|claimed| meet(claimed, lines))
    }
}

impl Change {
    pub fn is_reached(&self, claimed: Option<Lines>) -> bool {
        reached(self.lines, self.deleted, claimed)
    }
}

impl Module {
    pub fn claim_lines(&self, path: &str, lines: Lines) -> Value {
        if self.files.get(path).is_none_or(Vec::is_empty) {
            json!("file")
        } else {
            lines_json(Some(lines))
        }
    }
}

pub fn claims_only(proposal: &Proposal) -> bool {
    let list = |member: &str| proposal.draft[member].as_array().map(Vec::len);
    list("ops") == Some(0)
        && proposal.base == proposal.result
        && list("attribution").is_some_and(|claims| claims > 0)
}

pub fn on_disk(workspace: &Path, source: SourceModule) -> Result<Module> {
    let full = workspace.join(&source.path);
    let text = std::fs::read_to_string(&full).map_err(|err| disk::io(&full, &err))?;
    module_of(workspace, source, text)
}

fn module_of(workspace: &Path, source: SourceModule, text: String) -> Result<Module> {
    let files = covered_files(workspace, &source.covers)?;
    Ok(Module {
        source,
        text,
        files,
    })
}

pub fn working_tree(workspace: &Path) -> Result<Vec<Module>> {
    let mut modules = Vec::new();
    for source in discover_sources(workspace)? {
        if source.kind != ModuleKind::Anchored {
            continue;
        }
        if let Some(text) = read_listed(&workspace.join(&source.path))? {
            modules.push(module_of(workspace, source, text)?);
        }
    }
    Ok(modules)
}

pub fn line_count(bytes: &[u8]) -> u32 {
    LineMap::from_bytes(bytes, Syntax::Text).len() as u32
}

pub fn without(runs: Vec<Lines>, (first, last): Lines) -> Vec<Lines> {
    runs.into_iter()
        .flat_map(|(start, end)| {
            [
                (start, end.min(first.saturating_sub(1))),
                (start.max(last.saturating_add(1)), end),
            ]
        })
        .filter(|(start, end)| start <= end)
        .collect()
}

pub fn unexplained_runs(observed: &Observed, path: &str, bytes: &[u8]) -> Vec<Lines> {
    let whole = (1, line_count(bytes));
    observed
        .unexplained
        .get(path)
        .into_iter()
        .flatten()
        .map(|run| run.unwrap_or(whole))
        .filter(|(first, last)| first <= last)
        .collect()
}

fn meet(one: Lines, other: Lines) -> bool {
    one.0 <= other.1 && other.0 <= one.1
}

fn beside(one: Lines, other: Lines) -> bool {
    one.1 + 1 == other.0 || other.1 + 1 == one.0
}

struct Replaced {
    was: Lines,
    now: Lines,
    deleted: bool,
}

fn replaced(store: &Store, recorded: &Recorded, path: &str, bytes: &[u8]) -> Result<Vec<Replaced>> {
    let Some((_, name)) = recorded
        .coverage
        .get(path)
        .filter(|(hash, _)| *hash != file_hash_hex(bytes))
    else {
        return Ok(Vec::new());
    };
    let landed = store
        .envelope(name)?
        .and_then(|bytes| object::decode(&bytes).ok())
        .ok_or_else(|| {
            error(
                OutcomeCode::StoreIntegrity,
                format!("the line map recorded for {path:?} is missing or damaged"),
            )
        })?;
    let now = LineMap::from_bytes(bytes, Syntax::of_path(path));
    let span = |start: usize, count: usize| (start as u32 + 1, (start + count) as u32);
    Ok(Alignment::between(&landed.map, &now)
        .changes
        .iter()
        .filter(|change| change.old_len > 0)
        .map(|change| {
            let deleted = change.new_len == 0;
            let line = (change.new as u32).max(1);
            Replaced {
                was: span(change.old, change.old_len),
                now: if deleted {
                    (line, line)
                } else {
                    span(change.new, change.new_len)
                },
                deleted,
            }
        })
        .collect())
}

fn sentences(
    observed: &Observed,
    path: &str,
    lines: Lines,
    deleted: u32,
    replaced: &[Replaced],
    gone: bool,
) -> Vec<Statement> {
    let claiming = |reaches: &dyn Fn(&LiveClaim) -> bool| -> BTreeSet<usize> {
        observed
            .claims
            .iter()
            .filter(|claim| reaches(claim))
            .filter_map(|claim| claim.statement)
            .collect()
    };
    let stands = |claim: &LiveClaim, holds: &dyn Fn(Lines) -> bool, whole: bool| {
        claim
            .place
            .as_ref()
            .filter(|place| place.path == path)
            .is_some_and(|place| place.lines.map_or(whole, holds))
    };
    let mut found = claiming(&|claim| {
        let rewritten = claim.recorded.path == path
            && claim.recorded.lines.is_some_and(|claimed| {
                replaced
                    .iter()
                    .filter(|run| run.deleted == (deleted > 0))
                    .any(|run| meet(run.was, claimed) && meet(run.now, lines))
            });
        rewritten
            || (gone && claim.recorded.path == path)
            || stands(claim, &|held| reached(lines, deleted, Some(held)), true)
    });
    if found.is_empty() && deleted == 0 {
        found = claiming(&|claim| stands(claim, &|held| beside(held, lines), false));
    }
    found
        .into_iter()
        .map(|at| observed.statements[at].clone())
        .collect()
}

type OpenClaim = (String, String, Option<Lines>);

fn open_claims(basis: &Basis, module: &Module) -> Result<Vec<OpenClaim>> {
    let mut found = Vec::new();
    for proposal in basis
        .proposals
        .iter()
        .filter(|proposal| proposal.is_open() && proposal.module == module.source.module)
    {
        for (path, lines) in placed_lines(proposal, &module.files)? {
            found.push((proposal.id.clone(), path, lines));
        }
    }
    Ok(found)
}

fn split(run: Lines, path: &str, claims: &[OpenClaim]) -> Vec<(Lines, Option<String>)> {
    let mut left = vec![run];
    let mut parts: Vec<(Lines, Option<String>)> = Vec::new();
    for (proposal, _, claimed) in claims.iter().filter(|(_, claimed, _)| claimed == path) {
        let (first, last) = claimed.unwrap_or((1, u32::MAX));
        parts.extend(
            left.iter()
                .map(|(start, end)| (first.max(*start), last.min(*end)))
                .filter(|(start, end)| start <= end)
                .map(|part| (part, Some(proposal.clone()))),
        );
        left = without(left, (first, last));
    }
    parts.extend(left.into_iter().map(|part| (part, None)));
    parts.sort();
    parts
}

fn changed(
    module: &Module,
    claims: &[OpenClaim],
    path: &str,
    runs: Vec<Lines>,
    named: impl Fn(Lines) -> Vec<Statement>,
) -> Vec<Change> {
    runs.into_iter()
        .flat_map(|run| split(run, path, claims))
        .map(|(lines, proposal)| Change {
            module: module.source.module.clone(),
            path: path.to_string(),
            lines,
            deleted: 0,
            sentences: named(lines),
            proposal,
        })
        .collect()
}

pub fn module_changes(basis: &Basis, module: &Module) -> Result<Option<Vec<Change>>> {
    let Some(recorded) = kinds::recorded(
        basis.store,
        &basis.states,
        ModuleKind::Anchored,
        &module.source.module,
    )?
    else {
        return Ok(None);
    };
    let observed = kinds::observe(
        basis.store,
        &module.source.path,
        &module.text,
        &module.files,
        &recorded,
    )?;
    let claims = open_claims(basis, module)?;
    let mut found = Vec::new();
    let paths: BTreeSet<&String> = observed
        .unexplained
        .keys()
        .chain(observed.deleted.keys())
        .collect();
    for path in paths {
        let gone = !module.files.contains_key(path);
        let bytes = module.files.get(path).map_or(&[][..], Vec::as_slice);
        let before = found.len();
        let replaced = replaced(basis.store, &recorded, path, bytes)?;
        let runs = unexplained_runs(&observed, path, bytes);
        found.extend(changed(module, &claims, path, runs, |lines| {
            sentences(&observed, path, lines, 0, &replaced, gone)
        }));
        for (line, count) in observed.deleted.get(path).into_iter().flatten() {
            let lines = (*line, *line);
            let proposal = claims
                .iter()
                .find(|(_, claimed, held)| claimed == path && reached(lines, *count, *held))
                .map(|(proposal, _, _)| proposal.clone());
            found.push(Change {
                module: module.source.module.clone(),
                path: path.clone(),
                lines,
                deleted: *count,
                sentences: sentences(&observed, path, lines, *count, &replaced, gone),
                proposal,
            });
        }
        found[before..].sort_by_key(|change| (change.lines, change.deleted));
    }
    Ok(Some(found))
}

pub fn every_line(basis: &Basis, module: &Module) -> Result<Vec<Change>> {
    let claims = open_claims(basis, module)?;
    Ok(module
        .files
        .iter()
        .flat_map(|(path, bytes)| {
            let whole = Some((1, line_count(bytes)))
                .filter(|(first, last)| first <= last)
                .into_iter()
                .collect();
            changed(module, &claims, path, whole, |_| Vec::new())
        })
        .collect())
}

pub fn changes(basis: &Basis, modules: &[Module]) -> Result<Vec<Change>> {
    let mut found = Vec::new();
    for module in modules {
        found.extend(module_changes(basis, module)?.unwrap_or_default());
    }
    Ok(found)
}
