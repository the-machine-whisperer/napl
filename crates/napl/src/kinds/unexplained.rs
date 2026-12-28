use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use napl_store::store_hash::{verify_object, ObjectKind};
use napl_store::store_linemap::align::{Alignment, Change};
use napl_store::store_linemap::fingerprint::{LineMap, Syntax};
use napl_store::store_linemap::object;
use serde_json::{json, Map, Value};

use super::{line_map_of, line_pair, lines_json, JoinedClaim, LiveClaim, ModuleKind, Recorded};
use crate::disk::Store;
use crate::error::Result;
use crate::reanchor::{file_hash_hex, Moved};
use crate::store_view::{get_json, ObjectSource as _};
use crate::workspace::glob_matches;

pub type Lines = (u32, u32);

pub type Gap = (u32, u32);

pub(super) const MEMBER: &str = "unexplained";

const DELETED: &str = "deleted";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Marks {
    pub lines: Vec<Lines>,
    pub gone: Vec<Gap>,
}

impl Marks {
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.gone.is_empty()
    }
}

pub(super) fn read(entry: &Value) -> Option<Marks> {
    let mut marks = Marks::default();
    let Some(rows) = entry.get(MEMBER) else {
        return Some(marks);
    };
    for row in rows.as_array()? {
        let (first, last) = line_pair(&row["lines"])?;
        match row.get(DELETED) {
            None => marks.lines.push((first, last)),
            Some(count) => {
                let count = u32::try_from(count.as_u64()?).ok()?;
                if first != last || count == 0 {
                    return None;
                }
                marks.gone.push((first, count));
            }
        }
    }
    Some(marks)
}

pub(super) fn rows(lines: &[Option<Lines>], gone: &[Gap]) -> Vec<Value> {
    let mut listed: Vec<(Option<Lines>, u32)> = lines.iter().map(|run| (*run, 0)).collect();
    listed.extend(
        gone.iter()
            .map(|(line, count)| (Some((*line, *line)), *count)),
    );
    listed.sort_unstable();
    listed
        .into_iter()
        .map(|(run, count)| {
            let mut row = json!({"lines": lines_json(run)});
            if count > 0 {
                row[DELETED] = json!(count);
            }
            row
        })
        .collect()
}

