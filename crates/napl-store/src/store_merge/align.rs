//! Alignment of one side against the base, and the three-way walk over a
//! sequence of atoms or sentences.

use std::collections::BTreeMap;

use sha2::{Digest, Sha256};

/// What one side did to one base element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op<T> {
    Keep,
    Replace(T),
    Delete,
}

/// One side aligned against the base: an op per base element, and the inserts
/// before each base position (the last slot is after the final element).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Aligned<T> {
    pub ops: Vec<Op<T>>,
    pub inserts: Vec<Vec<T>>,
}

fn lcs_matches<T: PartialEq>(base: &[T], side: &[T]) -> Vec<(usize, usize)> {
    let cols = side.len() + 1;
    let mut table = vec![0u32; (base.len() + 1) * cols];
    for i in (0..base.len()).rev() {
        for j in (0..side.len()).rev() {
            table[i * cols + j] = if base[i] == side[j] {
                table[(i + 1) * cols + j + 1] + 1
            } else {
                table[(i + 1) * cols + j].max(table[i * cols + j + 1])
            };
        }
    }
    let mut matches: Vec<(usize, usize)> = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < base.len() && j < side.len() {
        if base[i] == side[j] {
            matches.push((i, j));
            i += 1;
            j += 1;
        } else if table[(i + 1) * cols + j] >= table[i * cols + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    matches.push((base.len(), side.len()));
    matches
}

/// Align a side against the base by the longest common subsequence of exact
/// elements. Between two matches the first `min` elements of the two gaps pair
/// up as replacements, an unpaired base element is a deletion and an unpaired
/// side element is an insertion at the gap's end.
pub fn align<T: PartialEq + Clone>(base: &[T], side: &[T]) -> Aligned<T> {
    let mut ops: Vec<Op<T>> = vec![Op::Keep; base.len()];
    let mut inserts: Vec<Vec<T>> = vec![Vec::new(); base.len() + 1];
    let (mut base_cursor, mut side_cursor) = (0, 0);
    for (match_base, match_side) in lcs_matches(base, side) {
        let base_gap = match_base - base_cursor;
        let side_gap = match_side - side_cursor;
        let paired = base_gap.min(side_gap);
        for offset in 0..base_gap {
            ops[base_cursor + offset] = if offset < paired {
                Op::Replace(side[side_cursor + offset].clone())
            } else {
                Op::Delete
            };
        }
        inserts[match_base].extend(side[side_cursor + paired..match_side].iter().cloned());
        base_cursor = match_base + 1;
        side_cursor = match_side + 1;
    }
    Aligned { ops, inserts }
}

/// The hex SHA-256 of an element's exact bytes, the order simultaneous inserts
/// take.
pub fn content_hash(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Merge the inserts both sides made at one position. One side's inserts alone
/// keep their order and their duplicates. When both sides insert, the result is
/// the multiset union (an element is kept as many times as the side that has it
/// most often does, so an insert both sides made counts once), ordered by
/// content hash, so the result does not depend on which side is ours.
pub fn merge_inserts(ours: &[String], theirs: &[String]) -> Vec<String> {
    if ours.is_empty() {
        return theirs.to_vec();
    }
    if theirs.is_empty() {
        return ours.to_vec();
    }
    let mut copies: BTreeMap<&str, usize> = BTreeMap::new();
    for side in [ours, theirs] {
        let mut counted: BTreeMap<&str, usize> = BTreeMap::new();
        for text in side {
            *counted.entry(text.as_str()).or_default() += 1;
        }
        for (text, count) in counted {
            let kept = copies.entry(text).or_default();
            *kept = (*kept).max(count);
        }
    }
    let mut union: Vec<String> = copies
        .into_iter()
        .flat_map(|(text, count)| std::iter::repeat_n(text.to_string(), count))
        .collect();
    union.sort_by_cached_key(|text| (content_hash(text), text.clone()));
    union
}

/// The callback the walk hands a base element both sides changed differently.
pub type Descend<'a, C> = dyn FnMut(usize, &str, Option<&str>, Option<&str>) -> Vec<Piece<C>> + 'a;

/// One piece of a merged sequence: text, or a conflict the caller describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece<C> {
    Text(String),
    Conflict(C),
}

/// The three-way walk over a base sequence. `descend` is called for a base
/// element both sides changed differently, with the base index and each side's
/// replacement (`None` for a deletion).
pub fn merge_sequence<C>(
    base: &[String],
    ours: &[String],
    theirs: &[String],
    descend: &mut Descend<'_, C>,
) -> Vec<Piece<C>> {
    let aligned_ours = align(base, ours);
    let aligned_theirs = align(base, theirs);
    let mut out: Vec<Piece<C>> = Vec::new();
    for index in 0..=base.len() {
        for text in merge_inserts(&aligned_ours.inserts[index], &aligned_theirs.inserts[index]) {
            out.push(Piece::Text(text));
        }
        let Some(base_text) = base.get(index) else {
            break;
        };
        match (&aligned_ours.ops[index], &aligned_theirs.ops[index]) {
            (Op::Keep, Op::Keep) => out.push(Piece::Text(base_text.clone())),
            (Op::Keep, Op::Replace(text)) | (Op::Replace(text), Op::Keep) => {
                out.push(Piece::Text(text.clone()))
            }
            (Op::Replace(o), Op::Replace(t)) if o == t => out.push(Piece::Text(o.clone())),
            (Op::Delete, Op::Delete) | (Op::Delete, Op::Keep) | (Op::Keep, Op::Delete) => {}
            (o, t) => out.extend(descend(index, base_text, replaced(o), replaced(t))),
        }
    }
    out
}

fn replaced(op: &Op<String>) -> Option<&str> {
    match op {
        Op::Replace(text) => Some(text.as_str()),
        _ => None,
    }
}
