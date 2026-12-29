//! What an editor is shown beyond recorded references: drift findings and
//! verdicts awaiting a direction at the lines they name, the sentence behind a
//! covered line and why it says what it says, the open proposals of a prompt,
//! and the person's approval of one.
//!
//! Everything here but the approval reads. The approval goes through the one
//! decision surface every editor shares, which runs every presence bar that
//! applies to it and refuses in its own words. It carries the fingerprint of
//! what its lens showed, so only that can be approved.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use napl_store::store_hash::ObjectKind;
use napl_store::store_merge::{atoms_of, sentences_of};
use serde_json::{json, Value};

use crate::amend::Rebase;
use crate::digest::inline;
use crate::disk::{self, Store};
use crate::objects::event_transition;
use crate::porcelain::causal_order;
use crate::proposals::{self, Proposal, APPROVED, CONFLICT, PROPOSED};
use crate::review::{self, surfaces, Probe};
use crate::store_view::{get_blob, get_json, ObjectSource};
use crate::textdiff::{diff_lines, Edit};
use crate::{drift, kinds, records, verdicts};

/// The editor command that approves a proposal.
pub const APPROVE_COMMAND: &str = "napl.approve";

const SURFACE: &str = "ide";
const INFORMATION: u64 = 3;
const WARNING: u64 = 2;
const TITLE_CHARS: usize = 80;
const INVALID_PARAMS: i64 = -32602;
const REQUEST_FAILED: i64 = -32803;

/// The finding type of byte drift, the one that informs rather than warns.
pub const BYTE: &str = "byte";
/// The finding type of a claim whose lines can no longer be followed.
pub const STALE_REF: &str = "stale-ref";
/// The code of a standing semantic verdict that waits for a person's direction.
pub const SEMANTIC: &str = "semantic-drift";

/// One drift finding placed on the lines of one workspace-relative document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    pub path: String,
    pub module: String,
    pub code: String,
    pub severity: u64,
    pub start: u32,
    pub end: u32,
    pub message: String,
}

fn sentence_message(finding: &Value, module: &str) -> String {
    let sentence = finding["sentence"].as_str();
    match finding["type"].as_str().unwrap_or_default() {
        BYTE => format!("byte drift: this file is not what module {module} last recorded"),
        STALE_REF => format!(
            "stale reference: {} no longer matches these lines",
            sentence.map_or_else(|| format!("a claim of module {module}"), |named| format!("the claim of {named}"))
        ),
        "orphan-sentence" => format!(
            "orphan sentence: no covered code of module {module} answers {}",
            sentence.unwrap_or("this sentence")
        ),
        "uncovered-change" => finding["deleted"].as_u64().map_or_else(
            || format!("uncovered change: these lines changed and no claim landed on module {module} explains them"),
            |count| format!("uncovered change: lines removed here: {count}, and no claim landed on module {module} explains it"),
        ),
        "satisfies-stale" => format!(
            "satisfied section moved: module {module} last landed against an earlier text of {}",
            sentence.unwrap_or("this section")
        ),
        other => format!("{other}: module {module}"),
    }
}

fn mark(finding: &Value, module: &str, path: &str, lines: (u32, u32)) -> Mark {
    let level = finding["level"].as_str().unwrap_or_default();
    Mark {
        path: path.to_string(),
        module: module.to_string(),
        code: finding["type"].as_str().unwrap_or_default().to_string(),
        severity: if level == "d0" { INFORMATION } else { WARNING },
        start: lines.0,
        end: lines.1,
        message: sentence_message(finding, module),
    }
}

fn sentence_lines(workspace: &Path, prompt: &str, sentence: &str) -> Option<(u32, u32)> {
    let reference = sentence.split_once('#')?.1;
    let text = std::fs::read_to_string(workspace.join(prompt)).ok()?;
    kinds::statements(prompt, &text)
        .ok()?
        .into_iter()
        .find(|statement| statement.reference == reference)
        .map(|statement| statement.lines)
}

