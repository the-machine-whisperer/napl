use std::collections::{BTreeMap, BTreeSet};

use napl_store::store_hash::ObjectKind;
use napl_store::store_linemap::align::{Alignment, Change};
use napl_store::store_linemap::fingerprint::{LineMap, Syntax};
use napl_store::store_linemap::object;
use serde_json::{json, Value};

use super::{line_map_of, line_pair, JoinedClaim, LiveClaim, ModuleKind, Recorded};
use crate::disk::Store;
use crate::error::Result;
use crate::objects::event_transition;
use crate::porcelain::causal_order;
use crate::reanchor::{file_hash_hex, Moved};
use crate::store_view::{get_json, ObjectSource as _};

pub type Lines = (u32, u32);

pub(super) const MEMBER: &str = "unexplained";

pub(super) fn read(entry: &Value) -> Option<Vec<Lines>> {
    match entry.get(MEMBER) {
        None => Some(Vec::new()),
        Some(marks) => marks
            .as_array()?
            .iter()
            .map(|mark| line_pair(&mark["lines"]))
            .collect(),
    }
}

pub(super) fn write(entry: &mut Value, marks: &[Lines]) {
    let Some(members) = entry.as_object_mut() else {
        return;
    };
    members.remove(MEMBER);
    if !marks.is_empty() {
        let rows: Vec<Value> = marks.iter().map(|lines| json!({"lines": lines})).collect();
        members.insert(MEMBER.to_string(), Value::Array(rows));
    }
}

fn holds(marks: &[Lines], line: u32) -> bool {
    marks
        .iter()
        .any(|(first, last)| *first <= line && line <= *last)
}

fn runs(lines: impl Iterator<Item = u32>) -> Vec<Lines> {
    let mut out: Vec<Lines> = Vec::new();
    for line in lines {
        match out.last_mut() {
            Some(run) if run.1 + 1 == line => run.1 = line,
            _ => out.push((line, line)),
        }
    }
    out
}

pub(super) fn without(marks: &[Lines], claimed: &[Option<Lines>]) -> Vec<Lines> {
    claimed.iter().fold(marks.to_vec(), |left, claim| {
        let Some((first, last)) = *claim else {
            return Vec::new();
        };
        left.into_iter()
            .flat_map(|(start, end)| {
                [
                    (start, end.min(first.saturating_sub(1))),
                    (start.max(last.saturating_add(1)), end),
                ]
            })
            .filter(|(start, end)| start <= end)
            .collect()
    })
}

fn beside(marks: &[Lines], others: &[Lines]) -> Vec<Lines> {
    without(marks, &others.iter().copied().map(Some).collect::<Vec<_>>())
}

fn union(mut marks: Vec<Lines>) -> Vec<Lines> {
    marks.sort_unstable();
    let mut out: Vec<Lines> = Vec::new();
    for (first, last) in marks {
        match out.last_mut() {
            Some(run) if first <= run.1.saturating_add(1) => run.1 = run.1.max(last),
            _ => out.push((first, last)),
        }
    }
    out
}

fn explained(before: &LineMap, landed: &LineMap, marks: &[Lines]) -> LineMap {
    let marked = |index: usize| holds(marks, index as u32 + 1);
    let alignment = Alignment::between(before, landed);
    let nothing_explained = alignment
        .new_changed
        .iter()
        .enumerate()
        .all(|(index, changed)| !*changed || marked(index));
    let end = Change {
        old: before.len(),
        old_len: 0,
        new: landed.len(),
        new_len: 0,
    };
    let mut prints: Vec<u32> = Vec::new();
    let mut at = 0;
    for change in alignment.changes.iter().chain([&end]) {
        prints.extend(
            (at..change.new)
                .filter(|index| !marked(*index))
                .map(|index| landed.prints[index]),
        );
        let gone = &before.prints[change.old..change.old + change.old_len];
        let arrived = change.new..change.new + change.new_len;
        at = arrived.end;
        if arrived.clone().all(marked) {
            if change.new_len > 0 || nothing_explained {
                prints.extend(gone);
            }
        } else if change.old_len == change.new_len {
            prints.extend(arrived.zip(gone).map(|(index, was)| {
                if marked(index) {
                    *was
                } else {
                    landed.prints[index]
                }
            }));
        } else {
            prints.extend(
                arrived
                    .filter(|index| !marked(*index))
                    .map(|index| landed.prints[index]),
            );
        }
    }
    LineMap::from_prints(landed.syntax, prints)
}

#[derive(Clone, PartialEq, Eq)]
struct Entry {
    line_map: String,
    marks: Vec<Lines>,
}

fn entry_of(store: &Store, state: &str, path: &str) -> Option<Entry> {
    let body = get_json(store, state, ObjectKind::ModuleState).ok()?;
    let entry = body["coverage"].get(path)?;
    Some(Entry {
        line_map: entry["lineMap"].as_str()?.to_string(),
        marks: read(entry)?,
    })
}

fn landings(store: &Store, state: &str) -> Option<Vec<(String, String)>> {
    let module = get_json(store, state, ObjectKind::ModuleState).ok()?["module"].clone();
    let head = store.head().ok()??;
    let mut out: Vec<(String, String)> = Vec::new();
    for event in causal_order(store, &head).ok()? {
        let name = event_transition(store, &event).ok()?;
        let transition = get_json(store, &name, ObjectKind::Transition).ok()?;
        if transition["module"] == module && transition["target"] == ModuleKind::Anchored.as_str() {
            out.push((
                transition["baseStateKey"].as_str()?.to_string(),
                transition["newState"].as_str()?.to_string(),
            ));
        }
    }
    Some(out)
}

