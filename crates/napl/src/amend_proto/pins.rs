use super::ops::{apply_edits, Edit};
use super::outline::{outline, Outline, Section};
use super::refusal::Refusal;

pub struct Survivor {
    base: usize,
    start: usize,
}

pub fn survivors(shape: &Outline, removed: &[usize], edits: &[Edit]) -> Vec<Survivor> {
    shape
        .sections
        .iter()
        .enumerate()
        .filter(|(_, section)| section.level > 0)
        .filter(|(index, _)| !removed.iter().any(|outer| shape.contains(*outer, *index)))
        .filter_map(|(index, section)| shifted(edits, section.start).map(|start| Survivor { base: index, start }))
        .collect()
}

pub fn keep_anchors(shape: &Outline, survivors: Vec<Survivor>, text: String) -> Result<String, Refusal> {
    let mut text = text;
    let mut tracked = survivors;
    for _ in 0..=shape.sections.len() {
        let current = outline(&text);
        let moved = moved_sections(shape, &tracked, &current)?;
        if moved.is_empty() {
            return Ok(text);
        }
        let pins: Vec<Edit> = moved
            .iter()
            .map(|(section, old)| pin_edit(&text, section, old))
            .collect();
        tracked = tracked
            .into_iter()
            .filter_map(|survivor| {
                shifted(&pins, survivor.start).map(|start| Survivor {
                    base: survivor.base,
                    start,
                })
            })
            .collect();
        text = apply_edits(&text, &pins)?;
    }
    Err(Refusal::new(
        "anchor-collision",
        "result",
        "the anchors of existing sections keep moving while they are pinned; send fewer structural ops in one proposal",
    ))
}

fn moved_sections<'a>(
    shape: &'a Outline,
    tracked: &[Survivor],
    current: &'a Outline,
) -> Result<Vec<(&'a Section, &'a str)>, Refusal> {
    let mut moved = Vec::new();
    for survivor in tracked {
        let before = &shape.sections[survivor.base];
        let found = current
            .sections
            .iter()
            .find(|section| section.level > 0 && section.start == survivor.start);
        let Some(after) = found else {
            return Err(Refusal::new(
                "op-not-applicable",
                "ops",
                format!(
                    "the ops would turn the heading of section {:?} into body text; keep the headings of the sections the ops do not name",
                    before.anchor
                ),
            ));
        };
        if after.anchor != before.anchor {
            if after.explicit {
                return Err(Refusal::new(
                    "anchor-collision",
                    "result",
                    format!(
                        "section {:?} would become {:?} and its heading already sets an anchor, so the old anchor cannot be pinned",
                        before.anchor, after.anchor
                    ),
                ));
            }
            moved.push((after, before.anchor.as_str()));
        }
    }
    Ok(moved)
}

fn pin_edit(text: &str, section: &Section, old: &str) -> Edit {
    let end = section.start + text[section.start..section.heading_end].trim_end().len();
    Edit {
        start: end,
        end,
        insert: format!(" {{#{old}}}"),
        op: 0,
    }
}

fn shifted(edits: &[Edit], start: usize) -> Option<usize> {
    let mut added = 0;
    let mut cut = 0;
    for edit in edits {
        if edit.end <= start {
            added += edit.insert.len();
            cut += edit.end - edit.start;
        } else if edit.start < start {
            return None;
        }
    }
    Some(start + added - cut)
}
