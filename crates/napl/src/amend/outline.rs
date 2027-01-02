use std::collections::{BTreeSet, HashMap, HashSet};

use napl_store::hash::content_hash;
use napl_store::store_blocks::{segment, SubSpanRecord, SEG_VERSION};
use napl_store::store_merge::atoms_of;

use crate::directive::split_docs;
use crate::source::{is_anchor_name, normalize_body, MAX_NAME_CHARS};

pub const PREAMBLE: &str = "_preamble";

const ID_HASH_DIGITS: usize = 16;
const MAX_PATH_BYTES: usize = 10 * MAX_NAME_CHARS;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sentence {
    pub id: String,
    pub atom: u32,
    pub sub: u32,
    pub hash: String,
    pub start: usize,
    pub text_end: usize,
    pub end: usize,
    pub line_start: u32,
    pub line_end: u32,
    pub text: String,
    pub section: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub anchor: String,
    pub title: String,
    pub level: usize,
    pub explicit: bool,
    pub start: usize,
    pub heading_end: usize,
    pub body_end: usize,
    pub end: usize,
    pub parent: Option<usize>,
}

struct Heading {
    start: usize,
    line_end: usize,
    level: usize,
    title: String,
    anchor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outline {
    pub sections: Vec<Section>,
    pub sentences: Vec<Sentence>,
    pub atoms: Vec<(usize, usize)>,
    pub length: usize,
}

impl Outline {
    pub fn sections_named(&self, anchor: &str) -> Vec<usize> {
        self.sections
            .iter()
            .enumerate()
            .filter(|(_, section)| section.anchor == anchor)
            .map(|(index, _)| index)
            .collect()
    }

    pub fn sentences_of(&self, section: usize) -> Vec<&Sentence> {
        self.sentences
            .iter()
            .filter(|sentence| sentence.section == Some(section))
            .collect()
    }

    pub fn sentences_within(&self, section: usize) -> Vec<&Sentence> {
        let (start, end) = (self.sections[section].start, self.sections[section].end);
        self.sentences
            .iter()
            .filter(|sentence| sentence.start >= start && sentence.start < end)
            .collect()
    }

    pub fn contains(&self, outer: usize, inner: usize) -> bool {
        outer == inner
            || (self.sections[outer].level > 0
                && self.sections[outer].start < self.sections[inner].start
                && self.sections[inner].start < self.sections[outer].end)
    }

    pub fn heading_from(&self, position: usize) -> Option<&Section> {
        self.sections
            .iter()
            .find(|section| section.level > 0 && section.start >= position)
    }

    pub fn siblings(&self, atom: u32) -> Vec<&Sentence> {
        self.sentences
            .iter()
            .filter(|sentence| sentence.atom == atom)
            .collect()
    }

