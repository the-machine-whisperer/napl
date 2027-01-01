//! The canonical document, `docVersion 1`: one JSON value built at query time
//! from committed state, the value `napl q` evaluates against and `napl prompt`
//! materializes from. Everything here is a pure read: no store writes, no locks,
//! no clock, no randomness, no network. Every collection is totally ordered and
//! no absolute path appears, so the same committed state and the same working
//! tree yield the same document bytes on any machine.
//!
//! Reference staleness is the one fact read from the working tree as well as
//! from the records: a reference whose code side no longer matches the committed
//! bytes reads stale at both endpoints. It is computed here at read time and
//! never stored, so drift appears and heals without a transition.
//!
//! The working-tree view is the second stated exception. Asked for it
//! explicitly, the builder enumerates every prompt-derived fact from the on-disk
//! prompt bodies instead of the committed blobs, so a section or a case that
//! exists only in the working tree is served. Store-derived facts stay
//! committed, and no hash is invented for uncommitted bytes: a working-tree
//! section carries `workingTree: true` in place of a committed `head`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use napl_store::store_hash::ObjectKind;
use serde_json::{json, Value};

use crate::attribution::{
    self, code_drifted, entry_reference_status, reference_status, Attribution, Direction, Entry,
};
use crate::compile::compile;
use crate::directive::{extract_cases, DirectiveCase, DocsFence};
use crate::disk::{self, Store};
use crate::error::Result;
use crate::kinds::{ModuleKind, Recorded};
use crate::objects::{event_transition, read_module_state, snapshot_states, ModuleState};
use crate::porcelain::{causal_order, status};
use crate::reanchor::file_hash_hex;
use crate::receipt::{parse_receipt, receipt_semantic_hash};
use crate::records::{self, Audience};
use crate::source::SourceModule;
use crate::store_view::{get_blob, get_json, get_object, has_object, ObjectSource};
use crate::transport::{line_map, transport_range, Range, Transported};
use crate::workspace::discover_sources;

/// The document schema version. Bumped only when the shape changes.
pub const DOC_VERSION: u32 = 1;

/// Build the canonical document for a workspace from committed records.
pub fn build_document(workspace: &Path) -> Result<Value> {
    build_document_view(workspace, false)
}

/// Build the canonical document, serving prompt-derived facts from the on-disk
/// prompt bodies when `working_tree` is set. Store-derived facts are committed
/// either way, so the two views differ only where the prompt does.
pub fn build_document_view(workspace: &Path, working_tree: bool) -> Result<Value> {
    build_document_for(workspace, working_tree, Audience::Local)
}

/// [`build_document_view`] for one audience: the network reading holds no
/// local-only record.
pub fn build_document_for(
    workspace: &Path,
    working_tree: bool,
    audience: Audience,
) -> Result<Value> {
    build_document_standing_in(workspace, working_tree, audience, &BTreeSet::new())
}

