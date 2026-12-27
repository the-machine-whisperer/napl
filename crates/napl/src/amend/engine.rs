use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use napl_store::hash::content_hash;
use napl_store::store_blocks::{segment, SEG_VERSION};
use napl_store::store_diff::diff_prompt;
use serde_json::{json, Value};

use super::claims::{line_count, validate_claims, ClaimContext};
use super::ops::{
    apply_edits, heading_title, inline_text, new_section_anchor, paragraph_at, parse_ops,
    removal_start, resolve_heading, resolve_section, resolve_sentence, Edit, Op,
};
use super::outline::{outline, slug, Outline};
use super::pins::{keep_anchors, survivors};
use super::refusal::{usage, Refusal};
use crate::source::parse_source;

pub struct AmendInput<'a> {
    pub workspace: &'a Path,
    pub module_path: &'a str,
    pub base: &'a str,
    pub ops: &'a Value,
    pub attribution: Option<&'a Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Amendment {
    pub base_hash: String,
    pub result_hash: String,
    pub result: String,
    pub canonical: Value,
    pub attribution: Vec<Value>,
}

pub fn amend(input: &AmendInput) -> Result<Amendment, Refusal> {
    let ops = parse_ops(input.ops)?;
    let base = input.base;
    let shape = outline(base);
    let removed = removed_targets(&shape, &ops)?;
    let edits = resolve_edits(base, &shape, &ops, &removed)?;
    let applied = apply_edits(base, &edits)?;
    if applied == base {
        return Err(Refusal::new(
            "op-not-applicable",
            "ops",
            "the ops leave the module unchanged",
        ));
    }
    let result = keep_anchors(
        &shape,
        survivors(&shape, &removed.sections, &edits),
        applied,
    )?;
    let module = parse_source(input.module_path, &result).map_err(|err| {
        Refusal::new(
            "prompt-invalid",
            "result",
            format!("the amended prompt would not parse: {}", err.detail),
        )
    })?;
    let cover = input
        .module_path
        .rsplit_once('/')
        .map_or("", |(dir, _)| dir);
    let context = ClaimContext {
        workspace: input.workspace,
        cover,
        module: &module,
        base,
        result: &result,
        outline: &shape,
        removed: &removed.sentences,
        result_lines: line_count(result.as_bytes()),
    };
    let attribution = match input.attribution {
        Some(claims) => validate_claims(&context, claims)?,
        None => Vec::new(),
    };
    let canonical = canonical_ops(base, &result)?;
    Ok(Amendment {
        base_hash: content_hash(base),
        result_hash: content_hash(&result),
        result,
        canonical,
        attribution,
    })
}

pub struct RestateInput<'a> {
    pub workspace: &'a Path,
    pub module_path: &'a str,
    pub text: &'a str,
    pub attribution: &'a Value,
}

pub fn restate(input: &RestateInput) -> Result<Amendment, Refusal> {
    let text = input.text;
    let module = parse_source(input.module_path, text)
        .map_err(|err| Refusal::new("prompt-invalid", "module", err.detail))?;
    let attribution = validate_claims(
        &ClaimContext {
            workspace: input.workspace,
            cover: "",
            module: &module,
            base: text,
            result: text,
            outline: &outline(text),
            removed: &[],
            result_lines: line_count(text.as_bytes()),
        },
        input.attribution,
    )?;
    if attribution.is_empty() {
        return Err(usage(
            "attribution",
            "attribution holds at least one claim; without one, send disposition no-spec-change alone",
        ));
    }
    let hash = content_hash(text);
    Ok(Amendment {
        base_hash: hash.clone(),
        result_hash: hash,
        result: text.to_string(),
        canonical: json!([]),
        attribution,
    })
}

pub fn canonical_ops(base: &str, result: &str) -> Result<Value, Refusal> {
    let blocks = diff_prompt(
        &segment(base, SEG_VERSION),
        base,
        &segment(result, SEG_VERSION),
        result,
    );
    serde_json::to_value(blocks).map_err(|err| {
        Refusal::new(
            "io-error",
            "result",
            format!("the canonical ops do not serialize: {err}"),
        )
    })
}

struct Removed {
    sections: Vec<usize>,
    sentences: Vec<String>,
    by_atom: BTreeMap<u32, BTreeMap<u32, usize>>,
}

