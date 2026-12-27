use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{json, Value};

use crate::amend::{line_count, sentence_diff};
use crate::compile::head_states;
use crate::digest::inline;
use crate::disk;
use crate::event_store::links::{self, EventLookup};
use crate::kinds::{self, ModuleKind};
use crate::landing::reanchored;
use crate::proposals;
use crate::source::SourceModule;
use crate::store_view::ObjectSource as _;
use crate::workspace::covered_files;

const RANGE_LIMIT: usize = 20;
const SENTENCE_CHARS: usize = 80;
const SENT_OPS: &str = "module, ops and promptEventIds";
const SENT_FROM_TREE: &str = "module, fromWorkingTree: true and promptEventIds";

type Lines = Vec<(u32, u32)>;

pub struct Drafted<'a> {
    pub workspace: &'a Path,
    pub source: &'a SourceModule,
    pub base: &'a str,
    pub result: &'a str,
    pub ops: &'a Value,
    pub attribution: &'a [Value],
    pub prompt_ids: &'a [String],
    pub proposal: &'a str,
    pub from_tree: bool,
}

fn collapsed(text: &str) -> String {
    text.split_whitespace().collect::<Vec<&str>>().join(" ")
}

fn claimable(drafted: &Drafted) -> Option<Vec<(Value, String)>> {
    let added: BTreeSet<String> = sentence_diff(drafted.base, drafted.result)
        .added
        .into_iter()
        .collect();
    let statements = kinds::statements(&drafted.source.path, drafted.result).ok()?;
    let modified = |text: &str| {
        drafted
            .ops
            .as_array()?
            .iter()
            .filter(|op| op["op"] == "modify-sentence")
            .find(|op| op["text"].as_str().map(collapsed).as_deref() == Some(text))
            .map(|op| op["sentence"].clone())
    };
    let sentences: Vec<(Value, String)> = statements
        .iter()
        .map(|statement| (statement, collapsed(&statement.text)))
        .filter(|(_, text)| added.contains(text))
        .map(|(statement, text)| {
            let sentence = modified(&text)
                .unwrap_or_else(|| json!({"promptLines": [statement.lines.0, statement.lines.1]}));
            (sentence, text)
        })
        .collect();
    (!sentences.is_empty()).then_some(sentences)
}

fn workspace_path(root: &Path, path: &str) -> String {
    let given = Path::new(path);
    if given.is_absolute() {
        if let (Ok(file), Ok(root)) = (std::fs::canonicalize(given), std::fs::canonicalize(root)) {
            if let Ok(inside) = file.strip_prefix(root) {
                return inside.to_string_lossy().into_owned();
            }
        }
    }
    path.to_string()
}

fn edited_files(drafted: &Drafted) -> BTreeSet<String> {
    match links::lookup(drafted.workspace, drafted.prompt_ids) {
        Ok(EventLookup::Known(events)) => events
            .iter()
            .flat_map(|event| event.edited_paths.iter())
            .map(|path| workspace_path(drafted.workspace, path))
            .collect(),
        _ => BTreeSet::new(),
    }
}

fn whole(bytes: &[u8]) -> Lines {
    let count = u32::try_from(line_count(bytes)).unwrap_or(u32::MAX);
    if count == 0 {
        Vec::new()
    } else {
        vec![(1, count)]
    }
}

fn unexplained_since_landing(
    drafted: &Drafted,
    files: &BTreeMap<String, Vec<u8>>,
) -> Option<BTreeMap<String, Lines>> {
    let store = disk::open(drafted.workspace);
    let states = head_states(&store, store.head().ok()?.as_deref()).ok()?;
    let recorded = kinds::recorded(
        &store,
        &states,
        ModuleKind::Anchored,
        &drafted.source.module,
    )
    .ok()?;
    let Some(recorded) = recorded else {
        return Some(
            files
                .iter()
                .map(|(path, bytes)| (path.clone(), whole(bytes)))
                .collect(),
        );
    };
    let observed =
        kinds::observe(&store, &drafted.source.path, drafted.base, files, &recorded).ok()?;
    Some(
        observed
            .unexplained
            .into_iter()
            .map(|(path, marks)| {
                let runs = marks
                    .into_iter()
                    .flat_map(|mark| match mark {
                        Some(run) => vec![run],
                        None => files.get(&path).map_or_else(Vec::new, |bytes| whole(bytes)),
                    })
                    .collect();
                (path, runs)
            })
            .collect(),
    )
}