/// Each standing verdict awaiting a direction, on the sentence it judged and on
/// the lines that claim it.
fn verdict_marks(workspace: &Path, prompts: &BTreeMap<String, String>) -> Vec<Mark> {
    let waiting = verdicts::standing(workspace).unwrap_or_default();
    let mut marks: Vec<Mark> = Vec::new();
    for one in waiting.iter().filter(|one| one.is_awaiting()) {
        let judged = &one.judged;
        let message = format!(
            "semantic drift: a judge says {} for {}; decide in napl review",
            one.verdict, judged.sentence
        );
        let mark = |path: &str, lines: (u32, u32)| Mark {
            path: path.to_string(),
            module: judged.module.clone(),
            code: SEMANTIC.to_string(),
            severity: WARNING,
            start: lines.0,
            end: lines.1,
            message: message.clone(),
        };
        let prompt = prompts.get(&judged.module);
        if let Some(prompt) = prompt {
            if let Some(lines) = sentence_lines(workspace, prompt, &judged.sentence) {
                marks.push(mark(prompt, lines));
            }
        }
        marks.extend(
            judged
                .code
                .iter()
                .map(|range| mark(&range.path, (range.first, range.last))),
        );
    }
    marks
}

/// Every finding of a workspace as marks: the D0 and D1 findings of the drift
/// report, a stale reference on the claimed lines and on the sentence that
/// claims them, and each verdict awaiting a direction.
pub fn drift_marks(workspace: &Path, prompts: &BTreeMap<String, String>) -> Vec<Mark> {
    let mut marks = reference_marks(workspace, prompts);
    marks.extend(verdict_marks(workspace, prompts));
    marks
}

fn reference_marks(workspace: &Path, prompts: &BTreeMap<String, String>) -> Vec<Mark> {
    let Ok(report) = drift::report(workspace) else {
        return Vec::new();
    };
    let mut marks: Vec<Mark> = Vec::new();
    for finding in report["findings"].as_array().into_iter().flatten() {
        let module = finding["module"].as_str().unwrap_or_default();
        let prompt = prompts.get(module);
        let Some(path) = finding["path"].as_str().or(prompt.map(String::as_str)) else {
            continue;
        };
        let line = |at: usize| {
            finding["lines"][at]
                .as_u64()
                .and_then(|line| u32::try_from(line).ok())
                .unwrap_or(1)
        };
        marks.push(mark(finding, module, path, (line(0), line(1))));
        if finding["type"] != json!(STALE_REF) {
            continue;
        }
        let sentence = finding["sentence"].as_str().unwrap_or_default();
        if let Some(prompt) = prompt {
            if let Some(lines) = sentence_lines(workspace, prompt, sentence) {
                marks.push(mark(finding, module, prompt, lines));
            }
        }
    }
    marks
}

/// The claims on a covered file as its lines stand now, or `None` when no
/// committed anchored module covers it.
pub fn covered_claims(workspace: &Path, file: &str) -> Option<Vec<Value>> {
    let store = disk::open(workspace);
    let blame = kinds::blame(workspace, &store, file).ok().flatten()?;
    Some(blame["claims"].as_array().cloned().unwrap_or_default())
}

/// The claims whose lines hold `line`.
pub fn claims_at(claims: &[Value], line: u32) -> Vec<&Value> {
    let line = u64::from(line);
    claims
        .iter()
        .filter(|claim| {
            let lines = &claim["lines"];
            lines == &json!("file")
                || lines[0].as_u64().is_some_and(|first| first <= line)
                    && lines[1].as_u64().is_some_and(|last| line <= last)
        })
        .collect()
}

fn statement_texts(store: &Store, name: &str) -> BTreeSet<String> {
    get_blob(store, name)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| kinds::statements("prompt", &text).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|statement| statement.text)
        .collect()
}

fn transition_order(store: &Store) -> BTreeMap<String, usize> {
    let Ok(Some(head)) = store.head() else {
        return BTreeMap::new();
    };
    causal_order(store, &head)
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .filter_map(|(rank, event)| Some((event_transition(store, &event).ok()?, rank)))
        .collect()
}