/// [`build_document_for`] over a copy that holds a stand-in at each path of
/// `stand_ins` instead of the file. A stand-in has no line count to give, so a
/// whole-file claim on such a path keeps the bounds it recorded.
pub fn build_document_standing_in(
    workspace: &Path,
    working_tree: bool,
    audience: Audience,
    stand_ins: &BTreeSet<String>,
) -> Result<Value> {
    let store = disk::open(workspace);
    let head = store.head()?;
    let sources = discover_sources(workspace)?;
    let target = "rust";
    let states = match &head {
        Some(h) => snapshot_states(&store, h)?,
        None => BTreeMap::new(),
    };
    let artifact = compile(&store, &sources, target, None)?;
    let mut pending: BTreeSet<String> = artifact.slices.iter().map(|s| s.module.clone()).collect();
    pending.extend(crate::kinds::status_rows(workspace, &store, &sources, &states)?.1);

    let mut names: BTreeSet<String> = sources.iter().map(|s| s.module.clone()).collect();
    for (t, m) in states.keys() {
        if t == target || ModuleKind::from_name(t).is_some() {
            names.insert(m.clone());
        }
    }

    let usage_by_receipt = usage_index(&store)?;

    let mut modules: Vec<Value> = Vec::new();
    for name in &names {
        let source = sources.iter().find(|s| &s.module == name);
        let described = source
            .map(|s| s.kind)
            .filter(|kind| *kind != ModuleKind::Generated);
        let recorded = match described {
            Some(kind) => crate::kinds::recorded(&store, &states, kind, name)?,
            None => None,
        };
        let state = match crate::kinds::state_of_any_kind(&states, target, name) {
            Some(h) => Some(read_module_state(&store, h)?),
            None => None,
        };
        modules.push(build_module(
            workspace,
            &store,
            head.as_deref(),
            name,
            source,
            state.as_ref(),
            recorded.as_ref(),
            pending.contains(name),
            working_tree,
            stand_ins,
        )?);
    }

    let history = build_history(&store, head.as_deref(), &usage_by_receipt)?;
    let mut state_block = status(workspace, target)?;
    records::attach(&mut state_block, workspace, audience);

    let mut document = json!({
        "docVersion": DOC_VERSION,
        "head": head.clone().map(Value::String).unwrap_or(Value::Null),
        "history": history,
        "modules": modules,
        "state": state_block,
    });
    if working_tree {
        if let Some(object) = document.as_object_mut() {
            object.insert("workingTree".to_string(), Value::Bool(true));
        }
    }
    Ok(document)
}

#[allow(clippy::too_many_arguments)]
fn build_module(
    workspace: &Path,
    store: &Store,
    head: Option<&str>,
    name: &str,
    source: Option<&SourceModule>,
    state: Option<&ModuleState>,
    recorded: Option<&Recorded>,
    pending: bool,
    working_tree: bool,
    stand_ins: &BTreeSet<String>,
) -> Result<Value> {
    let prompt_path = source.map(|s| s.path.clone());
    let deps = source.map(|s| s.deps.clone()).unwrap_or_default();
    let targets = source.map(|s| s.targets.clone()).unwrap_or_default();
    let surface_hash = state.map(|s| s.surface_hash.clone());
    let mut frontmatter_cases = source
        .map(|s| s.frontmatter_cases.clone())
        .unwrap_or_default();
    frontmatter_cases.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));

    let status = attribution_status(name, source, state);
    let mut record = committed_attribution(store, state)?;
    let drift = match recorded {
        Some(recorded) => covered_drift(workspace, recorded),
        None => working_drift(workspace, store, state)?,
    };
    let committed_body = committed_body(store, state)?;
    if let Some(record) = record.as_mut() {
        let body = if working_tree {
            source
                .map(|s| s.normalized_body.clone())
                .unwrap_or_default()
        } else {
            committed_body.clone().unwrap_or_default()
        };
        attribution::resolve_whole(
            record,
            body.lines().count() as u32,
            &served_file_lines(workspace, store, state, working_tree, stand_ins)?,
        );
    }
    let (docs, preamble) = if working_tree {
        (
            source.map(|s| s.docs.clone()).unwrap_or_default(),
            source.and_then(|s| s.preamble.clone()),
        )
    } else {
        committed_docs(store, state)?
    };
    let pending_body = source
        .map(|s| s.normalized_body.clone())
        .unwrap_or_default();
    let verdicts = Verdicts {
        record_stale: record.as_ref().map(|r| r.stale).unwrap_or(false),
        prompt_drifted: prompt_drifted(source, state),
        pending_body: &pending_body,
        code_bytes: working_bytes(workspace, store, state)?,
        drift: &drift,
    };
    let (sections, outline_body) = if working_tree {
        let cases = source
            .map(|s| s.directive_cases.clone())
            .unwrap_or_default();
        let body = pending_body.clone();
        let sections = build_working_tree_sections(
            name,
            prompt_path.as_deref(),
            committed_body.as_deref().unwrap_or(""),
            &body,
            record.as_ref(),
            status == "stale",
            &cases,
            &docs,
            &verdicts,
        );
        (sections, body)
    } else {
        let cases = committed_body
            .as_deref()
            .and_then(|body| extract_cases(body).ok())
            .unwrap_or_default();
        let sections = build_sections(
            head,
            name,
            prompt_path.as_deref(),
            record.as_ref(),
            status == "stale",
            &cases,
            &docs,
            &verdicts,
        );
        (sections, committed_body.clone().unwrap_or_default())
    };
    let files = match recorded {
        Some(recorded) => recorded.coverage.keys().cloned().collect(),
        None => owned_files(store, state)?,
    };

    let mut module = json!({
        "attribution": { "status": status },
        "deps": deps,
        "docs": preamble.iter().map(docs_json).collect::<Vec<Value>>(),
        "files": files,
        "frontmatterCases": frontmatter_cases,
        "name": name,
        "outline": outline(&outline_body),
        "pending": pending,
        "promptPath": prompt_path,
        "sections": sections,
        "surfaceHash": surface_hash,
        "targets": targets,
    });
    let kind = source
        .map(|source| source.kind)
        .or_else(|| ModuleKind::from_name(&state?.target))
        .unwrap_or(ModuleKind::Generated);
    module["kind"] = json!(kind.as_str());
    if let Some(source) = source {
        if source.kind == ModuleKind::Anchored {
            module["covers"] = json!(source.covers);
        }
        if !source.satisfies.is_empty() {
            module["satisfies"] = json!(source.satisfies);
        }
    }
    Ok(module)
}

