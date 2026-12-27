use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use napl_store::store_merge::{
    atoms_of, merge_modules, sentences_of, Conflict, ModuleInput, Modules, Outcome,
};
use serde_json::{json, Value};

use super::outline::section_anchors;
use crate::source::parse_source;

const MODULE_KEY: &str = "module";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overlap {
    pub level: &'static str,
    pub base: String,
    pub current: Option<String>,
    pub proposed: Option<String>,
}

impl Overlap {
    pub fn to_json(&self) -> Value {
        json!({
            "level": self.level,
            "base": self.base,
            "current": self.current,
            "proposed": self.proposed,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rebase {
    Clean { text: String, altered: bool },
    Conflict(Vec<Overlap>),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SentenceDiff {
    pub removed: Vec<String>,
    pub added: Vec<String>,
}

impl SentenceDiff {
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty() && self.added.is_empty()
    }

    pub fn changed(&self) -> usize {
        self.removed.len().max(self.added.len())
    }
}

fn sentences(text: &str) -> Vec<String> {
    atoms_of(text)
        .iter()
        .flat_map(|atom| sentences_of(&atom.text))
        .map(|sentence| collapsed(&sentence))
        .filter(|sentence| !sentence.is_empty())
        .collect()
}

fn collapsed(text: &str) -> String {
    text.split_whitespace().collect::<Vec<&str>>().join(" ")
}

#[derive(Default)]
pub struct Readings {
    sentences: BTreeMap<String, Rc<Vec<String>>>,
    anchors: BTreeMap<String, Rc<BTreeSet<String>>>,
}

fn once<T>(kept: &mut BTreeMap<String, Rc<T>>, text: &str, read: fn(&str) -> T) -> Rc<T> {
    if let Some(found) = kept.get(text) {
        return Rc::clone(found);
    }
    let found = Rc::new(read(text));
    kept.insert(text.to_string(), Rc::clone(&found));
    found
}

fn counted(sentences: &[String]) -> BTreeMap<&str, usize> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for sentence in sentences {
        *counts.entry(sentence.as_str()).or_default() += 1;
    }
    counts
}

fn beyond(sentences: &[String], other: &[String]) -> Vec<String> {
    let mut left = counted(other);
    sentences
        .iter()
        .filter(|sentence| match left.get_mut(sentence.as_str()) {
            Some(count) if *count > 0 => {
                *count -= 1;
                false
            }
            _ => true,
        })
        .cloned()
        .collect()
}

fn difference(before: &[String], after: &[String]) -> SentenceDiff {
    SentenceDiff {
        removed: beyond(before, after),
        added: beyond(after, before),
    }
}

pub fn sentence_diff(base: &str, result: &str) -> SentenceDiff {
    difference(&sentences(base), &sentences(result))
}

pub fn holds(base: &str, result: &str, text: &str) -> bool {
    keeps(&sentences(base), &sentences(result), &sentences(text))
}

fn keeps(before: &[String], after: &[String], text: &[String]) -> bool {
    let diff = difference(before, after);
    let (wanted, found) = (counted(after), counted(text));
    let count = |counts: &BTreeMap<&str, usize>, sentence: &String| {
        counts.get(sentence.as_str()).copied().unwrap_or(0)
    };
    diff.added
        .iter()
        .all(|sentence| count(&found, sentence) >= count(&wanted, sentence))
        && diff
            .removed
            .iter()
            .all(|sentence| count(&found, sentence) <= count(&wanted, sentence))
}

fn padded(text: &str) -> String {
    format!("{}\n\n", text.trim_end_matches('\n'))
}

fn side(text: &str) -> Modules {
    Modules::from([(
        MODULE_KEY.to_string(),
        ModuleInput {
            source: padded(text),
            generated: None,
        },
    )])
}

fn overlap(conflict: &Conflict) -> Overlap {
    let level = conflict.level();
    let shown = |text: &Option<String>| text.as_deref().map(|text| text.trim().to_string());
    match conflict {
        Conflict::Sentence {
            base, ours, theirs, ..
        }
        | Conflict::Atom {
            base, ours, theirs, ..
        } => Overlap {
            level,
            base: base.trim().to_string(),
            current: shown(ours),
            proposed: shown(theirs),
        },
        Conflict::FrontmatterScalar {
            field,
            base,
            ours,
            theirs,
            ..
        } => Overlap {
            level,
            base: format!("{field}: {base}"),
            current: Some(format!("{field}: {ours}")),
            proposed: Some(format!("{field}: {theirs}")),
        },
        Conflict::Module {
            base, ours, theirs, ..
        } => Overlap {
            level,
            base: base.clone().unwrap_or_default(),
            current: ours.clone(),
            proposed: theirs.clone(),
        },
        Conflict::Generated { .. } => Overlap {
            level,
            base: String::new(),
            current: None,
            proposed: None,
        },
    }
}

fn moved_anchors(
    base: &BTreeSet<String>,
    current: &BTreeSet<String>,
    result: &BTreeSet<String>,
    merged: &BTreeSet<String>,
) -> Vec<Overlap> {
    current
        .union(result)
        .filter(|anchor| {
            !base.contains(*anchor) || (current.contains(*anchor) && result.contains(*anchor))
        })
        .filter(|anchor| !merged.contains(*anchor))
        .map(|anchor| Overlap {
            level: "section",
            base: format!("#{anchor}"),
            current: current.contains(anchor).then(|| format!("#{anchor}")),
            proposed: result.contains(anchor).then(|| format!("#{anchor}")),
        })
        .collect()
}

pub fn rebase(module_path: &str, base: &str, current: &str, result: &str) -> Rebase {
    rebase_with(&mut Readings::default(), module_path, base, current, result)
}

pub fn rebase_with(
    readings: &mut Readings,
    module_path: &str,
    base: &str,
    current: &str,
    result: &str,
) -> Rebase {
    if current == base {
        return Rebase::Clean {
            text: result.to_string(),
            altered: false,
        };
    }
    let before = once(&mut readings.sentences, base, sentences);
    let after = sentences(result);
    let now = once(&mut readings.sentences, current, sentences);
    if keeps(&before, &after, &now) {
        return Rebase::Clean {
            text: current.to_string(),
            altered: false,
        };
    }
    let merged = match merge_modules(&side(base), &side(current), &side(result)) {
        Outcome::Merged(modules) => modules.get(MODULE_KEY).map(|module| module.source.clone()),
        Outcome::Conflicted { conflicts, .. } => {
            return Rebase::Conflict(conflicts.iter().map(overlap).collect())
        }
    };
    let ending = &current[current.trim_end_matches('\n').len()..];
    let text = format!(
        "{}{ending}",
        merged.unwrap_or_default().trim_end_matches('\n')
    );
    let moved = moved_anchors(
        &once(&mut readings.anchors, base, section_anchors),
        &once(&mut readings.anchors, current, section_anchors),
        &section_anchors(result),
        &section_anchors(&text),
    );
    if !moved.is_empty() {
        return Rebase::Conflict(moved);
    }
    if let Err(err) = parse_source(module_path, &text) {
        return Rebase::Conflict(vec![Overlap {
            level: "module",
            base: format!("the merged prompt would not parse: {}", err.detail),
            current: None,
            proposed: None,
        }]);
    }
    Rebase::Clean {
        altered: !keeps(&before, &after, &sentences(&text)),
        text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str =
        "---\nmodule: m\ndeps: [a]\ntargets: [rust]\n---\n# M\n\nOne stays. Two stays.\n";

    fn change(from: &str, to: &str) -> String {
        assert!(BASE.contains(from));
        BASE.replace(from, to)
    }

    #[test]
    fn disjoint_sentences_of_one_paragraph_and_paragraphs_at_one_place_both_survive() {
        let result = change("One stays.", "One moves.");
        let rebased = rebase("m.napl", BASE, &change("Two stays.", "Two moves."), &result);
        let text = change("One stays. Two stays.", "One moves. Two moves.");
        assert_eq!(
            rebased,
            Rebase::Clean {
                text,
                altered: false
            }
        );
        let (left, right) = (format!("{BASE}\nLeft.\n"), format!("{BASE}\nRight.\n"));
        let merged = rebase("m.napl", BASE, &left, &right);
        assert_eq!(
            merged,
            rebase("m.napl", BASE, &right, &left),
            "the order of approval does not matter"
        );
        assert!(
            matches!(merged, Rebase::Clean { altered: false, text } if text.contains("Left.\n\nRight.\n") || text.contains("Right.\n\nLeft.\n"))
        );
    }

    #[test]
    fn a_merge_that_rewrites_what_the_approver_saw_is_marked_and_an_overlap_names_its_sentences() {
        let result = change("deps: [a]", "deps: [a, b]");
        let rebased = rebase(
            "m.napl",
            BASE,
            &change("deps: [a]", "deps: [a, c]"),
            &result,
        );
        let text = change("deps: [a]", "deps: [a, b, c]");
        assert_eq!(
            rebased,
            Rebase::Clean {
                text,
                altered: true
            }
        );
        let Rebase::Conflict(overlaps) = rebase(
            "m.napl",
            BASE,
            &change("One stays.", "One goes."),
            &change("One stays.", "One moves."),
        ) else {
            panic!("one sentence changed twice is a conflict");
        };
        assert_eq!(overlaps[0].base, "One stays.");
        assert_eq!(overlaps[0].current.as_deref(), Some("One goes."));
        assert_eq!(overlaps[0].proposed.as_deref(), Some("One moves."));
    }
}
