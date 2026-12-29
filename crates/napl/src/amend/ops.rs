use std::collections::BTreeSet;

use serde_json::{Map, Value};

use super::outline::{outline, slug, Outline, Section, Sentence, PREAMBLE};
use super::rebase::sentence_diff;
use super::refusal::{usage, Refusal};
use crate::source::is_anchor_name;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    AddSentence {
        section: String,
        after: Option<String>,
        text: String,
    },
    ModifySentence {
        sentence: String,
        text: String,
    },
    RemoveSentence {
        sentence: String,
    },
    AddSection {
        after: Option<String>,
        title: String,
        anchor: Option<String>,
        level: usize,
        sentences: Vec<String>,
    },
    RenameSection {
        section: String,
        title: String,
    },
    RemoveSection {
        section: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub start: usize,
    pub end: usize,
    pub insert: String,
    pub op: usize,
}

struct Fields<'a> {
    map: &'a Map<String, Value>,
    at: String,
}

impl Fields<'_> {
    fn text(&self, key: &str) -> Result<String, Refusal> {
        match self.map.get(key) {
            Some(Value::String(value)) => Ok(value.clone()),
            Some(_) => Err(usage(format!("{}.{key}", self.at), format!("{key} is a string"))),
            None => Err(usage(format!("{}.{key}", self.at), format!("{key} is required for this op"))),
        }
    }

    fn optional_text(&self, key: &str) -> Result<Option<String>, Refusal> {
        match self.map.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(_) => self.text(key).map(Some),
        }
    }

    fn level(&self) -> Result<usize, Refusal> {
        match self.map.get("level").and_then(Value::as_u64) {
            Some(level @ 1..=6) => Ok(level as usize),
            _ => Err(usage(
                format!("{}.level", self.at),
                "level is an integer from 1 through 6, the heading depth",
            )),
        }
    }

    fn sentence_list(&self) -> Result<Vec<String>, Refusal> {
        let Some(Value::Array(items)) = self.map.get("sentences") else {
            return Err(usage(format!("{}.sentences", self.at), "sentences is an array of strings"));
        };
        items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| usage(format!("{}.sentences", self.at), "sentences is an array of strings"))
            })
            .collect()
    }

    fn only(&self, allowed: &[&str]) -> Result<(), Refusal> {
        match self.map.keys().find(|key| !allowed.contains(&key.as_str())) {
            Some(extra) => Err(usage(
                format!("{}.{extra}", self.at),
                format!("this op takes only {}", allowed.join(", ")),
            )),
            None => Ok(()),
        }
    }
}

pub fn parse_ops(value: &Value) -> Result<Vec<Op>, Refusal> {
    let Some(items) = value.as_array() else {
        return Err(usage("ops", "ops is an array of op objects"));
    };
    if items.is_empty() {
        return Err(usage("ops", "an amended proposal carries at least one op"));
    }
    items.iter().enumerate().map(|(index, item)| parse_op(index, item)).collect()
}

fn parse_op(index: usize, item: &Value) -> Result<Op, Refusal> {
    let at = format!("ops[{index}]");
    let Some(map) = item.as_object() else {
        return Err(usage(at, "each op is an object with an op field"));
    };
    let fields = Fields { map, at: at.clone() };
    let name = fields.text("op")?;
    match name.as_str() {
        "add-sentence" => {
            fields.only(&["op", "section", "after", "text"])?;
            Ok(Op::AddSentence {
                section: fields.text("section")?,
                after: fields.optional_text("after")?,
                text: fields.text("text")?,
            })
        }
        "modify-sentence" => {
            fields.only(&["op", "sentence", "text"])?;
            Ok(Op::ModifySentence {
                sentence: fields.text("sentence")?,
                text: fields.text("text")?,
            })
        }
        "remove-sentence" => {
            fields.only(&["op", "sentence"])?;
            Ok(Op::RemoveSentence {
                sentence: fields.text("sentence")?,
            })
        }
        "add-section" => {
            fields.only(&["op", "after", "title", "anchor", "level", "sentences"])?;
            Ok(Op::AddSection {
                after: fields.optional_text("after")?,
                title: fields.text("title")?,
                anchor: fields.optional_text("anchor")?,
                level: fields.level()?,
                sentences: fields.sentence_list()?,
            })
        }
        "rename-section" => {
            fields.only(&["op", "section", "title"])?;
            Ok(Op::RenameSection {
                section: fields.text("section")?,
                title: fields.text("title")?,
            })
        }
        "remove-section" => {
            fields.only(&["op", "section"])?;
            Ok(Op::RemoveSection {
                section: fields.text("section")?,
            })
        }
        other => Err(usage(
            format!("{at}.op"),
            format!(
                "{other:?} is not an op; use add-sentence, modify-sentence, remove-sentence, add-section, rename-section or remove-section"
            ),
        )),
    }
}