/// Working-tree drift per covered file: true when its bytes are not the ones the
/// module's last landing saw. The store holds no covered bytes, so the recorded
/// content hash answers.
fn covered_drift(workspace: &Path, recorded: &Recorded) -> BTreeMap<String, bool> {
    recorded
        .coverage
        .iter()
        .map(|(path, (hash, _))| {
            let moved = std::fs::read(workspace.join(path))
                .map_or(true, |bytes| &file_hash_hex(&bytes) != hash);
            (path.clone(), moved)
        })
        .collect()
}

/// The prompt body's headings in body order, each with its level and its
/// body-normalized 1-based line.
///
/// This exists so "which body line is this heading on" is a query rather than a
/// raw file read: the whole point of the query surface is that nobody has to open
/// a prompt and count. A heading is an ATX heading, one to six `#` followed by a
/// space; nothing else in markdown names a section.
fn outline(body: &str) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for (index, line) in body.lines().enumerate() {
        let hashes = line.chars().take_while(|c| *c == '#').count();
        if hashes == 0 || hashes > 6 {
            continue;
        }
        let Some(text) = line[hashes..].strip_prefix(' ') else {
            continue;
        };
        out.push(json!({
            "level": hashes as u64,
            "line": (index + 1) as u64,
            "text": text.trim_end(),
        }));
    }
    out
}

/// A module's attribution freshness, a pure observation over committed content
/// and the current prompt body.
fn attribution_status(
    _name: &str,
    source: Option<&SourceModule>,
    state: Option<&ModuleState>,
) -> String {
    let Some(attribution) = state.and_then(|s| s.attribution.as_ref()) else {
        return "absent".to_string();
    };
    let current = source.map(|s| s.normalized_source_hash.as_str());
    if attribution.stale || current != Some(attribution.prompt_hash.as_str()) {
        "stale".to_string()
    } else {
        "fresh".to_string()
    }
}

/// The committed attribution record of a module, parsed from its record blob.
fn committed_attribution(
    store: &Store,
    state: Option<&ModuleState>,
) -> Result<Option<Attribution>> {
    let Some(attribution) = state.and_then(|s| s.attribution.as_ref()) else {
        return Ok(None);
    };
    if !has_object(store, &attribution.record) {
        return Ok(None);
    }
    let bytes = get_blob(store, &attribution.record)?;
    Ok(attribution::parse(&String::from_utf8_lossy(&bytes)))
}

