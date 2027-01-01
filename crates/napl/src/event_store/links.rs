use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::layout::{
    create_private_file, make_dirs, segments_dir, workspace_dir, workspace_id, BASE_VARIABLE,
    SECRET,
};
use super::origin::HARNESS_ORIGIN;
use super::reader::{self, Record};
use super::{clock, record, snapshot, ulid, writer};
use crate::workspace::find_workspace_root;

pub const REMINDER_MARKER: &str = "napl stop reminder:";
pub const PROMPT_EVENT: &str = "prompt";
pub const DELEGATION_EVENT: &str = "subagent-start";
pub const STOP_EVENT: &str = "stop";
pub const SESSION_END_EVENT: &str = "session-end";
pub const NO_HOOK_GAP: &str = "no-hook-events";
pub const HOOKS_MISSING_GAP: &str = "hooks-missing";
const ACTIVE_SLACK_MILLIS: u64 = 10 * 60 * 1000;
const TOOL_DONE_EVENT: &str = "post-tool";
const CHANGES_RECORD: &str = "changes";
const EDITING_TOOLS: [&str; 16] = [
    "apply_patch",
    "create",
    "create_file",
    "delete",
    "delete_file",
    "edit",
    "edit_file",
    "file_change",
    "multiedit",
    "notebookedit",
    "rename_file",
    "search_replace",
    "str_replace",
    "str_replace_editor",
    "write",
    "write_file",
];
const RECENT_SEGMENTS: usize = 2000;
const STOP_WINDOW: usize = 4096;
const STOP_CHUNK: usize = 128;
const SECRET_BYTES: usize = 32;
const SET_ASIDE: &str = "deferred";
pub const QUOTES: &str = "quotes";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptEvent {
    pub id: String,
    pub harness: String,
    pub session: String,
    pub turn: Option<String>,
    pub parent: Option<String>,
    pub prompt: String,
    pub at: String,
    pub edited_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventLookup {
    Known(Vec<PromptEvent>),
    Unknown(Vec<String>),
    NoStore,
}

struct Indexed {
    event: PromptEvent,
    agent: Option<String>,
    delegated: bool,
    generated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Activity {
    pub spans: Vec<(u64, u64)>,
    pub edited_paths: BTreeSet<String>,
}

struct Disposed {
    outcome: String,
    reason: Option<String>,
}

struct Journal {
    events: Vec<Indexed>,
    disposed: BTreeMap<String, Disposed>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Aside {
    pub event: PromptEvent,
    pub disposition: String,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Undecided {
    pub open: Vec<PromptEvent>,
    pub aside: Vec<Aside>,
}

pub fn hooks_marker(harness: &str) -> String {
    format!("{HOOKS_MISSING_GAP}-{harness}")
}

pub(crate) fn canonical(workspace: &Path) -> PathBuf {
    let resolved = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    find_workspace_root(&resolved).unwrap_or(resolved)
}

pub fn data_dir(workspace: &Path) -> io::Result<PathBuf> {
    let home = crate::hook::data_home().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("neither XDG_DATA_HOME nor {BASE_VARIABLE} names an absolute data home"),
        )
    })?;
    Ok(workspace_dir(&home, &workspace_id(&canonical(workspace))))
}

fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn relative(root: &Path, path: &str) -> String {
    Path::new(path).strip_prefix(root).map_or_else(
        |_| path.strip_prefix("./").unwrap_or(path).to_string(),
        |inside| inside.to_string_lossy().into_owned(),
    )
}

fn edited(root: &Path, event: &Value) -> Vec<String> {
    let Some(tool) = event.get("tool") else {
        return Vec::new();
    };
    let name = text(tool, "name").unwrap_or_default().to_ascii_lowercase();
    if !EDITING_TOOLS.contains(&name.as_str()) {
        return Vec::new();
    }
    tool.get("paths")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|path| relative(root, path))
        .collect()
}

fn owner(events: &[Indexed], event: &Value) -> Option<usize> {
    let session = text(event, "session").unwrap_or_default();
    let turn = text(event, "turn");
    let agent = event.get("agent").and_then(|agent| text(agent, "id"));
    let delegated = agent.as_deref().and_then(|agent| {
        events.iter().rposition(|candidate| {
            candidate.delegated
                && candidate.event.session == session
                && candidate.agent.as_deref() == Some(agent)
        })
    });
    let found = delegated.or_else(|| {
        events.iter().rposition(|candidate| {
            let same_turn = match (&turn, &candidate.event.turn) {
                (Some(left), Some(right)) => left == right,
                _ => true,
            };
            !candidate.delegated && candidate.event.session == session && same_turn
        })
    });
    found.map(|index| attributed(events, index))
}