fn decided(store: &Store, record: &Value, object: &str) -> Vec<String> {
    record["decisions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|name| get_json(store, name.as_str()?, ObjectKind::Decision).ok())
        .filter(|decision| decision["subject"]["id"].as_str() == Some(object))
        .map(|decision| {
            format!(
                "{} by {} ({})",
                decision["outcome"].as_str().unwrap_or("decided"),
                decision["principal"]
                    .as_str()
                    .unwrap_or("an unnamed principal"),
                decision["surface"].as_str().unwrap_or("unknown surface")
            )
        })
        .collect()
}

/// Why a module says `text`: the rationale and the decisions of the latest
/// landed proposal that wrote it.
fn why(store: &Store, module: &str, text: &str) -> Vec<String> {
    let order = transition_order(store);
    let mut recorded = records::provenance(store);
    recorded.sort_by_key(|(transition, _)| order.get(transition).copied());
    for (_, record) in recorded.iter().rev() {
        for object in record["proposals"].as_array().into_iter().flatten() {
            let object = object.as_str().unwrap_or_default();
            let Ok(payload) = get_json(store, object, ObjectKind::Proposal) else {
                continue;
            };
            if payload["module"].as_str() != Some(module) {
                continue;
            }
            let base = statement_texts(store, payload["basePrompt"].as_str().unwrap_or_default());
            let result =
                statement_texts(store, payload["resultPrompt"].as_str().unwrap_or_default());
            if base.contains(text) || !result.contains(text) {
                continue;
            }
            let rationale = payload["rationale"]
                .as_str()
                .unwrap_or("no recorded reason");
            let mut lines = vec![format!("why: {rationale}")];
            lines.extend(decided(store, record, object));
            return lines;
        }
    }
    vec!["why: no recorded reason".to_string()]
}

/// The hover text of the claims on one covered line: each sentence, where it
/// sits, and why the module says it.
pub fn covered_hover(workspace: &Path, claims: &[&Value]) -> Vec<String> {
    let store = disk::open(workspace);
    let mut lines: Vec<String> = Vec::new();
    for claim in claims {
        let text = claim["text"].as_str().unwrap_or_default();
        lines.push(text.to_string());
        lines.push(format!(
            "{}:{}-{} - {}",
            claim["promptPath"].as_str().unwrap_or_default(),
            claim["promptLines"][0],
            claim["promptLines"][1],
            claim["sentence"].as_str().unwrap_or_default()
        ));
        lines.extend(why(
            &store,
            claim["module"].as_str().unwrap_or_default(),
            text,
        ));
    }
    lines
}

fn lens(command: &str, title: String, arguments: Vec<Value>) -> Value {
    json!({
        "command": {"arguments": arguments, "command": command, "title": title},
        "range": {
            "end": {"character": 0, "line": 0},
            "start": {"character": 0, "line": 0}
        }
    })
}

fn document_sentences(text: &str) -> Vec<String> {
    atoms_of(text)
        .iter()
        .flat_map(|atom| sentences_of(&atom.text))
        .map(|sentence| sentence.split_whitespace().collect::<Vec<&str>>().join(" "))
        .filter(|sentence| !sentence.is_empty())
        .collect()
}

/// The sentences added, changed and removed between two texts of a prompt. A
/// sentence that took the place of another is a change of it.
fn sentence_changes(before: &str, after: &str) -> Value {
    let (before, after) = (document_sentences(before), document_sentences(after));
    let (mut added, mut changed, mut removed) = (Vec::new(), Vec::new(), Vec::new());
    let (mut gone, mut came): (Vec<&str>, Vec<&str>) = (Vec::new(), Vec::new());
    let edits = diff_lines(&before, &after);
    for edit in edits.iter().map(Some).chain([None]) {
        match edit {
            Some(Edit::Delete(at)) => gone.push(&before[*at]),
            Some(Edit::Insert(at)) => came.push(&after[*at]),
            Some(Edit::Keep(..)) | None => {
                let paired = gone.len().min(came.len());
                changed.extend(gone.iter().zip(&came).map(|(from, to)| {
                    json!({"from": surfaces::legible(from), "to": surfaces::legible(to)})
                }));
                removed.extend(gone.drain(..).skip(paired).map(surfaces::legible));
                added.extend(came.drain(..).skip(paired).map(surfaces::legible));
            }
        }
    }
    json!({"added": added, "changed": changed, "removed": removed})
}

/// What an approve command carries: what a client shows before approving, and
/// the fingerprint it sends back.
fn approval_arguments(workspace: &Path, proposal: &Proposal, uri: &str, shown: String) -> Value {
    let (before, after) = match (&proposal.current, &proposal.rebase) {
        (Some(current), Rebase::Clean { text, .. }) if text != current => (current, text),
        _ => (&proposal.base, &proposal.result),
    };
    let mut arguments = sentence_changes(before, after);
    arguments["module"] = json!(surfaces::legible(&proposal.module));
    arguments["note"] = json!(surfaces::lens_note(workspace, proposal));
    arguments["proposal"] = json!(proposal.id);
    arguments["rationale"] = json!(surfaces::legible(&proposal.summary()));
    arguments["shown"] = json!(shown);
    arguments["uri"] = json!(uri);
    arguments
}

/// One lens per open proposal of a module, at the head of its prompt. A
/// proposal waiting for this person carries the approval command.
pub fn proposal_lenses(workspace: &Path, module: &str, uri: &str) -> Vec<Value> {
    proposals::load(workspace, Some(module))
        .unwrap_or_default()
        .iter()
        .filter_map(|proposal| {
            let id = &proposal.id;
            match proposal.state {
                PROPOSED => Some(match surfaces::shown_as(workspace, proposal) {
                    Some(shown) => lens(
                        APPROVE_COMMAND,
                        format!(
                            "Approve proposal {id}: {}",
                            inline(&proposal.summary(), TITLE_CHARS)
                        ),
                        vec![approval_arguments(workspace, proposal, uri, shown)],
                    ),
                    None => lens(
                        "",
                        format!("Proposal {id} has your approval and waits for another approver"),
                        Vec::new(),
                    ),
                }),
                APPROVED => Some(lens(
                    "",
                    format!("Proposal {id} is approved and waits for its code"),
                    Vec::new(),
                )),
                CONFLICT => Some(lens(
                    "",
                    format!("Proposal {id} conflicts with the current prompt"),
                    Vec::new(),
                )),
                _ => None,
            }
        })
        .collect()
}

/// The document an approval command names, so the workspace can be found.
pub fn approval_uri(params: &Value) -> Option<&str> {
    params["arguments"][0]["uri"].as_str()
}

/// Approve the proposal an editor command names, as its lens showed it, through
/// the shared decision surface, which probes this process unless a presence is
/// given. A refusal is returned as a protocol error code and its detail.
pub fn approve(
    workspace: Option<&Path>,
    params: &Value,
    presence: Option<&Probe>,
) -> std::result::Result<Value, (i64, String)> {
    if params["command"].as_str() != Some(APPROVE_COMMAND) {
        return Err((
            INVALID_PARAMS,
            format!("the only command is {APPROVE_COMMAND}"),
        ));
    }
    let (Some(workspace), Some(proposal)) =
        (workspace, params["arguments"][0]["proposal"].as_str())
    else {
        return Err((
            INVALID_PARAMS,
            format!("{APPROVE_COMMAND} takes a proposal id and a document inside a workspace"),
        ));
    };
    if let Some(skew) = crate::requires::range_refusal(workspace) {
        return Err((
            REQUEST_FAILED,
            format!("unsupported-version: {}", skew.detail),
        ));
    }
    let Some(shown) = params["arguments"][0]["shown"].as_str() else {
        return Err((
            REQUEST_FAILED,
            "review-refused (not-shown): the approval does not say what was shown; use the approve lens"
                .to_string(),
        ));
    };
    let presence = presence
        .cloned()
        .unwrap_or_else(|| review::probe(workspace));
    let decided = surfaces::decide_shown(
        workspace,
        proposal,
        Some(shown),
        true,
        SURFACE,
        presence,
        None,
    );
    decided.map_err(|refused| (REQUEST_FAILED, refused.detail))
}