/// The module's committed normalized prompt body, as the bytes the attribution
/// was proven against. Cases and the heading outline both derive from it, and so
/// does the diff a working-tree read transports claims through.
fn committed_body(store: &Store, state: Option<&ModuleState>) -> Result<Option<String>> {
    let Some(attribution) = state.and_then(|s| s.attribution.as_ref()) else {
        return Ok(None);
    };
    if !has_object(store, &attribution.prompt_hash) {
        return Ok(None);
    }
    let bytes = get_blob(store, &attribution.prompt_hash)?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// The docs payloads of the committed document: the fences of the whole prompt
/// file the module's state names, never of the file on disk.
///
/// The committed document is what the store recorded, and a docs edit that has
/// not passed through the docs record does not exist to it, so a renderer serving
/// this view shows exactly the prose a `docs-only` or module transition installed.
/// `lines` are physical lines of the committed prompt's body, which is the same
/// coordinate system the working-tree view speaks, read off different bytes.
///
/// Reading these bytes is the fence split alone. The example validation that
/// guards the door at commit time is not re-run here: the bytes already passed
/// it when they were recorded, and judging them again against a grammar that has
/// since moved would let a flag rename silently erase prose the store holds.
///
/// A state recorded before prompt objects existed names no prompt, and one whose
/// prompt object is absent from the store, is not a prompt file, or carries a
/// fence the split cannot close cannot be read: all of them serve empty docs
/// rather than guessing from the working tree.
pub(crate) fn committed_docs(
    store: &Store,
    state: Option<&ModuleState>,
) -> Result<(Vec<DocsFence>, Option<DocsFence>)> {
    let Some(prompt) = state.and_then(|s| s.prompt.as_ref()) else {
        return Ok((Vec::new(), None));
    };
    if !has_object(store, prompt) {
        return Ok((Vec::new(), None));
    }
    let bytes = get_blob(store, prompt)?;
    let text = String::from_utf8_lossy(&bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let Ok(front) = crate::source::frontmatter_text("<committed prompt>", &text) else {
        return Ok((Vec::new(), None));
    };
    let after = &text["---\n".len() + front.len()..];
    let body = after
        .strip_prefix("---\n")
        .or_else(|| after.strip_prefix("---"))
        .unwrap_or("");
    let physical = crate::source::normalize_body(body);
    let Ok(split) = crate::directive::split_docs(&physical) else {
        return Ok((Vec::new(), None));
    };
    let first_heading = outline(&physical)
        .first()
        .and_then(|heading| heading["line"].as_u64())
        .unwrap_or(physical.lines().count() as u64 + 1);
    let preamble = split
        .docs
        .first()
        .filter(|fence| u64::from(fence.line_start) < first_heading)
        .cloned();
    Ok((split.docs, preamble))
}

/// Working-tree drift per owned path: true when the bytes on disk no longer hash
/// to the committed blob. This is read at query time and never stored, so a hand
/// edit to generated source shows up as drift the moment it is made and
/// disappears the moment it is healed.
fn working_drift(
    workspace: &Path,
    store: &Store,
    state: Option<&ModuleState>,
) -> Result<BTreeMap<String, bool>> {
    let mut out: BTreeMap<String, bool> = BTreeMap::new();
    let Some(state) = state else {
        return Ok(out);
    };
    if !has_object(store, &state.output_tree) {
        return Ok(out);
    }
    for (path, (blob, _mode)) in crate::store_view::flatten_tree(store, &state.output_tree)? {
        let bytes = std::fs::read(workspace.join(&path)).ok();
        out.insert(path, code_drifted(Some(blob.as_str()), bytes.as_deref()));
    }
    Ok(out)
}

/// The provenance a reader is served for one entry: every field present, every
/// absent field spelled `unavailable` rather than zero or invented. A recorded
/// usage window is served with its structure intact (media type, log path,
/// session, and line span) because it is a reference to be priced later and not
/// a total already taken.
fn provenance_json(entry: &Entry) -> Value {
    entry.provenance.served_json()
}

/// Everything one reference's freshness verdict is derived from, gathered once so
/// every section of a module reads the same analysis the language server does.
struct Verdicts<'a> {
    record_stale: bool,
    prompt_drifted: bool,
    pending_body: &'a str,
    code_bytes: BTreeMap<String, Vec<u8>>,
    drift: &'a BTreeMap<String, bool>,
}

impl Verdicts<'_> {
    fn of(&self, entry: &Entry) -> attribution::ReferenceStatus {
        let code_drift = entry
            .file
            .as_ref()
            .and_then(|file| self.drift.get(file).copied())
            .unwrap_or(false);
        let bytes = entry
            .file
            .as_ref()
            .and_then(|file| self.code_bytes.get(file))
            .map(Vec::as_slice);
        entry_reference_status(
            entry,
            self.record_stale,
            self.prompt_drifted,
            code_drift,
            bytes,
            self.pending_body,
        )
    }
}