fn attributed(events: &[Indexed], index: usize) -> usize {
    if !events[index].generated {
        return index;
    }
    let session = &events[index].event.session;
    events[..index]
        .iter()
        .rposition(|candidate| {
            !candidate.delegated && !candidate.generated && &candidate.event.session == session
        })
        .unwrap_or(index)
}

fn list(known: &mut Vec<String>, paths: impl IntoIterator<Item = String>) {
    let mut held: HashSet<String> = known.iter().cloned().collect();
    known.extend(paths.into_iter().filter(|path| held.insert(path.clone())));
}

fn position(events: &[Indexed], id: &str) -> Option<usize> {
    events
        .iter()
        .rposition(|candidate| candidate.event.id == id)
        .map(|index| attributed(events, index))
}

fn prompt_event(id: &str, event: &Value) -> Option<Indexed> {
    let name = text(event, "event")?;
    let prompt = text(event, "prompt").unwrap_or_default();
    let delegated = name == DELEGATION_EVENT;
    let wanted = match name.as_str() {
        PROMPT_EVENT => !prompt.starts_with(REMINDER_MARKER),
        DELEGATION_EVENT => !prompt.is_empty(),
        _ => false,
    };
    wanted.then(|| Indexed {
        event: PromptEvent {
            id: id.to_string(),
            harness: text(event, "harness").unwrap_or_default(),
            session: text(event, "session").unwrap_or_default(),
            turn: text(event, "turn"),
            parent: text(event, "parent"),
            prompt,
            at: text(event, "at").unwrap_or_default(),
            edited_paths: Vec::new(),
        },
        agent: event.get("agent").and_then(|agent| text(agent, "id")),
        delegated,
        generated: text(event, "origin").as_deref() == Some(HARNESS_ORIGIN),
    })
}

fn journal(records: &[Record], root: &Path) -> Journal {
    let mut events: Vec<Indexed> = Vec::new();
    let mut disposed = BTreeMap::new();
    for found in records {
        match record::kind_of(&found.value) {
            Some("event") => {
                let event = &found.value["event"];
                if let Some(indexed) = prompt_event(&found.id, event) {
                    events.push(indexed);
                } else if event.get("event").and_then(Value::as_str) == Some(TOOL_DONE_EVENT) {
                    let paths = edited(root, event);
                    if let Some(index) = owner(&events, event) {
                        list(&mut events[index].event.edited_paths, paths);
                    }
                }
            }
            Some(CHANGES_RECORD) => {
                let target = found.value.get("event").and_then(Value::as_str);
                if let Some(index) = target.and_then(|id| position(&events, id)) {
                    let paths = found.value["paths"].as_array().into_iter().flatten();
                    list(
                        &mut events[index].event.edited_paths,
                        paths.filter_map(Value::as_str).map(str::to_string),
                    );
                }
            }
            Some("disposition") => {
                if let Some(target) = found.value.get("event").and_then(Value::as_str) {
                    let latest = Disposed {
                        outcome: text(&found.value, "disposition").unwrap_or_default(),
                        reason: text(&found.value, "reason"),
                    };
                    disposed.insert(target.to_string(), latest);
                }
            }
            _ => {}
        }
    }
    Journal { events, disposed }
}