fn claims_of(attribution: &Value) -> Vec<Value> {
    attribution.as_array().cloned().unwrap_or_default()
}

fn pending_claims(drafted: &Drafted, edited: &BTreeSet<String>) -> Vec<Value> {
    let Ok(open) = proposals::load(drafted.workspace, Some(&drafted.source.module)) else {
        return Vec::new();
    };
    open.iter()
        .filter(|proposal| proposal.is_open() && proposal.id != drafted.proposal)
        .flat_map(|proposal| {
            let mut claims = claims_of(&proposal.draft["attribution"]);
            claims.retain(|claim| {
                claim["path"]
                    .as_str()
                    .is_some_and(|path| edited.contains(path))
            });
            reanchored(
                drafted.workspace,
                proposal,
                &proposal.result,
                claims.clone(),
            )
            .unwrap_or(claims)
        })
        .collect()
}

fn line_pair(value: &Value) -> Option<(u32, u32)> {
    let pair = value.as_array()?;
    let line = |at: usize| {
        pair.get(at)?
            .as_u64()
            .and_then(|line| u32::try_from(line).ok())
    };
    Some((line(0)?, line(1)?))
}

fn without(runs: Lines, claimed: (u32, u32)) -> Lines {
    let (first, last) = claimed;
    runs.into_iter()
        .flat_map(|(start, end)| {
            if last < start || end < first {
                return vec![(start, end)];
            }
            let mut kept = Vec::new();
            if start < first {
                kept.push((start, first - 1));
            }
            if last < end {
                kept.push((last + 1, end));
            }
            kept
        })
        .collect()
}

fn unnamed(mut runs: Lines, path: &str, claims: &[Value]) -> Lines {
    for claim in claims.iter().filter(|claim| claim["path"] == path) {
        match line_pair(&claim["lines"]) {
            Some(claimed) => runs = without(runs, claimed),
            None => return Vec::new(),
        }
    }
    runs
}

fn uncovered(drafted: &Drafted) -> Option<Vec<(String, (u32, u32))>> {
    let edited = edited_files(drafted);
    if edited.is_empty() {
        return None;
    }
    let files = covered_files(drafted.workspace, &drafted.source.covers).ok()?;
    if !edited.iter().any(|path| files.contains_key(path)) {
        return None;
    }
    let mut claims = drafted.attribution.to_vec();
    claims.extend(pending_claims(drafted, &edited));
    let ranges: Vec<(String, (u32, u32))> = unexplained_since_landing(drafted, &files)?
        .into_iter()
        .filter(|(path, _)| edited.contains(path))
        .flat_map(|(path, runs)| {
            unnamed(runs, &path, &claims)
                .into_iter()
                .map(move |run| (path.clone(), run))
        })
        .take(RANGE_LIMIT)
        .collect();
    (!ranges.is_empty()).then_some(ranges)
}

fn hint(sentences: &[(Value, String)], from_tree: bool) -> String {
    let resent = if from_tree { SENT_FROM_TREE } else { SENT_OPS };
    let hint = format!("these changed lines have no claim: send this call again with the same {resent} plus the attribution below, which replaces this draft instead of adding one; keep only the lines a sentence really implements, and send nothing more when none does");
    if sentences.len() < 2 {
        return hint;
    }
    let listed: Vec<String> = sentences
        .iter()
        .map(|(sentence, text)| format!("{sentence} is \"{}\"", inline(text, SENTENCE_CHARS)))
        .collect();
    format!(
        "{hint}. Give each range the sentence it implements: {}",
        listed.join("; ")
    )
}

pub fn unclaimed(drafted: &Drafted) -> Option<Value> {
    if drafted.source.kind != ModuleKind::Anchored {
        return None;
    }
    let sentences = claimable(drafted)?;
    let ranges = uncovered(drafted)?;
    let skeleton: Vec<Value> = ranges
        .iter()
        .map(|(path, (first, last))| {
            json!({"sentence": sentences[0].0, "path": path, "lines": [first, last]})
        })
        .collect();
    let listed: Vec<Value> = ranges
        .iter()
        .map(|(path, (first, last))| json!({"path": path, "lines": [first, last]}))
        .collect();
    Some(
        json!({"unclaimed": listed, "hint": hint(&sentences, drafted.from_tree), "attribution": skeleton}),
    )
}