/// Whether the prompt on disk is no longer the prompt the record was proven
/// against. A module with no record and a prompt that cannot be read claim
/// nothing, exactly as the language server claims nothing.
fn prompt_drifted(source: Option<&SourceModule>, state: Option<&ModuleState>) -> bool {
    let Some(attribution) = state.and_then(|s| s.attribution.as_ref()) else {
        return false;
    };
    match source {
        Some(source) => source.normalized_source_hash != attribution.prompt_hash,
        None => false,
    }
}

/// The working-tree bytes of every owned path, which is the evidence a
/// self-affirming reference is judged against.
fn working_bytes(
    workspace: &Path,
    store: &Store,
    state: Option<&ModuleState>,
) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut out: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let Some(state) = state else {
        return Ok(out);
    };
    if !has_object(store, &state.output_tree) {
        return Ok(out);
    }
    for path in crate::store_view::flatten_tree(store, &state.output_tree)?.into_keys() {
        if let Ok(bytes) = std::fs::read(workspace.join(&path)) {
            out.insert(path, bytes);
        }
    }
    Ok(out)
}

/// One docs payload as a reader is served it. `lines` are PHYSICAL prompt-body
/// lines, the one place physical coordinates appear in the document, because docs
/// fences are excluded from the semantic body every other coordinate speaks in.
fn docs_json(fence: &DocsFence) -> Value {
    json!({
        "attrs": fence.attrs,
        "body": fence.body,
        "directive": fence.directive,
        "lines": [fence.line_start, fence.line_end],
    })
}

/// The docs payloads whose fence sits inside one section's semantic line range,
/// in physical order. A preamble fence stands before every section and belongs to
/// none of them.
fn section_docs(docs: &[DocsFence], start: u32, end: u32) -> Vec<Value> {
    docs.iter()
        .filter(|fence| fence.anchor >= start && fence.anchor <= end)
        .map(docs_json)
        .collect()
}

