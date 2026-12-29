use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{json, Map, Value};

use super::common::delimited;
use crate::amend::sentence_diff;
use crate::digest::inline;
use crate::disk;
use crate::error::Result;
use crate::event_store::links::{self, EventLookup};
use crate::kinds::{self, ModuleKind};
use crate::landing::{committed_prompt, standing_claims};
use crate::proposals::{self, Proposal};
use crate::reconcile::{self, claims_only, Basis, Change, Module};
use crate::source::SourceModule;
use crate::store_view::ObjectSource as _;
use crate::workspace::covers_path;

const RANGE_LIMIT: usize = 20;
const CHANGE_LIMIT: usize = 100;
const SENTENCE_CHARS: usize = 80;
const SENT_OPS: &str = "module, ops and promptEventIds";
const SENT_FROM_TREE: &str = "module, fromWorkingTree: true and promptEventIds";

pub struct Drafted<'a> {
    pub workspace: &'a Path,
    pub source: &'a SourceModule,
    pub base: &'a str,
    pub result: &'a str,
    pub ops: &'a Value,
    pub prompt_ids: &'a [String],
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

fn edited_files(workspace: &Path, prompt_ids: &[String]) -> BTreeSet<String> {
    match links::lookup(workspace, prompt_ids) {
        Ok(EventLookup::Known(events)) => events
            .iter()
            .flat_map(|event| event.edited_paths.iter())
            .map(|path| workspace_path(workspace, path))
            .collect(),
        _ => BTreeSet::new(),
    }
}

fn touches(workspace: &Path, source: &SourceModule, edited: &BTreeSet<String>) -> bool {
    edited
        .iter()
        .any(|path| covers_path(workspace, &source.covers, path))
}

fn unnamed(drafted: &Drafted) -> Result<Vec<(Change, Value)>> {
    let edited = edited_files(drafted.workspace, drafted.prompt_ids);
    if !touches(drafted.workspace, drafted.source, &edited) {
        return Ok(Vec::new());
    }
    let module = reconcile::on_disk(drafted.workspace, drafted.source.clone())?;
    let store = disk::open(drafted.workspace);
    let open = proposals::load(drafted.workspace, Some(&drafted.source.module))?;
    let basis = Basis::new(&store, store.head()?.as_deref(), &open)?;
    let changes = match reconcile::module_changes(&basis, &module)? {
        Some(changes) => changes,
        None => reconcile::every_line(&basis, &module)?,
    };
    Ok(changes
        .into_iter()
        .filter(|change| change.proposal.is_none() && edited.contains(&change.path))
        .take(RANGE_LIMIT)
        .map(|change| {
            let claimed = module.claim_lines(&change.path, change.lines);
            (change, claimed)
        })
        .collect())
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
        "{hint}. Give each range the sentence it implements:\n{}",
        delimited(&listed.join("; "))
    )
}

pub fn unclaimed(drafted: &Drafted) -> Option<Value> {
    if drafted.source.kind != ModuleKind::Anchored {
        return None;
    }
    let sentences = claimable(drafted)?;
    let changes = unnamed(drafted).ok().filter(|found| !found.is_empty())?;
    let skeleton: Vec<Value> = changes
        .iter()
        .map(|(change, claimed)| {
            json!({"sentence": sentences[0].0, "path": change.path, "lines": claimed})
        })
        .collect();
    let listed: Vec<Value> = changes
        .iter()
        .map(|(change, _)| json!({"path": change.path, "lines": change.lines}))
        .collect();
    Some(
        json!({"unclaimed": listed, "hint": hint(&sentences, drafted.from_tree), "attribution": skeleton}),
    )
}

pub fn reaches_unexplained(workspace: &Path, source: &SourceModule, claims: &[Value]) -> bool {
    let changes = || -> Result<Vec<Change>> {
        let store = disk::open(workspace);
        let basis = Basis::new(&store, store.head()?.as_deref(), &[])?;
        reconcile::changes(&basis, &[reconcile::on_disk(workspace, source.clone())?])
    };
    let line = |claim: &Value, at: usize| {
        claim["lines"][at]
            .as_u64()
            .map(|line| u32::try_from(line).unwrap_or(u32::MAX))
    };
    changes().unwrap_or_default().iter().any(|change| {
        claims
            .iter()
            .filter(|claim| claim["path"] == change.path.as_str())
            .any(|claim| change.is_reached(line(claim, 0).zip(line(claim, 1))))
    })
}

struct Left {
    changes: Vec<Change>,
    unrecorded: BTreeMap<String, String>,
    modules: Vec<Module>,
    open: Vec<Proposal>,
}

