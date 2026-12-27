use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use napl_store::hash::content_hash;
use serde_json::{json, Value};

use super::claims::{line_count, validate_claims, ClaimContext};
use super::engine::{amend, canonical_ops, AmendInput, Amendment};
use super::ops::resolve_sentence;
use super::outline::{outline, Outline, Sentence};
use super::rebase::sentence_diff;
use super::refusal::Refusal;
use crate::kinds::statements;
use crate::source::{frontmatter_text, parse_source};

const KEPT: u64 = 1_000_000;
const SIMILAR_PER_MILLE: usize = 300;

pub struct WorktreeInput<'a> {
    pub workspace: &'a Path,
    pub module_path: &'a str,
    pub recorded: Option<&'a str>,
    pub current: &'a str,
    pub attribution: Option<&'a Value>,
}

pub struct Derived {
    pub base: String,
    pub ops: Value,
    pub amendment: Amendment,
    pub replayable: bool,
}

struct Side {
    outline: Outline,
    listed: BTreeSet<String>,
}

#[derive(PartialEq, Eq)]
struct Heading {
    anchor: String,
    level: usize,
    title: String,
    sentences: Vec<String>,
}

#[derive(Default)]
struct Plan {
    ops: Vec<Value>,
    recorded_ids: BTreeMap<String, String>,
    removed: Vec<String>,
}

enum Step {
    Keep(usize, usize),
    Change(usize, usize),
    Drop(usize),
    Add(usize),
}

fn invalid(detail: String) -> Refusal {
    Refusal::new(
        "prompt-invalid",
        "fromWorkingTree",
        format!("the file on disk would not parse: {detail}"),
    )
}

fn frontmatter_only(path: &str, text: &str) -> Result<String, Refusal> {
    let front = frontmatter_text(path, text).map_err(|err| invalid(err.detail))?;
    let end = if front.is_empty() || front.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    Ok(format!("---\n{front}{end}---\n"))
}

fn side(path: &str, text: &str) -> Result<Side, Refusal> {
    let listed = statements(path, text)
        .map_err(|err| invalid(err.detail))?
        .into_iter()
        .map(|statement| statement.id)
        .collect();
    Ok(Side {
        outline: outline(text),
        listed,
    })
}

fn sentences(side: &Side, section: usize) -> Vec<&Sentence> {
    side.outline
        .sentences_of(section)
        .into_iter()
        .filter(|sentence| side.listed.contains(&sentence.id))
        .collect()
}

fn texts(side: &Side, section: usize) -> Vec<&str> {
    sentences(side, section)
        .into_iter()
        .map(|sentence| sentence.text.as_str())
        .collect()
}

fn partners(before: &Side, after: &Side) -> Vec<Option<usize>> {
    let old = &before.outline.sections;
    let mut taken = BTreeSet::new();
    let mut partner: Vec<Option<usize>> = after
        .outline
        .sections
        .iter()
        .map(|section| {
            let found =
                (0..old.len()).find(|at| !taken.contains(at) && old[*at].anchor == section.anchor);
            taken.extend(found);
            found
        })
        .collect();
    for (into, section) in after.outline.sections.iter().enumerate() {
        let wanted = texts(after, into);
        if partner[into].is_some() || wanted.is_empty() {
            continue;
        }
        partner[into] = (0..old.len()).find(|at| {
            !taken.contains(at) && old[*at].level == section.level && texts(before, *at) == wanted
        });
        taken.extend(partner[into]);
    }
    partner
}