/// One file reference inside a section. `claim` says whether `lines` bounds the
/// claim or merely samples it, so a consumer never has to guess.
fn file_json(entry: &Entry, head: &Value, working_tree: bool) -> Value {
    let path = entry.file.clone().unwrap_or_default();
    let claim = if entry.whole_file { "whole" } else { "range" };
    if working_tree {
        return json!({
            "claim": claim,
            "lines": [entry.line_start, entry.line_end],
            "path": path,
            "workingTree": true,
        });
    }
    json!({
        "claim": claim,
        "head": head,
        "lines": [entry.line_start, entry.line_end],
        "path": path,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_sections(
    head: Option<&str>,
    module: &str,
    prompt_path: Option<&str>,
    record: Option<&Attribution>,
    stale: bool,
    cases: &[DirectiveCase],
    docs: &[DocsFence],
    verdicts: &Verdicts,
) -> Vec<Value> {
    let head_v = head
        .map(|h| Value::String(h.to_string()))
        .unwrap_or(Value::Null);
    let entries: &[Entry] = record.map(|r| r.entries.as_slice()).unwrap_or(&[]);
    let mut covered: Vec<bool> = vec![false; cases.len()];
    let mut sections: Vec<(u32, u32, Value)> = Vec::new();

    for entry in entries {
        let (start, end) = (entry.prompt_start, entry.prompt_end);
        let mut section_cases: Vec<Value> = Vec::new();
        for (idx, case) in cases.iter().enumerate() {
            if ranges_intersect(case.line_start, case.line_end, start, end) {
                covered[idx] = true;
                section_cases.push(case_json(case));
            }
        }
        section_cases.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        let files = match &entry.file {
            Some(_) => vec![file_json(entry, &head_v, false)],
            None => Vec::new(),
        };
        let reference = verdicts.of(entry);
        sections.push((
            start,
            end,
            json!({
                "associationStale": stale,
                "cases": section_cases,
                "direction": entry.direction.as_str(),
                "docs": section_docs(docs, start, end),
                "files": files,
                "head": head_v,
                "law": entry.file.is_none(),
                "lines": [start, end],
                "module": module,
                "note": entry.note,
                "promptPath": prompt_path,
                "provenance": provenance_json(entry),
                "referenceStatus": reference.as_str(),
                "staleEndpoints": reference.endpoints,
            }),
        ));
    }

    for (idx, case) in cases.iter().enumerate() {
        if covered[idx] {
            continue;
        }
        let reference = reference_status(stale, false, false);
        sections.push((
            case.line_start,
            case.line_end,
            json!({
                "associationStale": stale,
                "cases": [case_json(case)],
                "direction": Direction::default().as_str(),
                "docs": section_docs(docs, case.line_start, case.line_end),
                "files": [],
                "head": head_v,
                "law": false,
                "lines": [case.line_start, case.line_end],
                "module": module,
                "note": "",
                "promptPath": prompt_path,
                "provenance": provenance_json(&Entry::default()),
                "referenceStatus": reference.as_str(),
                "staleEndpoints": reference.endpoints,
            }),
        ));
    }

    sections.sort_by_key(|section| (section.0, section.1));
    sections.into_iter().map(|(_, _, v)| v).collect()
}

/// The heading blocks of a normalized prompt body, in body order: the preamble
/// before the first `## ` heading, then one block per heading running to the
/// line before the next. A body with no heading is one block. This is what a
/// section is when the enumeration comes from the prompt itself rather than from
/// a committed attribution record, so a heading added in the working tree is a
/// section the moment it is typed.
fn body_blocks(body: &str) -> Vec<(u32, u32)> {
    let lines: Vec<&str> = body.lines().collect();
    let total = lines.len() as u32;
    if total == 0 {
        return Vec::new();
    }
    let starts: Vec<u32> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("## "))
        .map(|(index, _)| (index + 1) as u32)
        .collect();
    let mut blocks: Vec<(u32, u32)> = Vec::new();
    let first = starts.first().copied().unwrap_or(total + 1);
    if first > 1 {
        blocks.push((1, first - 1));
    }
    for (index, start) in starts.iter().enumerate() {
        let end = starts.get(index + 1).map(|next| next - 1).unwrap_or(total);
        blocks.push((*start, end));
    }
    blocks
}

/// Sections enumerated from the on-disk prompt body, with file associations
/// transported rather than re-derived.
///
/// Each block carries the working-tree cases whose range it contains, so a
/// section typed a moment ago is a section. Its files come from the committed
/// map's claims transported through the committed-to-pending prompt diff, the same
/// deterministic transport `add` uses, and a claim only lands in the block that
/// contains the range the transport proved. A claim the transport could not carry
/// serves no files at all and marks its block `associationUnproven: true`, located
/// at the last line the diff proves survived at or before it.
///
/// What this deliberately does not do is attach files by range arithmetic over the
/// re-anchored body. An overlap that happens to exist between a stale recorded
/// range and a shifted block is not a claim anybody made, and serving it as one
/// would invent a mapping: that is exactly how a view once attached a watcher's
/// file to an `init` section after the ranges moved underneath it.
#[allow(clippy::too_many_arguments)]
fn build_working_tree_sections(
    module: &str,
    prompt_path: Option<&str>,
    committed_body: &str,
    body: &str,
    record: Option<&Attribution>,
    stale: bool,
    cases: &[DirectiveCase],
    docs: &[DocsFence],
    verdicts: &Verdicts,
) -> Vec<Value> {
    let entries: &[Entry] = record.map(|r| r.entries.as_slice()).unwrap_or(&[]);
    let map = line_map(committed_body, body);
    let body_lines = body.lines().count() as u32;
    let carried: Vec<(&Entry, Transported)> = entries
        .iter()
        .map(|entry| {
            if entry.whole_prompt {
                return (entry, Transported::Proven(Range::new(1, body_lines.max(1))));
            }
            let range = Range::new(entry.prompt_start, entry.prompt_end);
            (entry, transport_range(&map, range))
        })
        .collect();

    let mut sections: Vec<Value> = Vec::new();
    for (start, end) in body_blocks(body) {
        let mut section_cases: Vec<Value> = cases
            .iter()
            .filter(|case| ranges_intersect(case.line_start, case.line_end, start, end))
            .map(case_json)
            .collect();
        section_cases.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));

        let proven: Vec<&Entry> = carried
            .iter()
            .filter(|(entry, outcome)| match outcome.proven() {
                Some(range) => entry.whole_prompt || (range.start >= start && range.end <= end),
                None => false,
            })
            .map(|(entry, _)| *entry)
            .collect();
        let unproven = carried.iter().any(|(_, outcome)| match outcome {
            Transported::Unproven { anchor, .. } => anchor
                .map(|line| line >= start && line <= end)
                .unwrap_or(false),
            Transported::Proven(_) => false,
        });

        let mut files: Vec<(String, u32, Value)> = if unproven {
            Vec::new()
        } else {
            proven
                .iter()
                .filter_map(|entry| {
                    entry.file.as_ref().map(|file| {
                        (
                            file.clone(),
                            entry.line_start,
                            file_json(entry, &Value::Null, true),
                        )
                    })
                })
                .collect()
        };
        files.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        let files: Vec<Value> = files.into_iter().map(|(_, _, value)| value).collect();

        let reference = match proven.iter().find(|entry| verdicts.of(entry).stale) {
            Some(entry) => verdicts.of(entry),
            None => reference_status(stale, false, false),
        };
        let law = !proven.is_empty() && proven.iter().all(|entry| entry.file.is_none());
        let fallback = Entry::default();
        let representative = proven.first().copied().unwrap_or(&fallback);

        sections.push(json!({
            "associationStale": stale,
            "associationUnproven": unproven,
            "cases": section_cases,
            "direction": representative.direction.as_str(),
            "docs": section_docs(docs, start, end),
            "files": files,
            "law": law,
            "lines": [start, end],
            "module": module,
            "note": representative.note,
            "promptPath": prompt_path,
            "provenance": provenance_json(representative),
            "referenceStatus": reference.as_str(),
            "staleEndpoints": reference.endpoints,
            "workingTree": true,
        }));
    }

    sections
}