fn left_open(workspace: &Path, edited: &BTreeSet<String>) -> Result<Left> {
    let modules: Vec<Module> = reconcile::working_tree(workspace)?
        .into_iter()
        .filter(|module| touches(workspace, &module.source, edited))
        .collect();
    let store = disk::open(workspace);
    let open = proposals::load(workspace, None)?;
    let basis = Basis::new(&store, store.head()?.as_deref(), &open)?;
    let changes: Vec<Change> = reconcile::changes(&basis, &modules)?
        .into_iter()
        .filter(|change| change.proposal.is_none() && edited.contains(&change.path))
        .collect();
    let mut unrecorded = BTreeMap::new();
    for module in &modules {
        let name = &module.source.module;
        if committed_prompt(&store, name)?.as_deref() != Some(module.text.as_str()) {
            unrecorded.insert(name.clone(), module.source.path.clone());
        }
    }
    Ok(Left {
        changes,
        unrecorded,
        modules,
        open,
    })
}

fn waiting_claims(left: &Left, name: &str, prompt_ids: &[String]) -> Result<Vec<Value>> {
    let Some(module) = left
        .modules
        .iter()
        .find(|module| module.source.module == name)
    else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for proposal in left.open.iter().filter(|proposal| {
        proposal.module == name
            && claims_only(proposal)
            && !proposal.shared
            && proposal.base == module.text
            && proposal
                .prompt_event_ids()
                .iter()
                .all(|id| prompt_ids.contains(id))
    }) {
        found.extend(standing_claims(proposal, &module.files)?);
    }
    Ok(found
        .iter()
        .map(|claim| json!({"sentence": claim["sentence"], "path": claim["path"], "lines": claim["lines"]}))
        .collect())
}

fn quoted(changes: &[&Change]) -> String {
    let texts: BTreeMap<&str, &str> = changes
        .iter()
        .flat_map(|change| &change.sentences)
        .map(|sentence| (sentence.id.as_str(), sentence.text.as_str()))
        .collect();
    texts
        .iter()
        .map(|(id, text)| format!("{id} is \"{}\"", inline(text, SENTENCE_CHARS)))
        .collect::<Vec<String>>()
        .join("; ")
}

fn question(left: &Left, module: Option<&str>) -> String {
    let mut parts = vec![String::from(
        "these lines changed and no claim explains them. If the product now behaves differently, send disposition amended with the new text",
    )];
    if let Some(module) = module {
        let named: Vec<&Change> = left
            .changes
            .iter()
            .filter(|change| change.module == module)
            .collect();
        parts.push(format!(
            "If a sentence still describes its changed lines, send this call again with disposition no-spec-change, module {module:?} and the attribution below, and keep only the claims that are true:\n{}",
            delimited(&quoted(&named))
        ));
    }
    let silent = |change: &&Change| {
        change.sentences.is_empty() && !left.unrecorded.contains_key(&change.module)
    };
    if left.changes.iter().any(|change| silent(&change)) {
        parts.push(String::from("No sentence claims the lines listed with empty sentences: amend, or send no-spec-change with module and an attribution that names the sentence they serve (napl_state with depth full lists the ids)"));
    }
    if module.is_some_and(|module| left.changes.iter().any(|change| change.module != module)) {
        parts.push(String::from(
            "The answer to that call asks about the other modules",
        ));
    }
    parts.extend(
        left.unrecorded
            .iter()
            .filter(|(name, _)| left.changes.iter().any(|change| change.module == **name))
            .map(|(name, path)| {
                format!("{path} holds text napl has not recorded, so first send disposition amended with module {name:?} and fromWorkingTree: true")
            }),
    );
    let omitted = left.changes.len().saturating_sub(CHANGE_LIMIT);
    if omitted > 0 {
        parts.push(format!(
            "{omitted} more ranges are not listed; a later answer lists them"
        ));
    }
    parts.join(". ")
}

fn asked(workspace: &Path, edited: &BTreeSet<String>, prompt_ids: &[String]) -> Result<Value> {
    let left = left_open(workspace, edited)?;
    if left.changes.is_empty() {
        return Ok(json!({}));
    }
    let listed = &left.changes[..left.changes.len().min(CHANGE_LIMIT)];
    let module = listed
        .iter()
        .find(|change| {
            !change.sentences.is_empty() && !left.unrecorded.contains_key(&change.module)
        })
        .map(|change| change.module.as_str());
    let mut members = json!({
        "unexplained": listed.iter().map(Change::to_json).collect::<Vec<Value>>(),
        "hint": question(&left, module),
    });
    if let Some(module) = module {
        let mut skeleton = waiting_claims(&left, module, prompt_ids)?;
        for held in left
            .modules
            .iter()
            .filter(|one| one.source.module == module)
        {
            for change in listed.iter().filter(|change| change.module == module) {
                let claimed = held.claim_lines(&change.path, change.lines);
                skeleton.extend(change.sentences.iter().map(
                    |sentence| json!({"sentence": sentence.id, "path": change.path, "lines": claimed}),
                ));
            }
        }
        members["attribution"] = json!(skeleton);
    }
    Ok(members)
}

pub fn unexplained(workspace: &Path, prompt_ids: &[String]) -> Map<String, Value> {
    let edited = edited_files(workspace, prompt_ids);
    if edited.is_empty() {
        return Map::new();
    }
    let members = asked(workspace, &edited, prompt_ids)
        .unwrap_or_else(|err| json!({"unexplainedRefused": delimited(&err.detail)}));
    members.as_object().cloned().unwrap_or_default()
}