fn removed_targets(shape: &Outline, ops: &[Op]) -> Result<Removed, Refusal> {
    let mut removed = Removed {
        sections: Vec::new(),
        sentences: Vec::new(),
        by_atom: BTreeMap::new(),
    };
    for (index, op) in ops.iter().enumerate() {
        match op {
            Op::RemoveSection { section } => {
                let (position, _) =
                    resolve_heading(shape, section, &format!("ops[{index}].section"))?;
                removed.sections.push(position);
                removed.sentences.extend(
                    shape
                        .sentences_within(position)
                        .iter()
                        .map(|sentence| sentence.id.clone()),
                );
            }
            Op::RemoveSentence { sentence } => {
                let at = format!("ops[{index}].sentence");
                let found = resolve_sentence(shape, sentence, &at)?;
                let subs = removed.by_atom.entry(found.atom).or_default();
                if subs.insert(found.sub, index).is_some() {
                    return Err(Refusal::new(
                        "op-not-applicable",
                        at,
                        format!(
                            "sentence {sentence} is removed twice; send one remove-sentence for it"
                        ),
                    ));
                }
                removed.sentences.push(found.id.clone());
            }
            _ => {}
        }
    }
    Ok(removed)
}

fn touches_removed(shape: &Outline, op: &Op, removed: &Removed) -> Option<String> {
    let section = match op {
        Op::AddSentence { section, .. } | Op::RenameSection { section, .. } => Some(section),
        Op::AddSection { after, .. } => after.as_ref(),
        _ => None,
    };
    let named = section.and_then(|anchor| match shape.sections_named(anchor).as_slice() {
        [only] => Some((anchor, *only)),
        _ => None,
    });
    if let Some((anchor, position)) = named {
        if let Some(outer) = removed
            .sections
            .iter()
            .copied()
            .find(|outer| shape.contains(*outer, position))
        {
            return Some(if outer == position {
                format!("another op of this proposal removes section {anchor:?}")
            } else {
                format!(
                    "another op of this proposal removes section {:?}, which holds section {anchor:?}",
                    shape.sections[outer].anchor
                )
            });
        }
    }
    let sentence = match op {
        Op::AddSentence { after, .. } => after.as_ref(),
        Op::ModifySentence { sentence, .. } => Some(sentence),
        _ => None,
    };
    let prefix = |id: &String| id.split_once(':').map(|(position, _)| position.to_string());
    let hit = sentence.and_then(prefix).filter(|position| {
        removed
            .sentences
            .iter()
            .any(|id| id.split_once(':').map(|(other, _)| other) == Some(position.as_str()))
    });
    hit.map(|position| format!("another op of this proposal removes sentence {position}"))
}

fn resolve_edits(
    base: &str,
    shape: &Outline,
    ops: &[Op],
    removed: &Removed,
) -> Result<Vec<Edit>, Refusal> {
    let mut created: BTreeSet<String> = BTreeSet::new();
    let mut edits = Vec::with_capacity(ops.len());
    for (index, op) in ops.iter().enumerate() {
        let at = format!("ops[{index}]");
        if let Some(why) = touches_removed(shape, op, removed) {
            return Err(Refusal::new("op-not-applicable", at, why));
        }
        if let Some(edit) = edit_for(base, shape, index, op, &mut created)? {
            edits.push(edit);
        }
    }
    for (atom, subs) in &removed.by_atom {
        edits.extend(removal_edits(base, shape, *atom, subs));
    }
    Ok(edits)
}

fn removal_edits(
    base: &str,
    shape: &Outline,
    atom: u32,
    removed: &BTreeMap<u32, usize>,
) -> Vec<Edit> {
    let siblings = shape.siblings(atom);
    let first_op = removed.values().copied().min().unwrap_or(0);
    if removed.len() == siblings.len() {
        let (start, end) = shape.atom_range(atom);
        return vec![Edit {
            start: removal_start(base, start, end),
            end,
            insert: String::new(),
            op: first_op,
        }];
    }
    let last = siblings.len() - 1;
    let mut edits = Vec::new();
    let mut sub = 0;
    while sub < siblings.len() {
        if !removed.contains_key(&(sub as u32)) {
            sub += 1;
            continue;
        }
        let run_start = sub;
        while sub + 1 < siblings.len() && removed.contains_key(&(sub as u32 + 1)) {
            sub += 1;
        }
        let op = (run_start..=sub)
            .filter_map(|position| removed.get(&(position as u32)).copied())
            .min()
            .unwrap_or(first_op);
        let (start, end) = if sub == last {
            (siblings[run_start - 1].text_end, siblings[sub].text_end)
        } else {
            (siblings[run_start].start, siblings[sub + 1].start)
        };
        edits.push(Edit {
            start,
            end,
            insert: String::new(),
            op,
        });
        sub += 1;
    }
    edits
}