fn words(text: &str) -> BTreeSet<String> {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn likeness(old: &str, new: &str) -> u64 {
    if old == new {
        return KEPT;
    }
    let (left, right) = (words(old), words(new));
    let shared = left.intersection(&right).count();
    let per_mille = (2000 * shared)
        .checked_div(left.len() + right.len())
        .unwrap_or(0);
    if per_mille >= SIMILAR_PER_MILLE {
        per_mille as u64
    } else {
        0
    }
}

fn align(old: &[&Sentence], new: &[&Sentence]) -> Vec<Step> {
    let weights: Vec<Vec<u64>> = old
        .iter()
        .map(|before| {
            new.iter()
                .map(|after| likeness(&before.text, &after.text))
                .collect()
        })
        .collect();
    let mut score = vec![vec![0u64; new.len() + 1]; old.len() + 1];
    for row in (0..old.len()).rev() {
        for column in (0..new.len()).rev() {
            let weight = weights[row][column];
            let paired = if weight > 0 {
                weight + score[row + 1][column + 1]
            } else {
                0
            };
            score[row][column] = paired
                .max(score[row + 1][column])
                .max(score[row][column + 1]);
        }
    }
    let mut steps = Vec::new();
    let (mut row, mut column) = (0, 0);
    while row < old.len() || column < new.len() {
        let weight = weights
            .get(row)
            .and_then(|line| line.get(column))
            .copied()
            .unwrap_or(0);
        if weight > 0 && score[row][column] == weight + score[row + 1][column + 1] {
            steps.push(if weight == KEPT {
                Step::Keep(row, column)
            } else {
                Step::Change(row, column)
            });
            row += 1;
            column += 1;
        } else if row < old.len()
            && (column == new.len() || score[row][column] == score[row + 1][column])
        {
            steps.push(Step::Drop(row));
            row += 1;
        } else {
            steps.push(Step::Add(column));
            column += 1;
        }
    }
    steps
}

fn rewrite_section(plan: &mut Plan, before: &Side, after: &Side, from: usize, into: usize) {
    let section = &before.outline.sections[from];
    let title = &after.outline.sections[into].title;
    if section.level > 0 && *title != section.title {
        plan.ops
            .push(json!({"op": "rename-section", "section": section.anchor, "title": title}));
    }
    let (old, new) = (sentences(before, from), sentences(after, into));
    let mut previous: Option<(u32, &str)> = None;
    for step in align(&old, &new) {
        match step {
            Step::Keep(row, column) => {
                plan.recorded_ids
                    .insert(new[column].id.clone(), old[row].id.clone());
                previous = Some((new[column].atom, &old[row].id));
            }
            Step::Change(row, column) => {
                plan.ops.push(json!({"op": "modify-sentence", "sentence": old[row].id, "text": new[column].text}));
                plan.recorded_ids
                    .insert(new[column].id.clone(), old[row].id.clone());
                previous = Some((new[column].atom, &old[row].id));
            }
            Step::Drop(row) => {
                plan.ops
                    .push(json!({"op": "remove-sentence", "sentence": old[row].id}));
                plan.removed.push(old[row].id.clone());
            }
            Step::Add(column) => {
                let mut op = json!({"op": "add-sentence", "section": section.anchor, "text": new[column].text});
                previous = previous.filter(|(atom, _)| *atom == new[column].atom);
                if let Some((_, id)) = previous {
                    op["after"] = json!(id);
                }
                plan.ops.push(op);
            }
        }
    }
}

fn add_section(plan: &mut Plan, after: &Side, into: usize, follows: Option<&str>) {
    let section = &after.outline.sections[into];
    if section.level == 0 {
        for text in texts(after, into) {
            plan.ops
                .push(json!({"op": "add-sentence", "section": section.anchor, "text": text}));
        }
        return;
    }
    let mut op = json!({
        "op": "add-section",
        "title": section.title,
        "level": section.level,
        "sentences": texts(after, into),
    });
    if let Some(anchor) = follows {
        op["after"] = json!(anchor);
    }
    if section.explicit {
        op["anchor"] = json!(section.anchor);
    }
    plan.ops.push(op);
}

fn remove_sections(plan: &mut Plan, before: &Side, kept: &BTreeSet<usize>) {
    let shape = &before.outline;
    let mut gone: Vec<usize> = Vec::new();
    for at in 0..shape.sections.len() {
        if kept.contains(&at) || gone.iter().any(|outer| shape.contains(*outer, at)) {
            continue;
        }
        let section = &shape.sections[at];
        if section.level > 0 && kept.iter().all(|inner| !shape.contains(at, *inner)) {
            plan.ops
                .push(json!({"op": "remove-section", "section": section.anchor}));
            plan.removed.extend(
                shape
                    .sentences_within(at)
                    .iter()
                    .map(|sentence| sentence.id.clone()),
            );
            gone.push(at);
            continue;
        }
        for sentence in sentences(before, at) {
            plan.ops
                .push(json!({"op": "remove-sentence", "sentence": sentence.id}));
            plan.removed.push(sentence.id.clone());
        }
    }
}

fn planned(before: &Side, after: &Side) -> Plan {
    let mut plan = Plan::default();
    let partner = partners(before, after);
    let mut follows: Option<&str> = None;
    for (into, from) in partner.iter().enumerate() {
        match from {
            Some(from) => {
                rewrite_section(&mut plan, before, after, *from, into);
                follows = Some(&before.outline.sections[*from].anchor);
            }
            None => add_section(&mut plan, after, into, follows),
        }
    }
    remove_sections(&mut plan, before, &partner.into_iter().flatten().collect());
    plan
}

fn layout(path: &str, text: &str) -> Option<Vec<Heading>> {
    let side = side(path, text).ok()?;
    Some(
        side.outline
            .sections
            .iter()
            .enumerate()
            .map(|(at, section)| Heading {
                anchor: section.anchor.clone(),
                level: section.level,
                title: section.title.clone(),
                sentences: texts(&side, at).into_iter().map(str::to_string).collect(),
            })
            .collect(),
    )
}

fn lines(text: &str) -> Vec<(u32, u32)> {
    outline(text)
        .sentences
        .iter()
        .map(|sentence| (sentence.line_start, sentence.line_end))
        .collect()
}

fn replays(input: &WorktreeInput, base: &str, ops: &Value, claimed: &[Value]) -> bool {
    if ops.as_array().is_some_and(Vec::is_empty) {
        return sentence_diff(base, input.current).is_empty();
    }
    let replayed = amend(&AmendInput {
        workspace: input.workspace,
        module_path: input.module_path,
        base,
        ops,
        attribution: None,
    });
    let by_line = claimed
        .iter()
        .any(|claim| claim["sentence"]["promptLines"].is_array());
    replayed.is_ok_and(|replayed| {
        sentence_diff(&replayed.result, input.current).is_empty()
            && layout(input.module_path, &replayed.result)
                == layout(input.module_path, input.current)
            && (!by_line || lines(&replayed.result) == lines(input.current))
    })
}

fn against_recorded(claims: &Value, after: &Side, plan: &Plan) -> Value {
    let Some(items) = claims.as_array() else {
        return claims.clone();
    };
    items
        .iter()
        .map(|claim| {
            let found = claim["sentence"]
                .as_str()
                .and_then(|id| resolve_sentence(&after.outline, id, "sentence").ok());
            let mut named = claim.clone();
            if let Some(found) = found {
                named["sentence"] = match plan.recorded_ids.get(&found.id) {
                    Some(recorded) => json!(recorded),
                    None => json!({"promptLines": [found.line_start, found.line_end]}),
                };
            }
            named
        })
        .collect()
}

pub fn derive(input: &WorktreeInput) -> Result<Derived, Refusal> {
    let module =
        parse_source(input.module_path, input.current).map_err(|err| invalid(err.detail))?;
    let base = match input.recorded {
        Some(recorded) => recorded.to_string(),
        None => frontmatter_only(input.module_path, input.current)?,
    };
    if base == input.current {
        return Err(Refusal::new(
            "op-not-applicable",
            "fromWorkingTree",
            format!(
                "{} is the recorded prompt, byte for byte, so there is nothing to draft; an edit an earlier call recorded is listed by napl proposal list",
                input.module_path
            ),
        ));
    }
    let before = side(input.module_path, &base)?;
    let after = side(input.module_path, input.current)?;
    let plan = planned(&before, &after);
    let ops = Value::Array(plan.ops.clone());
    let context = ClaimContext {
        workspace: input.workspace,
        cover: input
            .module_path
            .rsplit_once('/')
            .map_or("", |(dir, _)| dir),
        module: &module,
        base: &base,
        result: input.current,
        outline: &before.outline,
        removed: &plan.removed,
        result_lines: line_count(input.current.as_bytes()),
    };
    let attribution = match input.attribution {
        Some(claims) => validate_claims(&context, &against_recorded(claims, &after, &plan))?,
        None => Vec::new(),
    };
    let replayable = replays(input, &base, &ops, &attribution);
    let amendment = Amendment {
        base_hash: content_hash(&base),
        result_hash: content_hash(input.current),
        result: input.current.to_string(),
        canonical: canonical_ops(&base, input.current)?,
        attribution,
    };
    Ok(Derived {
        base,
        ops,
        amendment,
        replayable,
    })
}