fn case_json(case: &DirectiveCase) -> Value {
    json!({
        "expect": case.expect,
        "given": case.given,
        "lines": [case.line_start, case.line_end],
        "name": case.name,
    })
}

fn ranges_intersect(a_start: u32, a_end: u32, b_start: u32, b_end: u32) -> bool {
    a_start <= b_end && b_start <= a_end
}

/// The line count of every file a served section may name.
///
/// A whole-file claim is resolved against the bytes the reader serves: the
/// committed blob for a committed read, the working-tree file for a working-tree
/// read. A file the reader cannot read, or holds only a stand-in for,
/// contributes nothing, so the claim keeps its recorded bounds rather than being
/// handed invented ones.
fn served_file_lines(
    workspace: &Path,
    store: &Store,
    state: Option<&ModuleState>,
    working_tree: bool,
    stand_ins: &BTreeSet<String>,
) -> Result<BTreeMap<String, u32>> {
    let mut out: BTreeMap<String, u32> = BTreeMap::new();
    let Some(state) = state else {
        return Ok(out);
    };
    if !has_object(store, &state.output_tree) {
        return Ok(out);
    }
    for (path, (blob, _mode)) in crate::store_view::flatten_tree(store, &state.output_tree)? {
        if stand_ins.contains(&path) {
            continue;
        }
        let committed = get_blob(store, &blob)?;
        let bytes = if working_tree {
            std::fs::read(workspace.join(&path)).unwrap_or(committed)
        } else {
            committed
        };
        out.insert(path, String::from_utf8_lossy(&bytes).lines().count() as u32);
    }
    Ok(out)
}

