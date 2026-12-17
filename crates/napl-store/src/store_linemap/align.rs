use std::collections::HashMap;

use super::fingerprint::{is_deep, loose_len_of, LineMap};
use super::xdiff::changed_between;

const INTER_HUNK_CONTEXT: usize = 3;

fn size_of(print: u32) -> Option<u64> {
    (!is_deep(print)).then(|| u64::from(loose_len_of(print)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Change {
    pub old: usize,
    pub old_len: usize,
    pub new: usize,
    pub new_len: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alignment {
    pub old_to_new: Vec<Option<usize>>,
    pub new_changed: Vec<bool>,
    pub changes: Vec<Change>,
}

impl Alignment {
    pub fn between(old: &LineMap, new: &LineMap) -> Alignment {
        let changed = changed_between(old, new);
        let mut old_to_new = vec![None; old.len()];
        let mut changes = Vec::new();
        let mut i = 0;
        let mut j = 0;
        while i < old.len() || j < new.len() {
            let old_changed = i < old.len() && changed.old[i];
            let new_changed = j < new.len() && changed.new[j];
            if old_changed || new_changed {
                let (start_old, start_new) = (i, j);
                while i < old.len() && changed.old[i] {
                    i += 1;
                }
                while j < new.len() && changed.new[j] {
                    j += 1;
                }
                changes.push(Change {
                    old: start_old,
                    old_len: i - start_old,
                    new: start_new,
                    new_len: j - start_new,
                });
            } else if i < old.len() && j < new.len() {
                old_to_new[i] = Some(j);
                i += 1;
                j += 1;
            } else {
                break;
            }
        }
        Alignment {
            old_to_new,
            new_changed: changed.new,
            changes,
        }
    }

    pub fn hunks(&self) -> Vec<&[Change]> {
        let mut hunks = Vec::new();
        let mut start = 0;
        for index in 1..=self.changes.len() {
            let closes = index == self.changes.len() || {
                let previous = &self.changes[index - 1];
                self.changes[index].old - (previous.old + previous.old_len) > INTER_HUNK_CONTEXT
            };
            if closes {
                hunks.push(&self.changes[start..index]);
                start = index;
            }
        }
        hunks
    }

    pub fn format_targets(&self, old: &LineMap, new: &LineMap) -> Option<HashMap<usize, usize>> {
        let mut targets = HashMap::new();
        for hunk in self.hunks() {
            let mut old_offset = 0u64;
            let mut new_offset = 0u64;
            let mut removed: Vec<(usize, u64, u64)> = Vec::new();
            let mut spans: Vec<(usize, u64, u64)> = Vec::new();
            for (index, change) in hunk.iter().enumerate() {
                if index > 0 {
                    let previous = &hunk[index - 1];
                    let old_start = previous.old + previous.old_len;
                    let new_start = previous.new + previous.new_len;
                    for step in 0..(change.old - old_start) {
                        let size = size_of(old.prints[old_start + step])?;
                        spans.push((new_start + step, new_offset, size));
                        new_offset += size;
                        old_offset += size;
                    }
                }
                for step in 0..change.old_len {
                    let size = size_of(old.prints[change.old + step])?;
                    removed.push((change.old + step, old_offset, size));
                    old_offset += size;
                }
                for step in 0..change.new_len {
                    let size = size_of(new.prints[change.new + step])?;
                    spans.push((change.new + step, new_offset, size));
                    new_offset += size;
                }
            }
            if old_offset != new_offset {
                return None;
            }
            for (line, offset, size) in removed {
                if size == 0 {
                    continue;
                }
                let target = spans.iter().find(|(_, start, span)| {
                    *span > 0 && *start <= offset && offset < start + span
                });
                if let Some((new_line, _, _)) = target {
                    targets.insert(line, *new_line);
                }
            }
        }
        Some(targets)
    }
}