pub fn parse_sentence_id(id: &str, at: &str) -> Result<(u32, u32, String), Refusal> {
    let malformed = || {
        usage(
            at.to_string(),
            format!("{id:?} is not a sentence id; ids read <atom>.<sub>:<16 hex digits>, as napl_state with depth full lists them"),
        )
    };
    let (position, hash) = id.split_once(':').ok_or_else(malformed)?;
    let (atom, sub) = position.split_once('.').ok_or_else(malformed)?;
    let atom: u32 = atom.parse().map_err(|_| malformed())?;
    let sub: u32 = sub.parse().map_err(|_| malformed())?;
    let hex = hash.len() >= 16
        && hash.len() <= 64
        && hash.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !hex {
        return Err(malformed());
    }
    Ok((atom, sub, hash.to_string()))
}

pub fn resolve_sentence<'a>(outline: &'a Outline, id: &str, at: &str) -> Result<&'a Sentence, Refusal> {
    let (atom, sub, hash) = parse_sentence_id(id, at)?;
    let found = outline
        .sentences
        .iter()
        .find(|sentence| sentence.atom == atom && sentence.sub == sub && sentence.hash.starts_with(&hash));
    if let Some(sentence) = found {
        return Ok(sentence);
    }
    let moved = outline.sentences.iter().find(|sentence| sentence.hash.starts_with(&hash));
    let hint = match moved {
        Some(sentence) => format!(
            "the base has no sentence {id}; a sentence with that content is now {}; retry with that id",
            sentence.id
        ),
        None => format!(
            "the base has no sentence {id} and no sentence with that content; call napl_state with depth full for the current ids"
        ),
    };
    Err(Refusal::new("sentence-not-found", at, hint))
}

pub fn resolve_section<'a>(outline: &'a Outline, anchor: &str, at: &str) -> Result<(usize, &'a Section), Refusal> {
    let matches = outline.sections_named(anchor);
    match matches.as_slice() {
        [only] => Ok((*only, &outline.sections[*only])),
        [] => {
            let known: Vec<&str> = outline.sections.iter().map(|section| section.anchor.as_str()).collect();
            Err(Refusal::new(
                "reference-unresolvable",
                at,
                format!("no section has the anchor {anchor:?}; the module's anchors are {}", known.join(", ")),
            ))
        }
        _ => Err(Refusal::new(
            "reference-unresolvable",
            at,
            format!("{} sections share the anchor {anchor:?}; address one through its parent path", matches.len()),
        )),
    }
}

pub fn inline_text(text: &str, at: &str) -> Result<String, Refusal> {
    let trimmed = text.trim();
    let refuse = |hint: &str| Err(Refusal::new("op-not-applicable", at, hint));
    if trimmed.is_empty() {
        return refuse("the text is empty; send the sentence itself");
    }
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return refuse("send the text as one line; napl places it in the paragraph");
    }
    if trimmed.starts_with('#') {
        return refuse("a sentence cannot start with #, which would make it a heading; use add-section for a new heading");
    }
    if trimmed.starts_with("```") {
        return refuse("a sentence cannot open a code fence");
    }
    Ok(trimmed.to_string())
}

pub fn heading_title(title: &str, at: &str) -> Result<String, Refusal> {
    let trimmed = title.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return Err(Refusal::new(
            "op-not-applicable",
            at,
            "a section title is one non-empty line",
        ));
    }
    if trimmed.contains("{#") {
        return Err(Refusal::new(
            "op-not-applicable",
            at,
            "a section title cannot contain {#, which would set an anchor; add-section takes the anchor in its anchor field and rename-section never changes an anchor",
        ));
    }
    Ok(trimmed.to_string())
}

pub fn resolve_heading<'a>(outline: &'a Outline, anchor: &str, at: &str) -> Result<(usize, &'a Section), Refusal> {
    let (position, section) = resolve_section(outline, anchor, at)?;
    if section.level == 0 {
        return Err(Refusal::new(
            "op-not-applicable",
            at,
            format!("{PREAMBLE} is the text before the first heading and has no heading to rename or remove; use remove-sentence for its sentences"),
        ));
    }
    Ok((position, section))
}

pub fn explicit_anchor(anchor: &str, at: &str) -> Result<String, Refusal> {
    let valid = is_anchor_name(anchor) && !anchor.bytes().any(|byte| byte.is_ascii_uppercase() || byte == b'.');
    if !valid {
        return Err(usage(
            at.to_string(),
            "an anchor uses lowercase letters, digits, -, _ and /, at most 100 of them",
        ));
    }
    Ok(anchor.to_string())
}