fn edit_for(
    base: &str,
    shape: &Outline,
    index: usize,
    op: &Op,
    created: &mut BTreeSet<String>,
) -> Result<Option<Edit>, Refusal> {
    let at = format!("ops[{index}]");
    let edit = |start: usize, end: usize, insert: String| {
        Some(Edit {
            start,
            end,
            insert,
            op: index,
        })
    };
    match op {
        Op::AddSentence {
            section,
            after,
            text,
        } => {
            let (position, target) = resolve_section(shape, section, &format!("{at}.section"))?;
            let text = inline_text(text, &format!("{at}.text"))?;
            match after {
                Some(id) => {
                    let sentence = resolve_sentence(shape, id, &format!("{at}.after"))?;
                    if sentence.section != Some(position) {
                        return Err(Refusal::new(
                            "op-not-applicable",
                            format!("{at}.after"),
                            format!("sentence {id} is not in section {section:?}; name a sentence of that section or drop after"),
                        ));
                    }
                    Ok(edit(
                        sentence.text_end,
                        sentence.text_end,
                        format!(" {text}"),
                    ))
                }
                None => Ok(edit(
                    target.body_end,
                    target.body_end,
                    paragraph_at(base, target.body_end, &text),
                )),
            }
        }
        Op::ModifySentence { sentence, text } => {
            let found = resolve_sentence(shape, sentence, &format!("{at}.sentence"))?;
            let text = inline_text(text, &format!("{at}.text"))?;
            if base[found.start..found.text_end] == text {
                return Err(Refusal::new(
                    "op-not-applicable",
                    format!("{at}.text"),
                    "the new text equals the sentence as it stands",
                ));
            }
            Ok(edit(found.start, found.text_end, text))
        }
        Op::RemoveSentence { .. } => Ok(None),
        Op::AddSection {
            after,
            title,
            anchor,
            level,
            sentences,
        } => {
            let title = heading_title(title, &format!("{at}.title"))?;
            let chosen = new_section_anchor(shape, &title, anchor.as_deref(), &at)?;
            if !created.insert(chosen.clone()) {
                return Err(Refusal::new(
                    "anchor-collision",
                    format!("{at}.anchor"),
                    format!("two new sections of this proposal share the anchor {chosen:?}"),
                ));
            }
            let mut lines = Vec::with_capacity(sentences.len());
            for (position, sentence) in sentences.iter().enumerate() {
                lines.push(inline_text(
                    sentence,
                    &format!("{at}.sentences[{position}]"),
                )?);
            }
            let suffix = anchor
                .as_ref()
                .map_or(String::new(), |_| format!(" {{#{chosen}}}"));
            let mut block = format!("{} {title}{suffix}", "#".repeat(*level));
            if !lines.is_empty() {
                block.push_str("\n\n");
                block.push_str(&lines.join(" "));
            }
            let position = match after {
                Some(anchor) => {
                    resolve_section(shape, anchor, &format!("{at}.after"))?
                        .1
                        .end
                }
                None => base.len(),
            };
            if let Some(adopted) = shape
                .heading_from(position)
                .filter(|next| next.level > *level)
            {
                return Err(Refusal::new(
                    "op-not-applicable",
                    format!("{at}.level"),
                    format!(
                        "a level {level} section placed here would take in the following section {:?}; use level {} or deeper, or name another section in after",
                        adopted.anchor, adopted.level
                    ),
                ));
            }
            Ok(edit(
                position,
                position,
                paragraph_at(base, position, &block),
            ))
        }
        Op::RenameSection { section, title } => {
            let (_, target) = resolve_heading(shape, section, &format!("{at}.section"))?;
            let title = heading_title(title, &format!("{at}.title"))?;
            if title == target.title {
                return Err(Refusal::new(
                    "op-not-applicable",
                    format!("{at}.title"),
                    "the section already has that title",
                ));
            }
            let pinned = target.explicit || slug(&title) != target.anchor;
            let suffix = if pinned {
                format!(" {{#{}}}", target.anchor)
            } else {
                String::new()
            };
            let heading = format!("{} {title}{suffix}", "#".repeat(target.level));
            Ok(edit(target.start, target.heading_end, heading))
        }
        Op::RemoveSection { section } => {
            let (_, target) = resolve_heading(shape, section, &format!("{at}.section"))?;
            let start = removal_start(base, target.start, target.end);
            Ok(edit(start, target.end, String::new()))
        }
    }
}