fn explained_text(store: &Store, state: &str, path: &str, syntax: Syntax) -> Option<LineMap> {
    let decoded = |name: &str| {
        object::decode(&store.envelope(name).ok()??)
            .ok()
            .map(|decoded| decoded.map)
    };
    let history = landings(store, state)?;
    let mut end = history.len();
    let mut state = state.to_string();
    let mut entry = entry_of(store, &state, path)?;
    let mut marked: Vec<Entry> = Vec::new();
    let mut text = loop {
        if entry.marks.is_empty() {
            break decoded(&entry.line_map)?;
        }
        if marked.last() != Some(&entry) {
            marked.push(entry.clone());
        }
        let earlier = &history[..end];
        let at = earlier
            .iter()
            .rposition(|(_, new)| *new == state)
            .or_else(|| {
                earlier.iter().rposition(|(_, new)| {
                    entry_of(store, new, path).is_some_and(|held| held.line_map == entry.line_map)
                })
            })?;
        end = at;
        state.clone_from(&history[at].0);
        match entry_of(store, &state, path) {
            Some(held) => entry = held,
            None => break LineMap::from_prints(syntax, Vec::new()),
        }
    };
    for entry in marked.iter().rev() {
        text = explained(&text, &decoded(&entry.line_map)?, &entry.marks);
    }
    Some(text)
}

fn since_landing(
    landed: &LineMap,
    marks: &[Lines],
    explained: Option<&LineMap>,
    now: &LineMap,
) -> Vec<Lines> {
    let alignment = Alignment::between(landed, now);
    let mut flagged = alignment.new_changed.clone();
    for (old, new) in alignment.old_to_new.iter().enumerate() {
        if let Some(new) = new.filter(|_| holds(marks, old as u32 + 1)) {
            flagged[new] = true;
        }
    }
    if let Some(explained) = explained {
        let differs = Alignment::between(explained, now).new_changed;
        if !differs.contains(&true) {
            return Vec::new();
        }
        for (index, flag) in flagged.iter_mut().enumerate() {
            *flag = *flag && (differs[index] || !alignment.new_changed[index]);
        }
    }
    runs(
        flagged
            .iter()
            .enumerate()
            .filter(|(_, flag)| **flag)
            .map(|(index, _)| index as u32 + 1),
    )
}

pub(super) fn observed(
    store: &Store,
    recorded: &Recorded,
    current: &BTreeMap<String, Vec<u8>>,
    claims: &[LiveClaim],
    moved: &BTreeMap<String, Moved>,
) -> Result<BTreeMap<String, Vec<Option<Lines>>>> {
    let renamed: BTreeMap<&str, &str> = claims
        .iter()
        .filter_map(|claim| {
            let place = claim.place.as_ref()?;
            (place.path != claim.recorded.path)
                .then_some((place.path.as_str(), claim.recorded.path.as_str()))
        })
        .collect();
    let mut out: BTreeMap<String, Vec<Option<Lines>>> = BTreeMap::new();
    for (path, bytes) in current {
        let source = match moved.get(path) {
            Some(Moved::New) => {
                out.insert(path.clone(), vec![None]);
                continue;
            }
            Some(_) if !recorded.coverage.contains_key(path) => {
                renamed.get(path.as_str()).copied().unwrap_or(path)
            }
            _ => path,
        };
        let marks = recorded
            .unexplained
            .get(source)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let same = recorded
            .coverage
            .get(source)
            .is_some_and(|(hash, _)| *hash == file_hash_hex(bytes));
        if same && marks.is_empty() {
            continue;
        }
        let landed = line_map_of(store, recorded, source)?;
        let whole = |lines: &[Lines], count: usize| lines == [(1, count as u32)];
        let explained = if marks.is_empty() || (same && !whole(marks, landed.len())) {
            None
        } else {
            explained_text(store, &recorded.state_key, source, landed.syntax)
        };
        let (lines, count) = if same {
            (marks.to_vec(), landed.len())
        } else {
            let now = LineMap::from_bytes(bytes, Syntax::of_path(path));
            (
                since_landing(&landed, marks, explained.as_ref(), &now),
                now.len(),
            )
        };
        let unrecorded = whole(&lines, count) && explained.is_some_and(|text| text.is_empty());
        let found: Vec<Option<Lines>> = if unrecorded {
            vec![None]
        } else {
            lines.into_iter().map(Some).collect()
        };
        if !found.is_empty() {
            out.insert(path.clone(), found);
        }
    }
    Ok(out)
}

pub(super) fn joined(
    path: &str,
    sides: [&Value; 2],
    held: [&BTreeSet<JoinedClaim>; 2],
    surviving: &BTreeSet<JoinedClaim>,
) -> Option<Value> {
    let [ours, theirs] = sides;
    if ["fileHash", "lineMap"]
        .iter()
        .any(|member| ours[member] != theirs[member])
    {
        return None;
    }
    let (mine, yours) = (read(ours)?, read(theirs)?);
    let settled_by = |claims: &BTreeSet<JoinedClaim>| -> Vec<Option<Lines>> {
        claims
            .intersection(surviving)
            .filter(|(_, claimed, _)| claimed == path)
            .map(|(_, _, lines)| *lines)
            .collect()
    };
    let (alone, other) = (beside(&mine, &yours), beside(&yours, &mine));
    let marks = [
        beside(&mine, &alone),
        without(&alone, &settled_by(held[1])),
        without(&other, &settled_by(held[0])),
    ];
    let mut entry = ours.clone();
    write(&mut entry, &union(marks.concat()));
    Some(entry)
}