pub(super) fn write(entry: &mut Value, marks: &Marks) {
    let Some(members) = entry.as_object_mut() else {
        return;
    };
    members.remove(MEMBER);
    if !marks.is_empty() {
        let lines: Vec<Option<Lines>> = marks.lines.iter().copied().map(Some).collect();
        members.insert(MEMBER.to_string(), Value::Array(rows(&lines, &marks.gone)));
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

pub fn reaches(claimed: Option<Lines>, line: u32) -> bool {
    claimed.is_none_or(|(first, last)| first <= line.saturating_add(1) && line <= last)
}

pub(super) fn still_gone(gone: &[Gap], claimed: &[Option<Lines>]) -> Vec<Gap> {
    gone.iter()
        .filter(|(line, _)| !claimed.iter().any(|lines| reaches(*lines, *line)))
        .copied()
        .collect()
}

fn gathered(gaps: impl IntoIterator<Item = Gap>) -> Vec<Gap> {
    let mut out: BTreeMap<u32, u32> = BTreeMap::new();
    for (line, count) in gaps {
        *out.entry(line).or_default() += count;
    }
    out.into_iter().collect()
}

fn gap_line(change: &Change) -> u32 {
    (change.new as u32).max(1)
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

fn explained(before: &LineMap, landed: &LineMap, marks: &Marks) -> LineMap {
    let marked = |index: usize| holds(&marks.lines, index as u32 + 1);
    let alignment = Alignment::between(before, landed);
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
        let kept = if change.new_len == 0 {
            let line = gap_line(change);
            marks.gone.iter().any(|(marked, _)| *marked == line)
        } else {
            arrived.clone().all(marked)
        };
        if kept {
            prints.extend(gone);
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
    marks: Marks,
}

fn entry_of(store: &Store, state: &str, path: &str) -> Option<Option<Entry>> {
    let body = get_json(store, state, ObjectKind::ModuleState).ok()?;
    let Some(entry) = body["coverage"].get(path) else {
        return Some(None);
    };
    Some(Some(Entry {
        line_map: entry["lineMap"].as_str()?.to_string(),
        marks: read(entry)?,
    }))
}

#[derive(Clone)]
struct Step {
    base: String,
    next: String,
}

fn step_of(module: &Value, name: &str, bytes: &[u8]) -> Option<Step> {
    let header = bytes.split(|byte| *byte == b'\n').next()?;
    let kind = header.split(|byte| *byte == b' ').nth(1)?;
    if kind != ObjectKind::Transition.as_wire().as_bytes() {
        return None;
    }
    let body: Value = serde_json::from_slice(&verify_object(name, bytes).ok()?.payload).ok()?;
    let base = body["baseStateKey"]
        .as_str()
        .filter(|base| !base.is_empty())?;
    (body["module"] == *module && body["target"] == ModuleKind::Anchored.as_str()).then_some(Step {
        base: base.to_string(),
        next: body["newState"].as_str()?.to_string(),
    })
}

fn landings(store: &Store, state: &str) -> Option<Vec<Step>> {
    let module = get_json(store, state, ObjectKind::ModuleState).ok()?["module"].clone();
    let mut out: Vec<Step> = Vec::new();
    for name in store.names().ok()? {
        let bytes = store.envelope(&name).ok().flatten();
        out.extend(bytes.and_then(|bytes| step_of(&module, &name, &bytes)));
    }
    Some(out)
}

fn led_to(
    store: &Store,
    history: &[Step],
    state: &str,
    path: &str,
    entry: &Entry,
) -> Option<Vec<Step>> {
    let named: Vec<Step> = history
        .iter()
        .filter(|step| step.next == state)
        .cloned()
        .collect();
    if !named.is_empty() {
        return Some(named);
    }
    let mut same_bytes = Vec::new();
    for step in history {
        let holds = |entry_at: Option<Entry>| {
            entry_at.is_some_and(|found| found.line_map == entry.line_map)
        };
        if holds(entry_of(store, &step.next, path)?) && !holds(entry_of(store, &step.base, path)?) {
            same_bytes.push(Step {
                base: step.base.clone(),
                next: state.to_string(),
            });
        }
    }
    (!same_bytes.is_empty()).then_some(same_bytes)
}

fn decoded(store: &Store, name: &str) -> Option<LineMap> {
    object::decode(&store.envelope(name).ok()??)
        .ok()
        .map(|decoded| decoded.map)
}

const TEXT_LIMIT: usize = 8;

/// The path a file of `next` had in `base`, when a landing between them only
/// moved it: the recorded files of the same bytes that left and came, paired in
/// path order.
fn moved_from(store: &Store, base: &str, next: &str, path: &str) -> Option<String> {
    let coverage = |state: &str| {
        let body = get_json(store, state, ObjectKind::ModuleState).ok()?;
        body["coverage"].as_object().cloned()
    };
    let (was, is) = (coverage(base)?, coverage(next)?);
    let hash = is.get(path)?.get("fileHash")?;
    if was.contains_key(path) || hash.as_str()? == file_hash_hex(b"") {
        return None;
    }
    let only_in = |one: &Map<String, Value>, other: &Map<String, Value>| {
        let mut paths: Vec<String> = one
            .iter()
            .filter(|(name, entry)| {
                !other.contains_key(*name) && entry.get("fileHash") == Some(hash)
            })
            .map(|(name, _)| name.clone())
            .collect();
        paths.sort_unstable();
        paths
    };
    let at = only_in(&is, &was).iter().position(|name| name == path)?;
    only_in(&was, &is).get(at).cloned()
}

/// One file of one state.
type At = (String, String);

fn explained_text(
    store: &Store,
    history: &[Step],
    state: &str,
    path: &str,
    syntax: Syntax,
) -> Option<LineMap> {
    let mut entries: BTreeMap<At, Option<Entry>> = BTreeMap::new();
    let mut steps: Vec<(At, At)> = Vec::new();
    let mut found: Vec<(At, LineMap)> = Vec::new();
    let wanted = (state.to_string(), path.to_string());
    let mut open = vec![wanted.clone()];
    while let Some(at) = open.pop() {
        if entries.contains_key(&at) {
            continue;
        }
        let entry = entry_of(store, &at.0, &at.1)?;
        match &entry {
            None => found.push((at.clone(), LineMap::from_prints(syntax, Vec::new()))),
            Some(entry) if entry.marks.is_empty() => {
                found.push((at.clone(), decoded(store, &entry.line_map)?));
            }
            Some(entry) => {
                for step in led_to(store, history, &at.0, &at.1, entry)? {
                    let moved = moved_from(store, &step.base, &at.0, &at.1);
                    let before = (step.base, moved.unwrap_or_else(|| at.1.clone()));
                    open.push(before.clone());
                    steps.push((before, at.clone()));
                }
            }
        }
        entries.insert(at, entry);
    }
    let mut texts: BTreeMap<At, Vec<LineMap>> = BTreeMap::new();
    while let Some((at, text)) = found.pop() {
        let held = texts.entry(at.clone()).or_default();
        if held.contains(&text) {
            continue;
        }
        if held.len() == TEXT_LIMIT {
            return None;
        }
        held.push(text.clone());
        for (_, next) in steps.iter().filter(|(before, _)| *before == at) {
            let Some(entry) = &entries[next] else {
                continue;
            };
            let reached = if entries[&at].as_ref() == Some(entry) {
                text.clone()
            } else {
                explained(&text, &decoded(store, &entry.line_map)?, &entry.marks)
            };
            found.push((next.clone(), reached));
        }
    }
    let mut reached = texts.remove(&wanted)?;
    (reached.len() == 1).then(|| reached.remove(0))
}

fn differing(text: &LineMap, now: &LineMap) -> (Vec<Lines>, Vec<Gap>) {
    let alignment = Alignment::between(text, now);
    let gaps = alignment
        .changes
        .iter()
        .filter(|change| change.new_len == 0)
        .map(|change| (gap_line(change), change.old_len as u32));
    (flagged(&alignment.new_changed), gathered(gaps))
}

fn flagged(lines: &[bool]) -> Vec<Lines> {
    runs(
        lines
            .iter()
            .enumerate()
            .filter(|(_, flag)| **flag)
            .map(|(index, _)| index as u32 + 1),
    )
}

fn carried(landed: &LineMap, marks: &Marks, now: &LineMap) -> (Vec<Lines>, Vec<Gap>) {
    let alignment = Alignment::between(landed, now);
    let mut lines = alignment.new_changed;
    for (old, new) in alignment.old_to_new.iter().enumerate() {
        if let Some(new) = new.filter(|_| holds(&marks.lines, old as u32 + 1)) {
            lines[new] = true;
        }
    }
    let moved = marks.gone.iter().map(|(line, count)| {
        let before = alignment.old_to_new.iter().take(*line as usize);
        let stands = before.rev().flatten().next();
        (stands.map_or(1, |index| *index as u32 + 1), *count)
    });
    let (_, gone) = differing(landed, now);
    (flagged(&lines), gathered(moved.chain(gone)))
}

#[derive(Default)]
pub(super) struct Found {
    pub unexplained: BTreeMap<String, Vec<Option<Lines>>>,
    pub deleted: BTreeMap<String, Vec<Gap>>,
}

fn gone<'a>(
    recorded: &'a Recorded,
    current: &BTreeMap<String, Vec<u8>>,
    covers: &'a [String],
    renamed: &'a BTreeMap<String, String>,
) -> impl Iterator<Item = &'a String> + 'a {
    let carried: BTreeSet<&str> = current
        .keys()
        .filter(|path| !recorded.coverage.contains_key(*path))
        .filter_map(|path| renamed.get(path).map(String::as_str))
        .collect();
    let absent: Vec<&String> = recorded
        .coverage
        .keys()
        .filter(|path| !current.contains_key(*path))
        .collect();
    absent.into_iter().filter(move |path| {
        !carried.contains(path.as_str()) && covers.iter().any(|glob| glob_matches(glob, path))
    })
}

/// Where each file that changed its name came from: the ones a claim followed,
/// and the covered files that moved with the same bytes and took no claim along,
/// paired in path order. A file moved whole is no new file.
pub(super) fn carried_over(
    recorded: &Recorded,
    current: &BTreeMap<String, Vec<u8>>,
    covers: &[String],
    claims: &[LiveClaim],
    moved: &mut BTreeMap<String, Moved>,
) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = claims
        .iter()
        .filter_map(|claim| {
            let place = claim.place.as_ref()?;
            (place.path != claim.recorded.path)
                .then(|| (place.path.clone(), claim.recorded.path.clone()))
        })
        .collect();
    let taken: BTreeSet<&String> = out.values().collect();
    let mut left: BTreeMap<&str, VecDeque<&String>> = BTreeMap::new();
    for (path, (hash, _)) in &recorded.coverage {
        if !current.contains_key(path)
            && !taken.contains(path)
            && covers.iter().any(|glob| glob_matches(glob, path))
        {
            left.entry(hash).or_default().push_back(path);
        }
    }
    let arrived: Vec<(String, String)> = current
        .iter()
        .filter(|(path, bytes)| moved.get(*path) == Some(&Moved::New) && !bytes.is_empty())
        .filter_map(|(path, bytes)| {
            let from = left.get_mut(file_hash_hex(bytes).as_str())?.pop_front()?;
            Some((path.clone(), from.clone()))
        })
        .collect();
    for (path, _) in &arrived {
        moved.insert(path.clone(), Moved::Lines(Vec::new()));
    }
    out.extend(arrived);
    out
}

pub(super) fn observed(
    store: &Store,
    recorded: &Recorded,
    current: &BTreeMap<String, Vec<u8>>,
    covers: &[String],
    renamed: &BTreeMap<String, String>,
    moved: &BTreeMap<String, Moved>,
) -> Result<Found> {
    let history = OnceCell::new();
    let mut out = Found::default();
    let nothing = Vec::new();
    let absent = gone(recorded, current, covers, renamed).map(|path| (path, &nothing));
    for (path, bytes) in current.iter().chain(absent) {
        let source = match moved.get(path) {
            Some(Moved::New) => {
                out.unexplained.insert(path.clone(), vec![None]);
                continue;
            }
            Some(_) if !recorded.coverage.contains_key(path) => renamed.get(path).unwrap_or(path),
            _ => path,
        };
        let marks = Marks {
            lines: recorded
                .unexplained
                .get(source)
                .cloned()
                .unwrap_or_default(),
            gone: recorded.deleted.get(source).cloned().unwrap_or_default(),
        };
        let same = recorded
            .coverage
            .get(source)
            .is_some_and(|(hash, _)| *hash == file_hash_hex(bytes));
        if same && marks.is_empty() {
            continue;
        }
        let landed = line_map_of(store, recorded, source)?;
        let whole = |lines: &[Lines], count: usize| lines == [(1, count as u32)];
        let explained = if marks.is_empty() || (same && !whole(&marks.lines, landed.len())) {
            None
        } else {
            history
                .get_or_init(|| landings(store, &recorded.state_key))
                .as_deref()
                .and_then(|history| {
                    explained_text(store, history, &recorded.state_key, source, landed.syntax)
                })
                .filter(|text| {
                    let count = |gaps: &[Gap]| gaps.iter().map(|(_, gone)| gone).sum::<u32>();
                    count(&marks.gone) <= count(&differing(text, &landed).1)
                })
        };
        let (lines, gone, count) = if same {
            (marks.lines, marks.gone, landed.len())
        } else {
            let now = LineMap::from_bytes(bytes, Syntax::of_path(path));
            let (lines, gone) = match &explained {
                Some(text) => differing(text, &now),
                None => carried(&landed, &marks, &now),
            };
            (lines, gone, now.len())
        };
        let unrecorded = whole(&lines, count) && explained.is_some_and(|text| text.is_empty());
        let found: Vec<Option<Lines>> = if unrecorded {
            vec![None]
        } else {
            lines.into_iter().map(Some).collect()
        };
        if !found.is_empty() {
            out.unexplained.insert(path.clone(), found);
        }
        if !gone.is_empty() {
            out.deleted.insert(path.clone(), gone);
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
    let (claimed, spoken) = (settled_by(held[1]), settled_by(held[0]));
    let (alone, other) = (
        beside(&mine.lines, &yours.lines),
        beside(&yours.lines, &mine.lines),
    );
    let lines = [
        beside(&mine.lines, &alone),
        without(&alone, &claimed),
        without(&other, &spoken),
    ];
    let mut gone: BTreeMap<u32, u32> = BTreeMap::new();
    for (side, others, settled) in [
        (&mine.gone, &yours.gone, &claimed),
        (&yours.gone, &mine.gone, &spoken),
    ] {
        let (both, one): (Vec<Gap>, Vec<Gap>) = side
            .iter()
            .partition(|(line, _)| others.iter().any(|(other, _)| other == line));
        for (line, count) in both.into_iter().chain(still_gone(&one, settled)) {
            let held = gone.entry(line).or_default();
            *held = count.max(*held);
        }
    }
    let mut entry = ours.clone();
    write(
        &mut entry,
        &Marks {
            lines: union(lines.concat()),
            gone: gone.into_iter().collect(),
        },
    );
    Some(entry)
}
