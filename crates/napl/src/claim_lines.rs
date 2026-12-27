//! The fingerprints a shared proposal carries: those of the lines it claims and
//! of no others, and how a reader with nothing else follows a claim with them.

use std::collections::{BTreeMap, BTreeSet};

use napl_store::store_hash::{object_name, ObjectKind};
use napl_store::store_kinds::validate_payload;
use napl_store::store_linemap::fingerprint::{LineMap, Syntax};
use serde_json::{json, Map, Value};

use crate::canon::canonical_bytes;
use crate::kinds::lines_json;
use crate::reanchor::file_hash_hex;
use crate::reconcile::without;
use crate::store_view::{get_object, ObjectSource};

const SALT_USE: &str = "napl claim-lines salt";

pub(crate) type Span = (u32, u32);

/// What is left of one claim in the files as they stand: the claims it became,
/// and the runs of its drafted lines that none of them took over.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Placed {
    pub moved: Vec<Value>,
    pub cut: Vec<Span>,
}

struct Known {
    salt: String,
    prints: BTreeMap<u32, u32>,
    repeated: BTreeSet<u32>,
}

pub(crate) fn claimed_lines(claim: &Value) -> Option<Span> {
    let pair = claim["lines"].as_array()?;
    let line = |at: usize| {
        pair.get(at)?
            .as_u64()
            .and_then(|line| u32::try_from(line).ok())
    };
    Some((line(0)?, line(1)?))
}

pub(crate) fn salt(key: &[u8; 32], id: &str, path: &str) -> String {
    crate::proposals::hmac_hex(key, &format!("{SALT_USE}\0{id}\0{path}"))
}

fn union(mut spans: Vec<Span>) -> Vec<Span> {
    spans.retain(|(first, last)| *first >= 1 && first <= last);
    spans.sort_unstable();
    let mut joined: Vec<Span> = Vec::new();
    for (first, last) in spans {
        match joined.last_mut() {
            Some(open) if first <= open.1.saturating_add(1) => open.1 = open.1.max(last),
            _ => joined.push((first, last)),
        }
    }
    joined
}

fn claimed(draft: &Value) -> BTreeMap<&str, Vec<Span>> {
    let mut by_path: BTreeMap<&str, Vec<Span>> = BTreeMap::new();
    for claim in draft["attribution"].as_array().into_iter().flatten() {
        if let (Some(path), Some(span)) = (claim["path"].as_str(), claimed_lines(claim)) {
            by_path.entry(path).or_default().push(span);
        }
    }
    by_path
}

fn held_in(record: &Value) -> Option<Known> {
    let mut prints = BTreeMap::new();
    for run in record["runs"].as_array()? {
        let first = u32::try_from(run[0].as_u64()?).ok()?;
        for (offset, print) in run[1].as_array()?.iter().enumerate() {
            let line = first.checked_add(u32::try_from(offset).ok()?)?;
            prints.insert(line, u32::try_from(print.as_u64()?).ok()?);
        }
    }
    Some(Known {
        salt: record["salt"].as_str()?.to_string(),
        prints,
        repeated: serde_json::from_value(record["repeated"].clone()).ok()?,
    })
}

/// The lines whose fingerprint stands on more than one line of the file.
fn repeated_in(prints: &BTreeMap<u32, u32>) -> BTreeSet<u32> {
    let mut count: BTreeMap<u32, usize> = BTreeMap::new();
    for print in prints.values() {
        *count.entry(*print).or_default() += 1;
    }
    prints
        .iter()
        .filter(|(_, print)| count[*print] > 1)
        .map(|(line, _)| *line)
        .collect()
}

/// A draft of this machine knows every line of a claimed file; one read from the
/// store knows what the record it names holds.
fn known(draft: &Value, path: &str) -> Option<Known> {
    let drafted = || {
        let anchor = &draft["anchors"][path];
        if anchor["fileHash"] != draft["claimFiles"][path] {
            return None;
        }
        let prints: Vec<u32> = serde_json::from_value(anchor["prints"].clone()).ok()?;
        let prints: BTreeMap<u32, u32> = (1..).zip(prints).collect();
        Some(Known {
            salt: draft["claimSalts"][path].as_str()?.to_string(),
            repeated: repeated_in(&prints),
            prints,
        })
    };
    drafted().or_else(|| held_in(&draft["claimRecords"][path]))
}

fn runs(prints: &BTreeMap<u32, u32>, spans: &[Span]) -> Vec<(u32, Vec<u32>)> {
    let mut runs: Vec<(u32, Vec<u32>)> = Vec::new();
    for (first, last) in spans {
        for (line, print) in prints.range(first..=last) {
            match runs.last_mut() {
                Some((start, held)) if *start as usize + held.len() == *line as usize => {
                    held.push(*print)
                }
                _ => runs.push((*line, vec![*print])),
            }
        }
    }
    runs
}