    pub fn atom_range(&self, atom: u32) -> (usize, usize) {
        self.atoms[atom as usize]
    }
}

pub fn sentence_id(atom: u32, sub: u32, hash: &str) -> String {
    format!("{atom}.{sub}:{}", &hash[..ID_HASH_DIGITS.min(hash.len())])
}

pub fn slug(title: &str) -> String {
    let mut out = String::new();
    for character in title.trim().to_lowercase().chars() {
        if character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_' {
            out.push(character);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

pub fn split_heading(line: &str) -> (usize, String, Option<String>) {
    let level = line.bytes().take_while(|byte| *byte == b'#').count();
    let rest = line[level..].trim();
    if let Some(open) = rest.rfind("{#") {
        let anchor = rest[open + 2..]
            .strip_suffix('}')
            .map(str::trim)
            .filter(|id| is_anchor_name(id));
        if let Some(anchor) = anchor {
            return (
                level,
                rest[..open].trim().to_string(),
                Some(anchor.to_string()),
            );
        }
    }
    (level, rest.to_string(), None)
}

pub fn outline(text: &str) -> Outline {
    let index = segment(text, SEG_VERSION);
    let body_start = body_start(text);
    let atoms: Vec<(usize, usize)> = index
        .atoms
        .iter()
        .map(|atom| (atom.byte_start as usize, atom.byte_end as usize))
        .collect();
    let mut sections = heading_sections(text, &atoms, body_start);
    if let Some(preamble) = preamble_section(text, &sections, &atoms, body_start) {
        for section in &mut sections {
            section.parent = section.parent.map(|parent| parent + 1);
        }
        sections.insert(0, preamble);
    }
    let sentences = index
        .sub_spans
        .iter()
        .map(|record| sentence_of(text, record, &sections, body_start))
        .collect();
    Outline {
        sections,
        sentences,
        atoms,
        length: text.len(),
    }
}

pub fn section_anchors(text: &str) -> BTreeSet<String> {
    let mut end = 0;
    let atoms: Vec<(usize, usize)> = atoms_of(text)
        .iter()
        .map(|atom| {
            let start = end;
            end += atom.text.len();
            (start, end)
        })
        .collect();
    heading_sections(text, &atoms, body_start(text))
        .into_iter()
        .map(|section| section.anchor)
        .collect()
}

fn preamble_section(
    text: &str,
    sections: &[Section],
    atoms: &[(usize, usize)],
    body_start: usize,
) -> Option<Section> {
    let first = sections.first().map_or(text.len(), |section| section.start);
    let present = atoms.iter().any(|(start, end)| {
        *start >= body_start && *start < first && !text[*start..*end].trim().is_empty()
    });
    present.then(|| Section {
        anchor: PREAMBLE.to_string(),
        title: String::new(),
        level: 0,
        explicit: false,
        start: body_start,
        heading_end: body_start,
        body_end: first,
        end: first,
        parent: None,
    })
}

fn body_start(text: &str) -> usize {
    let mut lines = text.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return 0;
    };
    if first.trim_end_matches(['\r', '\n']) != "---" {
        return 0;
    }
    let mut offset = first.len();
    for line in lines {
        offset += line.len();
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return offset;
        }
    }
    0
}

fn fenced_lines(text: &str, body_start: usize) -> Vec<(u32, u32)> {
    split_docs(&normalize_body(&text[body_start..])).map_or_else(
        |_| Vec::new(),
        |split| {
            split
                .docs
                .iter()
                .map(|fence| (fence.line_start, fence.line_end))
                .collect()
        },
    )
}

fn headings_of(text: &str, atoms: &[(usize, usize)], body_start: usize) -> Vec<Heading> {
    let fenced = fenced_lines(text, body_start);
    let (mut counted, mut line) = (body_start, 1);
    atoms
        .iter()
        .map(|(start, _)| *start)
        .filter(|start| *start >= body_start && text.as_bytes().get(*start) == Some(&b'#'))
        .filter(|start| {
            line += text[counted..*start].matches('\n').count() as u32;
            counted = *start;
            let fence = fenced.get(fenced.partition_point(|(_, last)| *last < line));
            fence.is_none_or(|(first, _)| *first > line)
        })
        .map(|start| {
            let line_end = text[start..]
                .find('\n')
                .map_or(text.len(), |offset| start + offset);
            let (level, title, anchor) = split_heading(&text[start..line_end]);
            Heading {
                start,
                line_end,
                level,
                title,
                anchor,
            }
        })
        .collect()
}

fn heading_sections(text: &str, atoms: &[(usize, usize)], body_start: usize) -> Vec<Section> {
    let headings = headings_of(text, atoms, body_start);
    let mut sections: Vec<Section> = Vec::with_capacity(headings.len());
    let mut open: Vec<usize> = Vec::new();
    for (position, heading) in headings.iter().enumerate() {
        let body_end = headings
            .get(position + 1)
            .map_or(text.len(), |next| next.start);
        while let Some(&last) = open
            .last()
            .filter(|&&last| sections[last].level >= heading.level)
        {
            sections[last].end = heading.start;
            open.pop();
        }
        let parent = open.last().copied();
        open.push(position);
        sections.push(Section {
            explicit: heading.anchor.is_some(),
            anchor: heading.anchor.clone().unwrap_or_default(),
            title: heading.title.clone(),
            level: heading.level,
            start: heading.start,
            heading_end: heading.line_end,
            body_end,
            end: text.len(),
            parent,
        });
    }
    assign_anchors(&mut sections);
    sections
}

fn positional(position: usize) -> String {
    format!("section-{}", position + 1)
}

fn assign_anchors(sections: &mut [Section]) {
    let raw: Vec<String> = sections
        .iter()
        .map(|section| slug(&section.title))
        .collect();
    let slugs: Vec<String> = raw
        .iter()
        .enumerate()
        .map(|(position, own)| {
            if own.is_empty() {
                positional(position)
            } else {
                own.clone()
            }
        })
        .collect();
    let mut bases: Vec<String> = sections
        .iter()
        .zip(&slugs)
        .map(|(section, own)| {
            if section.explicit {
                section.anchor.clone()
            } else {
                own.clone()
            }
        })
        .collect();
    let explicit: HashSet<String> = sections
        .iter()
        .filter(|section| section.explicit)
        .map(|section| section.anchor.clone())
        .collect();
    let mut titled: HashMap<&str, usize> = HashMap::new();
    for own in &slugs {
        *titled.entry(own).or_default() += 1;
    }
    for position in 0..sections.len() {
        if sections[position].explicit {
            continue;
        }
        let own = slugs[position].as_str();
        let shared = !raw[position].is_empty() && (titled[own] > 1 || explicit.contains(own));
        let candidate = if shared {
            heading_path(sections, &bases, position)
        } else {
            Some(own.to_string())
        };
        sections[position].anchor = match candidate {
            Some(taken) if explicit.contains(&taken) => {
                bases[position] = positional(position);
                bases[position].clone()
            }
            Some(free) => free,
            None => positional(position),
        };
    }
}

fn heading_path(sections: &[Section], bases: &[String], position: usize) -> Option<String> {
    let mut chain = vec![bases[position].as_str()];
    let mut length = bases[position].len();
    let mut cursor = sections[position].parent;
    while let Some(parent) = cursor {
        length += 1 + bases[parent].len();
        if length > MAX_PATH_BYTES {
            return None;
        }
        chain.push(&bases[parent]);
        cursor = sections[parent].parent;
    }
    chain.reverse();
    Some(chain.join("."))
}

fn sentence_of(
    text: &str,
    record: &SubSpanRecord,
    sections: &[Section],
    body_start: usize,
) -> Sentence {
    let start = record.byte_start as usize;
    let end = record.byte_end as usize;
    let body = &text[start..end];
    let text_end = start + body.trim_end().len();
    let hash = content_hash(&text[start..text_end]);
    Sentence {
        id: sentence_id(record.parent_atom_index, record.sub_index, &hash),
        atom: record.parent_atom_index,
        sub: record.sub_index,
        hash,
        start,
        text_end,
        end,
        line_start: record.line_start,
        line_end: record.line_start + text[start..text_end].matches('\n').count() as u32,
        text: body.split_whitespace().collect::<Vec<&str>>().join(" "),
        section: sections
            .partition_point(|section| section.start <= start)
            .checked_sub(1)
            .filter(|&index| start >= body_start && start < sections[index].body_end),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_heading_path_is_never_longer_than_its_bound() {
        let long = "t".repeat(2 * MAX_PATH_BYTES);
        let shape = outline(&format!("# {long}\n## a\nx.\n## a\ny.\n# b\n## a\nz.\n"));
        let anchors: Vec<&str> = shape
            .sections
            .iter()
            .map(|section| section.anchor.as_str())
            .collect();
        assert_eq!(
            anchors,
            [long.as_str(), "section-2", "section-3", "b", "b.a"]
        );
        let ends: Vec<usize> = shape.sections.iter().map(|section| section.end).collect();
        assert_eq!(
            ends,
            [
                ends[2],
                ends[1],
                shape.sections[3].start,
                shape.length,
                shape.length
            ]
        );
    }
}