pub fn paragraph_at(base: &str, position: usize, block: &str) -> String {
    let before = &base[..position];
    let lead = if before.is_empty() || before.ends_with("\n\n") {
        ""
    } else if before.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    let tail = if position < base.len() { "\n" } else { "" };
    format!("{lead}{block}\n{tail}")
}

pub fn removal_start(base: &str, start: usize, end: usize) -> usize {
    let mut cursor = start;
    if end >= base.len() {
        while cursor >= 2 && base.as_bytes()[cursor - 2..cursor] == *b"\n\n" {
            cursor -= 1;
        }
    }
    cursor
}

pub fn new_section_anchor(outline: &Outline, title: &str, anchor: Option<&str>, at: &str) -> Result<String, Refusal> {
    let chosen = match anchor {
        Some(explicit) => explicit_anchor(explicit, &format!("{at}.anchor"))?,
        None => slug(title),
    };
    if chosen.is_empty() {
        return Err(Refusal::new(
            "op-not-applicable",
            format!("{at}.title"),
            "the title has no letters or digits to make an anchor from; add an anchor field or put words in the title",
        ));
    }
    if chosen == PREAMBLE {
        return Err(Refusal::new(
            "anchor-collision",
            format!("{at}.anchor"),
            format!("{PREAMBLE} names the text before the first heading; give the new section another anchor or title"),
        ));
    }
    if !outline.sections_named(&chosen).is_empty() {
        return Err(Refusal::new(
            "anchor-collision",
            format!("{at}.anchor"),
            format!("the module already has a section anchored {chosen:?}; give the new section a distinct explicit anchor or title"),
        ));
    }
    Ok(chosen)
}

pub fn apply_edits(base: &str, edits: &[Edit]) -> Result<String, Refusal> {
    let mut ordered = edits.to_vec();
    ordered.sort_by_key(|edit| (edit.start, edit.end, edit.op));
    for pair in ordered.windows(2) {
        if pair[1].start < pair[0].end {
            return Err(Refusal::new(
                "op-not-applicable",
                format!("ops[{}]", pair[1].op.max(pair[0].op)),
                format!(
                    "ops[{}] and ops[{}] change the same text; fold them into one op",
                    pair[0].op.min(pair[1].op),
                    pair[0].op.max(pair[1].op)
                ),
            ));
        }
    }
    let mut out = String::with_capacity(base.len());
    let mut cursor = 0;
    for edit in &ordered {
        out.push_str(&base[cursor..edit.start]);
        out.push_str(&edit.insert);
        cursor = edit.end;
    }
    out.push_str(&base[cursor..]);
    Ok(out)
}

fn collapsed(text: &str) -> String {
    text.split_whitespace().collect::<Vec<&str>>().join(" ")
}

fn added(anchor: &str, text: &Value) -> Option<(String, String)> {
    text.as_str()
        .map(|text| (anchor.to_string(), format!("+ {}", collapsed(text))))
}

pub fn targets(base: &str, result: &str, ops: &Value) -> BTreeSet<(String, String)> {
    let shape = outline(base);
    let held = |sentence: &Sentence| {
        let anchor = sentence
            .section
            .map_or(String::new(), |at| shape.sections[at].anchor.clone());
        (anchor, sentence.text.clone())
    };
    let mut found: BTreeSet<(String, String)> = sentence_diff(base, result)
        .removed
        .into_iter()
        .map(|text| (String::new(), text))
        .collect();
    for op in ops.as_array().into_iter().flatten() {
        let section = op["section"].as_str().unwrap_or_default();
        let heading = (section.to_string(), "#".to_string());
        match op["op"].as_str().unwrap_or_default() {
            "modify-sentence" | "remove-sentence" => found.extend(
                op["sentence"]
                    .as_str()
                    .and_then(|id| resolve_sentence(&shape, id, "sentence").ok())
                    .map(held),
            ),
            "add-sentence" => found.extend(added(section, &op["text"])),
            "add-section" => {
                let anchor = op["anchor"].as_str().map_or_else(
                    || slug(op["title"].as_str().unwrap_or_default()),
                    str::to_string,
                );
                found.extend(
                    op["sentences"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|text| added(&anchor, text)),
                );
            }
            "rename-section" => {
                found.insert(heading);
            }
            "remove-section" => {
                found.insert(heading);
                for at in shape.sections_named(section) {
                    found.extend(shape.sentences_within(at).into_iter().map(held));
                }
            }
            _ => {}
        }
    }
    found
}