/// The record of each claimed file the draft can make one for, as canonical
/// bytes: the lines its claims name now, and not one more.
fn records(draft: &Value) -> BTreeMap<String, Vec<u8>> {
    let mut spans = claimed(draft);
    draft["claimFiles"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(path, hash)| {
            let known = known(draft, path)?;
            let lines = union(spans.remove(path.as_str()).unwrap_or_default());
            let runs = runs(&known.prints, &lines);
            let repeated: Vec<u32> = lines
                .iter()
                .flat_map(|(first, last)| known.repeated.range(first..=last))
                .copied()
                .collect();
            let record = json!({
                "v": 1,
                "fileHash": hash,
                "salt": known.salt,
                "runs": runs,
                "repeated": repeated,
            });
            Some((path.clone(), canonical_bytes(&record)))
        })
        .collect()
}

fn name_of(record: &[u8]) -> Value {
    json!(object_name(ObjectKind::ClaimLines, record))
}

/// The `claimFiles` and `claimLines` members of the draft's proposal object. A
/// proposal read from the store and not revised keeps the two it came with, so
/// that it keeps its name.
pub(crate) fn members(draft: &Value) -> Vec<(&'static str, Value)> {
    let Some(mut files) = draft["claimFiles"].as_object().cloned() else {
        return Vec::new();
    };
    let revised = draft["revised"] == true;
    if revised {
        let spans = claimed(draft);
        files.retain(|path, _| spans.contains_key(path.as_str()));
    }
    if files.is_empty() {
        return Vec::new();
    }
    let lines = match draft["claimLines"].as_object().filter(|_| !revised) {
        Some(named) => Some(named.clone()),
        None => {
            let built = records(draft);
            files
                .keys()
                .map(|path| Some((path.clone(), name_of(built.get(path)?))))
                .collect::<Option<Map<String, Value>>>()
        }
    };
    let mut members = vec![("claimFiles", Value::Object(files))];
    members.extend(lines.map(|lines| ("claimLines", Value::Object(lines))));
    members
}

/// The record payloads a proposal object names, to be published with it.
pub(crate) fn published<'a>(
    draft: &Value,
    proposal: &'a Value,
) -> impl Iterator<Item = Vec<u8>> + 'a {
    records(draft)
        .into_iter()
        .filter(|(path, record)| proposal["claimLines"][path] == name_of(record))
        .map(|(_, record)| record)
}

/// The records a stored proposal names, by path. One that is missing or damaged
/// is left out, and its claims are then judged without it.
pub(crate) fn stored(source: &dyn ObjectSource, proposal: &Value) -> Map<String, Value> {
    proposal["claimLines"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(path, name)| {
            let (kind, payload) = get_object(source, name.as_str()?).ok()?;
            if kind != ObjectKind::ClaimLines || validate_payload(kind, &payload).is_err() {
                return None;
            }
            Some((path.clone(), serde_json::from_slice(&payload).ok()?))
        })
        .collect()
}

/// `(at in wanted, at in now, length)` of each stretch of `wanted` that is found
/// exactly once and holds a line that stood `once` at drafting: at each line the
/// longest run starting there that `now` holds, and where there is none, several
/// or only repeated lines, on to the next line.
fn stretches(wanted: &[u32], once: &[bool], now: &[u32]) -> Vec<(usize, usize, usize)> {
    let mut longest = vec![(0, 0, 0); wanted.len()];
    let mut below = vec![0; now.len() + 1];
    let mut row = vec![0; now.len() + 1];
    for (at, print) in wanted.iter().enumerate().rev() {
        for (place, held) in now.iter().enumerate() {
            row[place] = if held == print {
                below[place + 1] + 1
            } else {
                0
            };
            let (length, found, _) = longest[at];
            if row[place] > length {
                longest[at] = (row[place], 1, place);
            } else if row[place] == length && length > 0 {
                longest[at].1 = found + 1;
            }
        }
        std::mem::swap(&mut below, &mut row);
    }
    let mut placed = Vec::new();
    let mut at = 0;
    while at < wanted.len() {
        match longest[at] {
            (length, 1, place) if once[at..at + length].contains(&true) => {
                placed.push((at, place, length));
                at += length;
            }
            _ => at += 1,
        }
    }
    placed
}

/// The claim's lines in the order drafted and whether each stood once in the
/// file, or `None` when the record does not hold every one of them for the file
/// `claimFiles` names.
fn wanted(draft: &Value, path: &str, (first, last): Span) -> Option<(Vec<u32>, Vec<bool>)> {
    let record = &draft["claimRecords"][path];
    if record["fileHash"] != draft["claimFiles"][path] {
        return None;
    }
    let known = held_in(record)?;
    (first..=last)
        .map(|line| Some((*known.prints.get(&line)?, !known.repeated.contains(&line))))
        .collect()
}