fn observe(events: &mut [Indexed], workspace: &Path, wanted: impl Fn(&str) -> bool) {
    let Ok(data) = data_dir(workspace) else {
        return;
    };
    let since = clock::now_millis().saturating_sub(snapshot::LIVE_WINDOW_MILLIS);
    let live: Vec<(usize, snapshot::Held)> = snapshot::held(&data)
        .into_iter()
        .filter(|held| ulid::millis_of(&held.event).is_some_and(|made| made >= since))
        .filter_map(|held| position(events, &held.event).map(|index| (index, held)))
        .filter(|(index, _)| wanted(&events[*index].event.id))
        .collect();
    if live.is_empty() {
        return;
    }
    let root = canonical(workspace);
    let Ok(Some(now)) = snapshot::walk(&root, &data) else {
        return;
    };
    for (index, held) in live {
        let paths = snapshot::differences(&root, &held, &now);
        list(&mut events[index].event.edited_paths, paths);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Captured {
    pub id: String,
    pub harness: String,
    pub session: String,
}

pub fn captured(records: &[Record]) -> Vec<Captured> {
    records
        .iter()
        .filter(|found| record::kind_of(&found.value) == Some("event"))
        .filter_map(|found| prompt_event(&found.id, &found.value["event"]))
        .filter(|indexed| !indexed.generated)
        .map(|indexed| Captured {
            id: indexed.event.id,
            harness: indexed.event.harness,
            session: indexed.event.session,
        })
        .collect()
}

pub fn history(workspace: &Path) -> io::Result<reader::Scan> {
    scanned(workspace, None)
}

fn scanned(workspace: &Path, newest: Option<usize>) -> io::Result<reader::Scan> {
    let dir = match data_dir(workspace) {
        Ok(dir) => segments_dir(&dir),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(reader::Scan::default()),
        Err(error) => return Err(error),
    };
    reader::scan_newest(&dir, newest)
}

pub fn lookup(workspace: &Path, ids: &[String]) -> io::Result<EventLookup> {
    let mut journal = journal(&scanned(workspace, None)?.records, &canonical(workspace));
    if journal.events.is_empty() {
        return Ok(EventLookup::NoStore);
    }
    observe(&mut journal.events, workspace, |id| {
        ids.iter().any(|wanted| wanted == id)
    });
    let known: BTreeMap<&str, &PromptEvent> = journal
        .events
        .iter()
        .map(|indexed| (indexed.event.id.as_str(), &indexed.event))
        .collect();
    let missing: Vec<String> = ids
        .iter()
        .filter(|id| !known.contains_key(id.as_str()))
        .cloned()
        .collect();
    if !missing.is_empty() {
        return Ok(EventLookup::Unknown(missing));
    }
    Ok(EventLookup::Known(
        ids.iter()
            .filter_map(|id| known.get(id.as_str()).map(|event| (*event).clone()))
            .collect(),
    ))
}

fn split(events: Vec<Indexed>, mut disposed: BTreeMap<String, Disposed>) -> Undecided {
    let mut found = Undecided::default();
    for event in events.into_iter().map(|indexed| indexed.event) {
        match disposed.remove(&event.id) {
            None => found.open.push(event),
            Some(latest) if latest.outcome == SET_ASIDE => found.aside.push(Aside {
                event,
                disposition: latest.outcome,
                reason: latest.reason,
            }),
            Some(_) => {}
        }
    }
    found
}

pub fn undecided(records: &[Record]) -> Undecided {
    let journal = journal(records, Path::new(""));
    split(journal.events, journal.disposed)
}

struct Turn {
    first: String,
    turn: Option<String>,
    over: bool,
}

fn typed_and_latest(records: &[Record], session: &str) -> (Option<Turn>, Option<Turn>) {
    let (mut typed, mut any): (Option<Turn>, Option<Turn>) = (None, None);
    for found in records {
        let value = &found.value;
        match record::kind_of(value) {
            Some("event") if value["event"]["session"] == session => {
                let event = &value["event"];
                match event["event"].as_str() {
                    Some(PROMPT_EVENT)
                        if !event["prompt"]
                            .as_str()
                            .unwrap_or_default()
                            .starts_with(REMINDER_MARKER) =>
                    {
                        let turn = || Turn {
                            first: found.id.clone(),
                            turn: event["turn"].as_str().map(str::to_string),
                            over: false,
                        };
                        if event["origin"] != HARNESS_ORIGIN {
                            typed = Some(turn());
                        }
                        any = Some(turn());
                    }
                    Some(STOP_EVENT | SESSION_END_EVENT) => {
                        for turn in [&mut typed, &mut any].into_iter().flatten() {
                            turn.over = true;
                        }
                    }
                    _ => {}
                }
            }
            Some("reminder") if value["session"] == session => {
                for turn in [&mut typed, &mut any].into_iter().flatten() {
                    turn.over = false;
                }
            }
            _ => {}
        }
    }
    (typed, any)
}

pub fn holds_typed_prompt(records: &[Record], session: &str) -> bool {
    typed_and_latest(records, session).0.is_some()
}

pub fn outside_running_turn(
    records: &[Record],
    mut open: Vec<PromptEvent>,
    session: &str,
) -> Vec<PromptEvent> {
    let (typed, any) = typed_and_latest(records, session);
    let running = typed
        .filter(|turn| !turn.over)
        .or_else(|| any.filter(|turn| !turn.over));
    if let Some(running) = running {
        open.retain(|event| {
            event.session != session
                || !(event.id >= running.first
                    || (running.turn.is_some() && event.turn == running.turn))
        });
    }
    open
}

fn waiting(workspace: &Path, newest: Option<usize>) -> io::Result<Undecided> {
    let mut journal = journal(&scanned(workspace, newest)?.records, &canonical(workspace));
    if newest.is_none() {
        let disposed = &journal.disposed;
        observe(&mut journal.events, workspace, |id| {
            !disposed.contains_key(id)
        });
    }
    Ok(split(journal.events, journal.disposed))
}

pub fn open_and_aside(workspace: &Path) -> io::Result<Undecided> {
    waiting(workspace, None)
}

pub fn undispositioned(workspace: &Path) -> io::Result<Vec<PromptEvent>> {
    waiting(workspace, None).map(|found| found.open)
}

pub fn recent_undispositioned(workspace: &Path) -> io::Result<Vec<PromptEvent>> {
    waiting(workspace, Some(RECENT_SEGMENTS)).map(|found| found.open)
}

fn is_earlier_stop(found: &Record, session: &str, current: &str) -> bool {
    let event = &found.value["event"];
    record::kind_of(&found.value) == Some("event")
        && found.id.as_str() < current
        && event.get("event").and_then(Value::as_str) == Some(STOP_EVENT)
        && event.get("session").and_then(Value::as_str) == Some(session)
}

fn since_last_stop(dir: &Path, session: &str, current: &str) -> io::Result<reader::Scan> {
    let names = reader::list_segments(dir)?;
    let floor = names.len().saturating_sub(STOP_WINDOW);
    let mut end = names.len();
    let mut read = reader::Scan::default();
    while end > floor {
        let start = end.saturating_sub(STOP_CHUNK).max(floor);
        let chunk = reader::scan_named(dir, &names[start..end]);
        read.vanished |= chunk.vanished;
        read.records.extend(chunk.records);
        end = start;
        if read
            .records
            .iter()
            .any(|found| is_earlier_stop(found, session, current))
        {
            break;
        }
    }
    Ok(read)
}

pub fn pending_at_stop(
    workspace: &Path,
    session: &str,
    turn: Option<&str>,
    current: &str,
) -> io::Result<Vec<String>> {
    let dir = segments_dir(&data_dir(workspace)?);
    let mut read = since_last_stop(&dir, session, current)?;
    if read.vanished {
        read = since_last_stop(&dir, session, current)?;
    }
    let mut records = read.records;
    records.sort_by(|left, right| left.id.cmp(&right.id));
    records.dedup_by(|later, first| later.id == first.id && later.value == first.value);
    let boundary = records
        .iter()
        .rev()
        .find(|found| is_earlier_stop(found, session, current))
        .map(|found| found.id.clone());
    let reminders: Vec<&Value> = records
        .iter()
        .map(|found| &found.value)
        .filter(|value| {
            record::kind_of(value) == Some("reminder") && value["session"] == json!(session)
        })
        .collect();
    if turn.is_some_and(|turn| reminders.iter().any(|value| value["turn"] == json!(turn))) {
        return Ok(Vec::new());
    }
    let reminded: BTreeSet<&str> = reminders
        .iter()
        .flat_map(|value| value["events"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .collect();
    let journal = journal(&records, &canonical(workspace));
    Ok(journal
        .events
        .iter()
        .map(|indexed| &indexed.event)
        .filter(|event| event.session == session)
        .filter(|event| {
            boundary
                .as_ref()
                .is_none_or(|boundary| &event.id > boundary)
        })
        .filter(|event| !journal.disposed.contains_key(&event.id))
        .filter(|event| !reminded.contains(event.id.as_str()))
        .map(|event| event.id.clone())
        .collect())
}

fn now() -> String {
    clock::rfc3339(clock::now_millis())
}

fn open_segment(workspace: &Path) -> io::Result<writer::Segment> {
    let dir = segments_dir(&data_dir(workspace)?);
    writer::create(&dir, &std::process::id().to_string())
}

pub fn dispose(
    workspace: &Path,
    ids: &[String],
    outcome: &str,
    proposal: Option<&str>,
    reason: Option<&str>,
) -> io::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let mut segment = open_segment(workspace)?;
    for event in ids {
        let id = segment.next_id();
        let mut value = record::disposition(&id, event, outcome, proposal, &now());
        if let Some(reason) = reason {
            value["reason"] = json!(reason);
        }
        segment.append(&value)?;
    }
    Ok(())
}

pub fn harness_activity(workspace: &Path) -> io::Result<Activity> {
    let records = scanned(workspace, None)?.records;
    let mut journal = journal(&records, &canonical(workspace));
    observe(&mut journal.events, workspace, |_| true);
    let mut sessions: BTreeMap<String, (u64, u64, bool)> = BTreeMap::new();
    for found in &records {
        let event = &found.value["event"];
        let (Some("event"), Some(session), Some(made)) = (
            record::kind_of(&found.value),
            text(event, "session"),
            ulid::millis_of(&found.id),
        ) else {
            continue;
        };
        let ended = text(event, "event").as_deref() == Some(SESSION_END_EVENT);
        let span = sessions.entry(session).or_insert((made, made, false));
        span.0 = span.0.min(made);
        span.1 = span.1.max(made);
        span.2 |= ended;
    }
    Ok(Activity {
        spans: sessions
            .into_values()
            .map(|(first, last, ended)| {
                let slack = if ended { 0 } else { ACTIVE_SLACK_MILLIS };
                (first, last.saturating_add(slack))
            })
            .collect(),
        edited_paths: journal
            .events
            .into_iter()
            .flat_map(|indexed| indexed.event.edited_paths)
            .collect(),
    })
}

pub fn record_attempt(
    workspace: &Path,
    events: &[String],
    module: Option<&str>,
    outcome: &str,
    proposal: Option<&str>,
) -> io::Result<()> {
    let mut segment = open_segment(workspace)?;
    let id = segment.next_id();
    segment.append(&record::attempt(&id, events, module, outcome, proposal))
}

pub fn record_mcp_session(workspace: &Path, revision: &str) -> io::Result<()> {
    let mut segment = open_segment(workspace)?;
    let id = segment.next_id();
    segment.append(&record::mcp_session(&id, revision))
}

pub fn record_gap(workspace: &Path, reason: &str, detail: &str) -> io::Result<()> {
    let mut segment = open_segment(workspace)?;
    let id = segment.next_id();
    segment.append(&record::gap(&id, reason, detail, &now()))
}

pub fn append_gaps(segment: &mut writer::Segment, gaps: &[(&str, String)]) -> io::Result<()> {
    let at = now();
    let records: Vec<Value> = gaps
        .iter()
        .map(|(reason, detail)| record::gap(&segment.next_id(), reason, detail, &at))
        .collect();
    segment.append_all(&records)
}

pub fn record_gaps(workspace: &Path, gaps: &[(&str, String)]) -> io::Result<()> {
    if gaps.is_empty() {
        return Ok(());
    }
    append_gaps(&mut open_segment(workspace)?, gaps)
}

pub fn record_quoting_gaps(
    workspace: &Path,
    reason: &str,
    gaps: &[(String, Option<Value>)],
) -> io::Result<()> {
    if gaps.is_empty() {
        return Ok(());
    }
    let mut segment = open_segment(workspace)?;
    let at = now();
    let records: Vec<Value> = gaps
        .iter()
        .map(|(detail, quotes)| {
            let mut value = record::gap(&segment.next_id(), reason, detail, &at);
            if let Some(quotes) = quotes {
                value[QUOTES] = quotes.clone();
            }
            value
        })
        .collect();
    segment.append_all(&records)
}

pub fn gap_millis(gap: &Value) -> Option<u64> {
    let named = gap["id"]
        .as_str()
        .or_else(|| gap["segment"].as_str()?.get(..ulid::LENGTH))?;
    ulid::millis_of(named)
}

pub fn capture_gaps(workspace: &Path) -> io::Result<Vec<Value>> {
    scanned(workspace, None).map(|scanned| gaps_of(&scanned))
}

pub fn gaps_of(scanned: &reader::Scan) -> Vec<Value> {
    let mut gaps: Vec<(String, Value)> = scanned
        .gaps
        .iter()
        .map(|gap| {
            (
                gap.segment.clone(),
                json!({"reason": gap.reason, "detail": gap.detail, "segment": gap.segment}),
            )
        })
        .collect();
    gaps.extend(
        scanned
            .records
            .iter()
            .filter(|found| record::kind_of(&found.value) == Some("gap"))
            .map(|found| {
                let mut gap = json!({
                    "id": found.id,
                    "reason": found.value["reason"],
                    "detail": found.value["detail"],
                    "at": found.value["at"],
                });
                if let Some(quotes) = found.value.get(QUOTES) {
                    gap[QUOTES] = quotes.clone();
                }
                (found.id.clone(), gap)
            }),
    );
    gaps.sort_by(|left, right| left.0.cmp(&right.0));
    gaps.into_iter().map(|(_, gap)| gap).collect()
}

pub(super) fn publish_once(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let staged = target.with_file_name(format!(
        "{name}.tmp-{}-{}",
        std::process::id(),
        ulid::encode(clock::now_millis(), ulid::fresh_random())
    ));
    let written = create_private_file(&staged).and_then(|mut file| file.write_all(bytes));
    let linked = written.and_then(|()| match fs::hard_link(&staged, target) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    });
    let _ = fs::remove_file(&staged);
    linked
}

pub fn workspace_secret(workspace: &Path) -> io::Result<[u8; 32]> {
    let dir = data_dir(workspace)?;
    make_dirs(&dir)?;
    let target = dir.join(SECRET);
    if !target.exists() {
        publish_once(&target, &ulid::random_bytes(SECRET_BYTES))?;
    }
    <[u8; SECRET_BYTES]>::try_from(fs::read(&target)?).map_err(|bytes| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "the workspace secret is {} bytes, not {SECRET_BYTES}",
                bytes.len()
            ),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_store::record::{event, started};

    const A: &str = "01J2KBENCH0000000000000001";
    const B: &str = "01J2KBENCH0000000000000002";
    const C: &str = "01J2KBENCH0000000000000003";
    const D: &str = "01J2KBENCH0000000000000004";

    fn found(id: &str, value: Value) -> Record {
        Record {
            id: id.to_string(),
            segment: "s".to_string(),
            value,
        }
    }

    fn normalized(name: &str, turn: Option<&str>, extra: Value) -> Value {
        let mut value =
            json!({"v": 1, "harness": "claude-code", "event": name, "session": "s1", "at": "t"});
        if let Some(turn) = turn {
            value["turn"] = json!(turn);
        }
        for (key, entry) in extra.as_object().into_iter().flatten() {
            value[key] = entry.clone();
        }
        value
    }

    #[test]
    fn edited_paths_join_the_prompt_event_of_their_turn() {
        let root = Path::new("/w");
        let records = [
            found(
                A,
                event(
                    A,
                    normalized("prompt", Some("t1"), json!({"prompt": "one"})),
                ),
            ),
            found(
                B,
                event(
                    B,
                    normalized("prompt", Some("t2"), json!({"prompt": "two"})),
                ),
            ),
            found(
                C,
                event(
                    C,
                    normalized(
                        "post-tool",
                        Some("t1"),
                        json!({"tool": {"name": "Write", "paths": ["/w/src/a.ts", "/elsewhere/b"]}}),
                    ),
                ),
            ),
            found(
                D,
                event(
                    D,
                    normalized(
                        "post-tool",
                        Some("t2"),
                        json!({"tool": {"name": "Read", "paths": ["x"]}}),
                    ),
                ),
            ),
            found(D, started(D, "claude-code", "stop", "t", "1")),
        ];
        let journal = journal(&records, root);
        assert_eq!(
            journal.events[0].event.edited_paths,
            ["src/a.ts", "/elsewhere/b"]
        );
        assert!(journal.events[1].event.edited_paths.is_empty());
    }

    #[test]
    fn a_reminder_continuation_is_not_a_prompt_event() {
        let continuation = normalized(
            "prompt",
            None,
            json!({"prompt": format!("{REMINDER_MARKER} name the events")}),
        );
        assert!(prompt_event(A, &continuation).is_none());
        assert!(prompt_event(A, &normalized("subagent-start", None, json!({}))).is_none());
        assert!(prompt_event(A, &normalized("prompt", None, json!({}))).is_some());
    }
}