/// The module's owned output paths, sorted.
fn owned_files(store: &Store, state: Option<&ModuleState>) -> Result<Vec<String>> {
    let Some(state) = state else {
        return Ok(Vec::new());
    };
    if !has_object(store, &state.output_tree) {
        return Ok(Vec::new());
    }
    let mut paths: Vec<String> = crate::store_view::flatten_tree(store, &state.output_tree)?
        .into_keys()
        .collect();
    paths.sort();
    Ok(paths)
}

/// The causal history reachable from head, oldest first, each entry carrying its
/// validated usage or null.
fn build_history(
    store: &Store,
    head: Option<&str>,
    usage_by_receipt: &BTreeMap<String, Value>,
) -> Result<Vec<Value>> {
    let Some(head) = head else {
        return Ok(Vec::new());
    };
    let mut entries: Vec<Value> = Vec::new();
    for event in causal_order(store, head)? {
        let transition_id = event_transition(store, &event)?;
        let transition = get_json(store, &transition_id, ObjectKind::Transition)?;
        let receipt = transition["receipt"].as_str().unwrap_or_default();
        let usage = usage_by_receipt
            .get(receipt)
            .cloned()
            .unwrap_or(Value::Null);
        let kind = transition["kind"].as_str();
        entries.push(json!({
            "kind": kind,
            "module": transition["module"],
            "outcome": kind.unwrap_or("installed"),
            "receipt": receipt,
            "target": transition["target"],
            "transition": transition_id,
            "usage": usage,
        }));
    }
    Ok(entries)
}

/// A map from a transition's semantic receipt hash to the validated usage a full
/// receipt reported. Absent telemetry is never fabricated, so only receipts with
/// a real usage block appear here; everything else reads as null.
fn usage_index(store: &Store) -> Result<BTreeMap<String, Value>> {
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    for name in store.names()? {
        let Ok((kind, payload)) = get_object(store, &name) else {
            continue;
        };
        if kind != ObjectKind::Receipt {
            continue;
        }
        let Ok(receipt) = parse_receipt(&payload) else {
            continue;
        };
        let usage = &receipt.reported["usage"];
        if !usage.is_object() {
            continue;
        }
        let normalized = json!({
            "cacheRead": usage.get("cacheRead").cloned().unwrap_or(Value::Null),
            "input": usage.get("input").cloned().unwrap_or(Value::Null),
            "model": usage.get("model").cloned().unwrap_or(Value::Null),
            "output": usage.get("output").cloned().unwrap_or(Value::Null),
        });
        out.insert(receipt_semantic_hash(&receipt), normalized);
    }
    Ok(out)
}