/// Follow a claim of a draft that holds no fingerprints of its own for the file.
pub(crate) fn place(draft: &Value, claim: &Value, current: &BTreeMap<String, Vec<u8>>) -> Placed {
    let stands = || Placed {
        moved: vec![claim.clone()],
        cut: Vec::new(),
    };
    let path = claim["path"].as_str().unwrap_or_default();
    let Some(bytes) = current.get(path) else {
        return Placed::default();
    };
    let Some(span) = claimed_lines(claim) else {
        return stands();
    };
    if draft["claimFiles"][path].as_str() == Some(&file_hash_hex(bytes)) {
        return stands();
    }
    let Some((wanted, once)) = wanted(draft, path, span) else {
        return Placed::default();
    };
    let now = LineMap::from_bytes(bytes, Syntax::of_path(path)).prints;
    let mut cut = vec![span];
    let mut spots: BTreeSet<Span> = BTreeSet::new();
    for (at, place, length) in stretches(&wanted, &once, &now) {
        let first = span.0 + at as u32;
        cut = without(cut, (first, first + length as u32 - 1));
        spots.insert((place as u32 + 1, (place + length) as u32));
    }
    let moved: Vec<Value> = spots
        .into_iter()
        .map(|spot| {
            let mut one = claim.clone();
            one["lines"] = lines_json(Some(spot));
            one
        })
        .collect();
    if moved.is_empty() {
        cut.clear();
    }
    Placed { moved, cut }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: &str = "a = 1\nb = 2\nc = 3\nd = 4\n";

    fn prints(text: &str) -> Vec<u32> {
        LineMap::from_bytes(text.as_bytes(), Syntax::Python).prints
    }

    fn found(wanted: &str, now: &str) -> Vec<(usize, usize, usize)> {
        let wanted = prints(wanted);
        stretches(&wanted, &vec![true; wanted.len()], &prints(now))
    }

    #[test]
    fn a_stretch_of_lines_that_repeated_at_drafting_is_not_placed() {
        let (wanted, now) = (prints("a = 1\nb = 2\n"), prints("b = 2\nx\na = 1\n"));
        let placed = |once: [bool; 2]| stretches(&wanted, &once, &now);
        assert_eq!(placed([true, true]), [(0, 2, 1), (1, 0, 1)]);
        assert_eq!(placed([true, false]), [(0, 2, 1)]);
        assert_eq!(placed([false, false]), []);
        assert_eq!(stretches(&wanted, &[false, true], &wanted), [(0, 0, 2)]);
        let file = (1..).zip(prints("a = 1\nb = 2\na = 1\n")).collect();
        assert_eq!(repeated_in(&file), BTreeSet::from([1, 3]));
    }

    #[test]
    fn the_longest_stretch_is_placed_only_where_it_stands_once() {
        assert_eq!(found(CODE, CODE), [(0, 0, 4)]);
        assert_eq!(
            found(CODE, "a = 1\nb = 2\nc = 30\nd = 4\n"),
            [(0, 0, 2), (3, 3, 1)]
        );
        assert_eq!(found("a = 1\n", "a = 1\nx\na = 1\n"), []);
        assert_eq!(
            found("a = 1\nb = 2\n", "a = 1\nx\na = 1\nb = 2\n"),
            [(0, 2, 2)],
            "a stretch is judged whole, not line by line"
        );
        assert_eq!(
            found("a = 1\nb = 2\n", "a = 1\nb = 2\nx\na = 1\nb = 2\n"),
            []
        );
        assert_eq!(found(CODE, ""), []);
    }

    fn draft(record: Value) -> Value {
        json!({"claimFiles": {"a.py": "f"}, "claimRecords": {"a.py": record}})
    }

    #[test]
    fn a_record_of_another_file_or_short_of_a_line_counts_only_on_the_claimed_bytes() {
        let claim = json!({"path": "a.py", "lines": [2, 3]});
        let moved = BTreeMap::from([("a.py".to_string(), format!("x\n{CODE}").into_bytes())]);
        let record = |file: &str, first: u32, held: &[u32]| {
            draft(
                json!({"v": 1, "fileHash": file, "salt": "s", "runs": [[first, held]], "repeated": []}),
            )
        };
        let all = prints(CODE);
        let whole = place(&record("f", 2, &all[1..3]), &claim, &moved);
        assert_eq!(whole.moved, [json!({"path": "a.py", "lines": [3, 4]})]);
        assert!(whole.cut.is_empty(), "{whole:?}");
        for unusable in [
            record("g", 2, &all[1..3]),
            record("f", 2, &all[1..2]),
            json!({"claimFiles": {"a.py": "f"}}),
        ] {
            assert_eq!(place(&unusable, &claim, &moved), Placed::default());
        }
        let file = json!({"path": "a.py", "lines": "file"});
        assert_eq!(
            place(&json!({}), &file, &moved).moved,
            std::slice::from_ref(&file)
        );
        assert_eq!(
            place(&json!({}), &file, &BTreeMap::new()),
            Placed::default()
        );
    }

    #[test]
    fn a_record_names_the_union_of_the_claimed_lines_and_no_other() {
        let lines: BTreeMap<u32, u32> = (1..=9).map(|line| (line, line * 10)).collect();
        let spans = union(vec![(4, 5), (2, 2), (3, 3), (5, 6), (8, 12), (0, 1)]);
        assert_eq!(spans, [(2, 6), (8, 12)]);
        assert_eq!(
            runs(&lines, &spans),
            [(2, vec![20, 30, 40, 50, 60]), (8, vec![80, 90])]
        );
    }
}
