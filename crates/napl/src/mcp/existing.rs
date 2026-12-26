use std::collections::BTreeSet;

use serde_json::{json, Value};

use super::state::sentence_json;
use crate::amend::{outline, Outline, Sentence};
use crate::kinds::statements;

const SHOWN_SENTENCES: usize = 60;

pub const HINT: &str = "existing lists the sentences that stand beside the ones you added. If one of them says the opposite of a new sentence, or already says it, do not leave both standing: while this proposal waits, run `napl proposal withdraw <proposalId>` and send one call with modify-sentence or remove-sentence for the old one instead; once it is approved or has landed, send one more call with modify-sentence or remove-sentence. When none does, do nothing.";

pub struct Beside<'a> {
    pub module: &'a str,
    pub path: &'a str,
    pub base: &'a str,
    pub current: &'a str,
    pub ops: &'a Value,
}

fn ops_of(ops: &Value) -> impl Iterator<Item = &Value> {
    ops.as_array().into_iter().flatten()
}

fn added_sections(ops: &Value) -> Vec<&str> {
    let mut seen: Vec<&str> = Vec::new();
    for op in ops_of(ops).filter(|op| op["op"] == "add-sentence") {
        if let Some(section) = op["section"].as_str() {
            if !seen.contains(&section) {
                seen.push(section);
            }
        }
    }
    seen
}

fn position_of(id: &str) -> &str {
    id.split_once(':').map_or(id, |(position, _)| position)
}

fn rewritten(ops: &Value) -> BTreeSet<&str> {
    ops_of(ops)
        .filter(|op| op["op"] == "modify-sentence" || op["op"] == "remove-sentence")
        .filter_map(|op| op["sentence"].as_str())
        .map(position_of)
        .collect()
}

fn only_section(shape: &Outline, anchor: &str) -> Option<usize> {
    match shape.sections_named(anchor).as_slice() {
        [position] => Some(*position),
        _ => None,
    }
}

fn found_in<'a>(
    now: &'a Outline,
    anchor: &str,
    hash: &str,
    ordinal: usize,
) -> Option<&'a Sentence> {
    let section = only_section(now, anchor)?;
    now.sentences_of(section)
        .into_iter()
        .filter(|sentence| sentence.hash == hash)
        .nth(ordinal)
}

fn requirements(beside: &Beside) -> Option<BTreeSet<String>> {
    let found = statements(beside.path, beside.base).ok()?;
    Some(found.into_iter().map(|statement| statement.id).collect())
}

fn section_json(beside: &Beside, shape: &Outline, now: &Outline, anchor: &str) -> Option<Value> {
    let held = requirements(beside);
    let position = only_section(shape, anchor)?;
    let dropped = rewritten(beside.ops);
    let mut seen: Vec<&str> = Vec::new();
    let mut listed = Vec::new();
    for sentence in shape.sentences_of(position) {
        let ordinal = seen.iter().filter(|hash| **hash == sentence.hash).count();
        seen.push(&sentence.hash);
        let prose = held.as_ref().is_none_or(|held| held.contains(&sentence.id));
        if !prose || dropped.contains(position_of(&sentence.id)) {
            continue;
        }
        listed.push(match found_in(now, anchor, &sentence.hash, ordinal) {
            Some(current) => sentence_json(beside.module, now, current),
            None => sentence_json(beside.module, shape, sentence),
        });
    }
    if listed.is_empty() {
        return None;
    }
    let omitted = listed.len().saturating_sub(SHOWN_SENTENCES);
    listed.truncate(SHOWN_SENTENCES);
    let mut section = json!({"section": anchor, "sentences": listed});
    if omitted > 0 {
        section["omitted"] = json!(omitted);
    }
    Some(section)
}

pub fn existing(beside: &Beside) -> Vec<Value> {
    let shape = outline(beside.base);
    let now = outline(beside.current);
    added_sections(beside.ops)
        .into_iter()
        .filter_map(|anchor| section_json(beside, &shape, &now, anchor))
        .collect()
}
