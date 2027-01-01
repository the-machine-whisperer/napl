use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::layout::{
    create_private_file, folder_records_dir, make_dirs, segments_dir, workspace_id, workspaces_dir,
    write_private_atomic, write_private_unsynced, INDEX, LOCK, SECRET, SEGMENTS,
};
use super::links::{self, PromptEvent};
use super::{clock, indexer, reader, retention, snapshot, ulid, writer};
use crate::canon::canonical_bytes;
use crate::digest::preview;
use crate::paths::join_root;
use crate::{git, proposals, scrub};

pub const IDENTITY: &str = "napl-repository";
pub const RECORD: &str = "checkout.json";
pub const GONE_GAP: &str = "checkout-gone";
const OPEN_LIST: &str = "; open: ";
const IDENTITY_BYTES: usize = 16;
const PREVIEWS: usize = 5;
const PREVIEW_CHARS: usize = 80;
const RECENT_SEGMENTS: usize = 2000;
const WORKED_PER_SESSION: usize = 8;
const WORK_MILLIS: u64 = 25;
const TAKE_MILLIS: u64 = 3000;
const LOCK_RETRY_MILLIS: u64 = 5;
const NAME_SPREAD_MILLIS: u64 = 2 * 24 * 60 * 60 * 1000;
const NOT_TAKEN: &str = "removed checkouts not taken over in this session";
const NEVER_DUE: u64 = 1 << 52;
const WORKSPACE_ID_CHARS: usize = 16;
const DRAFTS: &str = "proposals";
const DRAFT_AREAS: [&str; 2] = [DRAFTS, "proposal-status"];
const DECISIONS: &str = "decisions";
const DERIVED: &str = "bundles";
const IMPORTS: &str = "imports";
const LOOKED: &str = "looked";
const REPORTED: &str = "reported";
const SEEN_FOLDER: &str = "seen-folder";
const LEFT_BEHIND: &str = "left-behind";
const SWEEP_NOTES: [&str; 4] = [LOOKED, REPORTED, SEEN_FOLDER, LEFT_BEHIND];
const FOLDERS_PER_SESSION: usize = 32;
const FOLDERS_PENDING: usize = 16;
const FOLDER_TURN: &str = "turn";
const EVENTS_READ: usize = 16;
const SEGMENTS_READ: usize = 256;
const ITSELF: &str = ".";
const SWEEP_WRITER: &str = "sweep";

struct Checkout {
    root: String,
    repository: String,
    at: String,
    days: u64,
    taken: bool,
    due: u64,
    folder: bool,
}

struct Session<'a> {
    workspace: &'a Path,
    checkout: Checkout,
    own: PathBuf,
}

impl Session<'_> {
    fn takes(&self, record: &Checkout, dir: &Path) -> bool {
        !record.taken && self.checkout.shares(record) && dir != self.own
    }
}

fn named_by(data: &Path, root: &Path) -> bool {
    let id = workspace_id(root);
    data.file_name().is_some_and(|name| name == id.as_str())
}

type Note = (String, Option<Value>);

struct Held {
    dir: PathBuf,
    record: Checkout,
    lock: indexer::IndexLock,
    taking: Option<io::Result<Vec<Note>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Other {
    pub root: String,
    pub drafts: usize,
    pub prompts: usize,
}

impl Checkout {
    fn of_another(&self, repository: &str) -> bool {
        !self.repository.is_empty() && !repository.is_empty() && self.repository != repository
    }

    fn top(&self) -> PathBuf {
        let below = Path::new(&self.at).components().count();
        let root = Path::new(&self.root);
        root.ancestors().nth(below).unwrap_or(root).to_path_buf()
    }

    fn gone(&self) -> bool {
        let top = self.top();
        top.is_absolute() && matches!(top.try_exists(), Ok(false))
    }

    fn names(&self, data: &Path) -> bool {
        named_by(data, Path::new(&self.root))
    }

    fn shares(&self, other: &Checkout) -> bool {
        !other.folder
            && other.repository == self.repository
            && other.at == self.at
            && other.root != self.root
    }

    fn moved(&self) -> bool {
        let root = Path::new(&self.root);
        let answers = || root.is_dir() && root.join(".napl").try_exists().is_ok();
        self.folder && answers() && links::canonical(root) != root
    }
}

fn identity_in(common: &Path) -> Option<String> {
    let text = fs::read_to_string(common.join(IDENTITY)).ok()?;
    let id = text.trim();
    (id.len() == IDENTITY_BYTES * 2 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| id.to_string())
}

fn create_identity(common: &Path) -> io::Result<()> {
    let id: String = ulid::random_bytes(IDENTITY_BYTES)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    links::publish_once(&common.join(IDENTITY), id.as_bytes())
}

fn here(workspace: &Path, create: bool) -> io::Result<Option<Checkout>> {
    let root = links::canonical(workspace);
    let (Some(common), Some(top)) = (git::common_git_dir(&root), git::enclosing_repository(&root))
    else {
        return Ok(None);
    };
    if create && identity_in(&common).is_none() {
        create_identity(&common)?;
    }
    let (Some(repository), Some(name), Ok(at)) =
        (identity_in(&common), root.to_str(), root.strip_prefix(&top))
    else {
        return Ok(None);
    };
    Ok(Some(Checkout {
        root: name.to_string(),
        repository,
        at: at.to_string_lossy().into_owned(),
        days: retention::DEFAULT_DAYS,
        taken: false,
        due: 0,
        folder: false,
    }))
}

fn as_folder(root: &Path, top: &Path) -> Option<Checkout> {
    let repository = git::common_git_dir(root).and_then(|common| identity_in(&common));
    Some(Checkout {
        root: root.to_str()?.to_string(),
        repository: repository.unwrap_or_default(),
        at: root.strip_prefix(top).ok()?.to_string_lossy().into_owned(),
        days: retention::DEFAULT_DAYS,
        taken: true,
        due: 0,
        folder: true,
    })
}

fn record_in(data: &Path) -> Option<Checkout> {
    let value: Value = serde_json::from_slice(&fs::read(data.join(RECORD)).ok()?).ok()?;
    if value["v"] != 1 {
        return None;
    }
    let due = value["due"].as_u64().unwrap_or_default();
    let used_again =
        due >= NEVER_DUE / 2 && written_at(&segments_dir(data)) > written_at(&data.join(RECORD));
    Some(Checkout {
        root: value["root"].as_str()?.to_string(),
        repository: value["repository"].as_str()?.to_string(),
        at: value["at"].as_str().unwrap_or_default().to_string(),
        days: value["days"].as_u64().unwrap_or(retention::DEFAULT_DAYS),
        taken: value["taken"] == true,
        due: if used_again { 0 } else { due },
        folder: value["folder"] == true,
    })
}

fn encoded(checkout: &Checkout) -> Vec<u8> {
    let mut value = json!({"v": 1, "root": checkout.root, "repository": checkout.repository, "days": checkout.days});
    if !checkout.at.is_empty() {
        value["at"] = json!(checkout.at);
    }
    if checkout.taken {
        value["taken"] = json!(true);
    }
    if checkout.due > 0 {
        value["due"] = json!(checkout.due);
    }
    if checkout.folder {
        value["folder"] = json!(true);
    }
    canonical_bytes(&value)
}

fn write_record(data: &Path, checkout: &Checkout) -> io::Result<()> {
    let bytes = encoded(checkout);
    let target = data.join(RECORD);
    if fs::read(&target).is_ok_and(|held| held == bytes) {
        return Ok(());
    }
    make_dirs(data)?;
    let _ = fs::remove_file(data.join(REPORTED));
    write_private_atomic(&target, &bytes)
}

fn is_workspace_id(name: &str) -> bool {
    name.len() == WORKSPACE_ID_CHARS && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn entries() -> impl Iterator<Item = (String, fs::DirEntry)> {
    crate::hook::data_home()
        .and_then(|home| fs::read_dir(workspaces_dir(&home)).ok())
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry))
}

fn directory(entry: &fs::DirEntry) -> Option<(PathBuf, Option<Checkout>)> {
    let dir = entry.path();
    if let Some(record) = record_in(&dir) {
        return record.names(&dir).then_some((dir, Some(record)));
    }
    let ours = is_real_dir(entry) && entry.file_name().to_str().is_some_and(is_workspace_id);
    ours.then_some((dir, None))
}

fn checkouts_recorded() -> impl Iterator<Item = (PathBuf, Checkout)> {
    let folders = folder_list()
        .map(|list| listed_folders(&list))
        .unwrap_or_default();
    entries()
        .filter(move |(name, _)| !folders.contains(name))
        .filter_map(|(_, entry)| {
            let (dir, record) = directory(&entry)?;
            Some((dir, record?))
        })
}

fn unrecorded(dir: &Path) -> bool {
    record_in(dir).is_none_or(|record| record.names(dir) && record.moved())
}

pub fn register(folder: &Path) -> io::Result<()> {
    let root = links::canonical(folder);
    let workspace = root.join(".napl").is_dir();
    let top = workspace
        .then(|| git::enclosing_repository(&root))
        .flatten();
    let (found, refused) = match top.as_ref().map(|_| here(&root, true)) {
        Some(Ok(Some(checkout))) => (Some(checkout), Ok(())),
        tried => {
            let refused = tried.map_or(Ok(()), |tried| tried.map(|_| ()));
            (as_folder(&root, top.as_deref().unwrap_or(&root)), refused)
        }
    };
    let Some(mut checkout) = found else {
        return refused;
    };
    let data = links::data_dir(folder)?;
    checkout.days = retention::to_record(&root, held_days(&data, &checkout.repository));
    let held = checkout
        .folder
        .then(|| record_in(&data))
        .flatten()
        .filter(|held| !held.folder && held.names(&data));
    let record = match held {
        Some(held) => Checkout {
            days: checkout.days,
            due: 0,
            ..held
        },
        None => checkout,
    };
    if let (false, Some(list), Some(name)) = (record.folder, folder_list(), file_name(&data)) {
        unlist(&list, name);
    }
    write_record(&data, &record).and(refused)
}

pub fn recorded_days(data: &Path) -> u64 {
    held_days(data, "")
}

fn held_days(data: &Path, repository: &str) -> u64 {
    match record_in(data).filter(|record| record.names(data)) {
        Some(record) if record.of_another(repository) => retention::DEFAULT_DAYS,
        Some(record) => record.days,
        None => seen_in(data).map_or(retention::DEFAULT_DAYS, |(_, days)| {
            retention::waiting_days(days)
        }),
    }
}

pub fn remembered_days(workspace: &Path) -> u64 {
    links::data_dir(workspace).map_or(retention::DEFAULT_DAYS, |data| recorded_days(&data))
}

fn seen_in(dir: &Path) -> Option<(String, u64)> {
    let note: Value = serde_json::from_slice(&fs::read(dir.join(SEEN_FOLDER)).ok()?).ok()?;
    let folder = note["folder"].as_str()?;
    let days = note["days"].as_u64().unwrap_or(retention::DEFAULT_DAYS);
    named_by(dir, Path::new(folder)).then(|| (folder.to_string(), days))
}

fn see(dir: &Path, folder: &Path, days: u64) {
    if let Some(folder) = folder.to_str() {
        let note = canonical_bytes(&json!({"days": days, "folder": folder}));
        let _ = write_private_unsynced(&dir.join(SEEN_FOLDER), &note);
    }
}

fn file_name(path: &Path) -> Option<&str> {
    path.file_name().and_then(|name| name.to_str())
}

fn folder_list() -> Option<PathBuf> {
    crate::hook::data_home().map(|home| folder_records_dir(&home))
}

fn listed_folders(list: &Path) -> BTreeSet<String> {
    fs::read_dir(list)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| is_workspace_id(name))
        .collect()
}

fn enlist(list: &Path, name: &str) {
    let _ = make_dirs(list).and_then(|()| create_private_file(&list.join(name)).map(drop));
}

fn unlist(list: &Path, name: &str) {
    let _ = fs::remove_file(list.join(name));
}

struct Turn {
    after: String,
    visit: BTreeSet<String>,
    pending: BTreeSet<String>,
}

fn read_turn(list: &Path) -> (String, BTreeSet<String>) {
    let note: Value = fs::read(list.join(FOLDER_TURN))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let pending = note["pending"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    (
        note["after"].as_str().unwrap_or_default().to_string(),
        pending,
    )
}

fn write_turn(list: &Path, after: &str, pending: &BTreeSet<String>) -> io::Result<()> {
    indexer::drop_staged(list);
    let note = canonical_bytes(&json!({"after": after, "pending": pending}));
    write_private_unsynced(&list.join(FOLDER_TURN), &note)
}

fn turn_among(list: &Path, folders: &BTreeSet<String>) -> Option<Turn> {
    if folders.len() <= FOLDERS_PER_SESSION {
        return None;
    }
    let (after, pending) = read_turn(list);
    let ahead = (Bound::Excluded(after.as_str()), Bound::Unbounded);
    let behind = (Bound::Unbounded, Bound::Included(after.as_str()));
    let next: Vec<&String> = folders
        .range::<str, _>(ahead)
        .chain(folders.range::<str, _>(behind))
        .take(FOLDERS_PER_SESSION)
        .collect();
    let after = next.last().map(|name| name.to_string()).unwrap_or_default();
    write_turn(list, &after, &pending).ok()?;
    let visit = next
        .into_iter()
        .chain(pending.iter().take(FOLDERS_PENDING))
        .cloned()
        .collect();
    Some(Turn {
        after,
        visit,
        pending,
    })
}

pub fn arrive(folder: &Path, workspace: Option<&Path>) -> io::Result<()> {
    let registering = register(folder);
    let session = match workspace {
        Some(workspace) => match here(workspace, false)? {
            Some(checkout) => Some(Session {
                workspace,
                checkout,
                own: links::data_dir(workspace)?,
            }),
            None => None,
        },
        None => None,
    };
    registering.and(work_through_gone(session.as_ref(), clock::now_millis()))
}

fn work_through_gone(session: Option<&Session>, now: u64) -> io::Result<()> {
    let list = folder_list();
    let listed = list.as_deref().map(listed_folders).unwrap_or_default();
    let found: Vec<(String, fs::DirEntry)> = entries().collect();
    let present: BTreeSet<&str> = found.iter().map(|(name, _)| name.as_str()).collect();
    let folders: BTreeSet<String> = listed
        .iter()
        .filter(|name| present.contains(name.as_str()))
        .cloned()
        .collect();
    if let Some(list) = &list {
        listed
            .difference(&folders)
            .for_each(|gone| unlist(list, gone));
    }
    let turn = list.as_deref().and_then(|list| turn_among(list, &folders));
    let mut recorded = Vec::new();
    let mut unrecorded = Vec::new();
    let mut due = BTreeSet::new();
    for (name, entry) in &found {
        let passed_over = turn
            .as_ref()
            .is_some_and(|turn| folders.contains(name) && !turn.visit.contains(name));
        if passed_over {
            continue;
        }
        let directory = directory(entry);
        let folder = directory
            .as_ref()
            .and_then(|(_, record)| record.as_ref())
            .is_some_and(|record| record.folder);
        match (&list, folder, listed.contains(name)) {
            (Some(list), true, false) => enlist(list, name),
            (Some(list), false, true) => unlist(list, name),
            _ => {}
        }
        match directory {
            Some((dir, Some(record))) if !record.moved() => recorded.push((dir, record)),
            Some((dir, record)) => {
                if let Some(looked) = turn_of(&dir, now) {
                    if record.is_some() {
                        due.insert(name.clone());
                    }
                    unrecorded.push((looked, dir));
                }
            }
            None => {}
        }
    }
    let (waiting, rest): (Vec<_>, Vec<_>) = recorded
        .into_iter()
        .filter_map(|(dir, record)| {
            let takes = session.is_some_and(|session| session.takes(&record, &dir));
            ((takes || record.due <= now) && record.gone()).then_some((takes, record, dir))
        })
        .partition(|(takes, record, dir)| *takes && holds_waiting(dir, record.days, now));
    due.extend(
        rest.iter()
            .filter(|(_, record, _)| record.folder)
            .filter_map(|(_, _, dir)| file_name(dir).map(str::to_string)),
    );
    let taken = session.map_or(Ok(()), |session| {
        let waiting = waiting
            .into_iter()
            .map(|(_, record, dir)| (dir, record.root));
        take_over(session, waiting.collect(), now)
    });
    let mut queue: Vec<(bool, u64, PathBuf)> = rest
        .into_iter()
        .inspect(|(takes, _, dir)| {
            if *takes {
                pass_over(dir);
            }
        })
        .map(|(takes, record, dir)| (!takes, record.due, dir))
        .collect();
    queue.sort();
    unrecorded.sort();
    let gone = queue.into_iter().map(|(_, _, dir)| dir);
    let swept = bounded(gone, now, |dir| {
        let had = work_on(session, dir, now);
        if matches!(had, Ok(false)) {
            file_name(dir).map(|name| due.remove(name));
        }
        had
    });
    let quiet = unrecorded.into_iter().map(|(_, dir)| dir);
    let settled = bounded(quiet, now, |dir| {
        let had = work_on_unrecorded(dir, now);
        if matches!(had, Ok(false)) {
            file_name(dir).map(|name| due.remove(name));
        }
        had
    });
    if let (Some(list), Some(turn)) = (&list, turn) {
        let pending: BTreeSet<String> = due.into_iter().take(FOLDERS_PENDING).collect();
        if pending != turn.pending {
            let _ = write_turn(list, &turn.after, &pending);
        }
    }
    taken.and(swept).and(settled)
}

fn bounded(
    dirs: impl Iterator<Item = PathBuf>,
    now: u64,
    mut work: impl FnMut(&Path) -> io::Result<bool>,
) -> io::Result<()> {
    let mut done = Ok(());
    let mut worked = 0;
    for dir in dirs {
        let out_of_time = worked > 0 && clock::now_millis() >= now.saturating_add(WORK_MILLIS);
        if worked == WORKED_PER_SESSION || out_of_time {
            break;
        }
        let had = work(&dir);
        worked += usize::from(!matches!(had, Ok(false)));
        done = done.and(had.map(|_| ()));
    }
    done
}

fn modified(found: &fs::Metadata) -> Option<u64> {
    let since = found.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(since.as_millis()).ok()
}

fn written_at(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().and_then(|found| modified(&found))
}

fn quiet_floor(now: u64) -> u64 {
    now.saturating_sub(retention::millis(retention::DEFAULT_DAYS))
}

fn turn_of(dir: &Path, now: u64) -> Option<u64> {
    let mark = dir.join(LOOKED);
    let Ok(waits_for) = fs::read_to_string(&mark) else {
        return Some(0);
    };
    let young = !waits_for.is_empty()
        && written_at(&dir.join(waits_for)).is_some_and(|at| at > quiet_floor(now));
    (!young).then(|| written_at(&mark).unwrap_or_default())
}

fn sweeps_own(path: &str) -> bool {
    path.strip_prefix(SEGMENTS)
        .and_then(|below| below.strip_prefix('/'))
        .and_then(reader::segment_writer)
        == Some(SWEEP_WRITER)
}

fn is_note(name: &str) -> bool {
    let name = indexer::staged_base(name).unwrap_or(name);
    SWEEP_NOTES.contains(&name)
        || name.starts_with(links::HOOKS_MISSING_GAP)
            && crate::hook::HARNESSES
                .iter()
                .any(|harness| name == links::hooks_marker(harness))
}

fn written_after(dir: &Path, below: &str, floor: u64) -> Option<String> {
    let unknown = || Some(String::new());
    let Ok(entries) = fs::read_dir(dir.join(below)) else {
        return unknown();
    };
    for entry in entries {
        let Ok((entry, found)) = entry.and_then(|entry| {
            let found = entry.metadata()?;
            Ok((entry, found))
        }) else {
            return unknown();
        };
        let path = join_root(below, &entry.file_name().to_string_lossy());
        if found.is_dir() {
            if let Some(young) = written_after(dir, &path, floor) {
                return Some(young);
            }
        } else if path != LOCK
            && !path.starts_with(retention::TAKEN_DAYS)
            && !is_note(&path)
            && !sweeps_own(&path)
            && modified(&found).is_none_or(|at| at > floor)
        {
            return Some(path);
        }
    }
    None
}

fn fileless(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|entries| {
        entries.into_iter().all(|entry| {
            entry.is_ok_and(|entry| {
                let name = entry.file_name();
                let bookkeeping = name
                    .to_str()
                    .is_some_and(|name| name == LOCK || is_note(name));
                bookkeeping || is_real_dir(&entry) && fileless(&entry.path())
            })
        })
    })
}

fn note_look(dir: &Path, waits_for: &str) -> io::Result<()> {
    unless_missing(write_private_unsynced(
        &dir.join(LOOKED),
        waits_for.as_bytes(),
    ))
}

fn look_again_at(dir: &Path, wake: u64) -> io::Result<()> {
    note_look(dir, LOOKED)?;
    let since = wake.saturating_sub(retention::millis(retention::DEFAULT_DAYS));
    unless_missing(
        fs::File::options()
            .write(true)
            .open(dir.join(LOOKED))
            .and_then(|mark| mark.set_modified(UNIX_EPOCH + Duration::from_millis(since))),
    )
}

fn newest_cwds(dir: &Path) -> impl Iterator<Item = String> {
    let segments = segments_dir(dir);
    reader::list_segments(&segments)
        .unwrap_or_default()
        .into_iter()
        .rev()
        .take(SEGMENTS_READ)
        .flat_map(move |name| {
            reader::scan_named(&segments, &[name])
                .records
                .into_iter()
                .rev()
        })
        .filter_map(|found| found.value["event"]["cwd"].as_str().map(str::to_string))
        .take(EVENTS_READ)
}

fn asked_days(dir: &Path) -> u64 {
    if let Some(record) = record_in(dir) {
        return retention::waiting_days(record.days);
    }
    let seen = seen_in(dir);
    let kept = seen
        .as_ref()
        .map_or(retention::DEFAULT_DAYS, |(_, days)| *days);
    let folder = newest_cwds(dir)
        .chain(seen.map(|(folder, _)| folder))
        .map(|cwd| links::canonical(Path::new(&cwd)))
        .find(|folder| named_by(dir, folder) && folder.is_dir());
    let Some(folder) = folder else {
        return retention::waiting_days(kept);
    };
    let days = retention::read_days(&folder).unwrap_or(kept);
    see(dir, &folder, days);
    retention::waiting_days(days)
}

fn work_on_unrecorded(dir: &Path, now: u64) -> io::Result<bool> {
    let made = written_at(dir);
    let Ok(lock) = indexer::acquire(dir) else {
        return Ok(false);
    };
    let floor = quiet_floor(now);
    let young = written_after(dir, "", floor).or_else(|| {
        let just_made = fileless(dir) && made.is_none_or(|at| at > floor);
        just_made.then(|| ITSELF.to_string())
    });
    if let Some(waits_for) = young {
        return Ok(note_look(dir, &waits_for).is_ok());
    }
    if !unrecorded(dir) {
        return Ok(true);
    }
    let days = asked_days(dir);
    let segments = segments_dir(dir);
    let report = |gaps: &[(&str, String)]| {
        once(dir, gaps, |new| {
            links::append_gaps(&mut writer::create(&segments, SWEEP_WRITER)?, new)
        })
    };
    indexer::sweep_reporting(&segments, now, days, &report);
    snapshot::sweep(dir, now, retention::millis(days));
    let staged = drop_staged_files(dir);
    let done = expire_drafts(dir, days, now, &report);
    if done.is_ok() && holds_nothing(dir) {
        return remove(dir, lock).map(|()| true);
    }
    let next = match done {
        Ok(()) if !staged => next_due(dir, days, now),
        _ => now,
    };
    let marked = if next > now {
        let _ = fs::remove_file(dir.join(REPORTED));
        let later = now.saturating_add(retention::millis(retention::DEFAULT_DAYS));
        look_again_at(dir, next.min(later))
    } else {
        note_look(dir, "")
    };
    done.and(marked).map(|()| true)
}

fn holds_waiting(dir: &Path, days: u64, now: u64) -> bool {
    let kept = retention::millis(retention::waiting_days(days));
    let floor = now.saturating_sub(kept.saturating_add(NAME_SPREAD_MILLIS));
    let young = |name: &String| {
        let made = name.get(..ulid::LENGTH).and_then(ulid::millis_of);
        made.is_none_or(|made| made >= floor)
    };
    !proposals::waiting_in(dir).is_empty()
        || !empty_or_missing(&dir.join(DECISIONS))
        || reader::list_segments(&segments_dir(dir)).map_or(true, |names| names.iter().any(young))
}

fn empty_or_missing(area: &Path) -> bool {
    !area.exists() || empty(area)
}

fn pass_over(dir: &Path) {
    let Ok(_lock) = indexer::acquire(dir) else {
        return;
    };
    if let Some(mut record) = record_in(dir).filter(Checkout::gone) {
        record.taken = true;
        let _ = write_private_unsynced(&dir.join(RECORD), &encoded(&record));
    }
}

fn take_over(session: &Session, mut waiting: Vec<(PathBuf, String)>, now: u64) -> io::Result<()> {
    waiting.sort();
    let until = clock::now_millis().saturating_add(TAKE_MILLIS);
    let mut held = Vec::new();
    let mut left = Vec::new();
    for (dir, root) in waiting {
        if !held.is_empty() && clock::now_millis() >= until {
            left.push(root);
            continue;
        }
        match acquire_until(&dir, until) {
            Ok(lock) => held.extend(prepare(Some(session), dir, lock, now)),
            Err(_) if dir.join(RECORD).exists() => left.push(root),
            Err(_) => {}
        }
    }
    settle(Some(session), held, now).and(say_left(session, &left))
}

fn acquire_until(dir: &Path, until: u64) -> Result<indexer::IndexLock, indexer::IndexError> {
    loop {
        match indexer::acquire(dir) {
            Err(indexer::IndexError::Locked { .. }) if clock::now_millis() < until => {
                thread::sleep(Duration::from_millis(LOCK_RETRY_MILLIS));
            }
            other => return other,
        }
    }
}

fn say_left(session: &Session, left: &[String]) -> io::Result<()> {
    let note = session.own.join(LEFT_BEHIND);
    let told = hashes_in(&note);
    let waits: BTreeSet<String> = left.iter().map(|root| fingerprint(root)).collect();
    if !waits.is_subset(&told) {
        let named: Vec<&str> = left.iter().take(PREVIEWS).map(String::as_str).collect();
        let detail = format!(
            "{NOT_TAKEN}: {}, another process holds them or time ran out, a later session-start takes them over: {}",
            left.len(),
            named.join(", ")
        );
        links::record_gaps(session.workspace, &[(GONE_GAP, detail)])?;
    }
    if waits == told {
        return Ok(());
    }
    if waits.is_empty() {
        return unless_missing(fs::remove_file(&note));
    }
    write_private_unsynced(&note, &serde_json::to_vec(&waits)?)
}

fn work_on(session: Option<&Session>, dir: &Path, now: u64) -> io::Result<bool> {
    let Ok(lock) = indexer::acquire(dir) else {
        return Ok(false);
    };
    let held = prepare(session, dir.to_path_buf(), lock, now);
    settle(session, held.into_iter().collect(), now).map(|()| true)
}

fn heir<'a>(session: Option<&Session<'a>>, record: &Checkout) -> Option<&'a Path> {
    session
        .filter(|session| session.checkout.repository == record.repository)
        .map(|session| session.workspace)
}

fn hashes_in(note: &Path) -> BTreeSet<String> {
    fs::read(note)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn fingerprint(said: &str) -> String {
    Sha256::digest(said.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn tell(dir: &Path, said: impl IntoIterator<Item = String>) -> io::Result<()> {
    let mut all = hashes_in(&dir.join(REPORTED));
    all.extend(said.into_iter().map(|said| fingerprint(&said)));
    write_private_unsynced(&dir.join(REPORTED), &serde_json::to_vec(&all)?)
}

fn once(
    dir: &Path,
    gaps: &[(&str, String)],
    write: impl FnOnce(&[(&str, String)]) -> io::Result<()>,
) -> io::Result<()> {
    let known = hashes_in(&dir.join(REPORTED));
    let new: Vec<(&str, String)> = gaps
        .iter()
        .filter(|(_, detail)| !known.contains(&fingerprint(detail)))
        .cloned()
        .collect();
    if new.is_empty() {
        return Ok(());
    }
    write(&new)?;
    let _ = tell(dir, new.into_iter().map(|(_, detail)| detail));
    Ok(())
}

fn report_to<'a>(
    dir: &'a Path,
    heir: Option<&'a Path>,
) -> impl Fn(&[(&str, String)]) -> io::Result<()> + 'a {
    move |gaps| {
        heir.map_or(Ok(()), |workspace| {
            once(dir, gaps, |new| links::record_gaps(workspace, new))
        })
    }
}

fn note_key(session: &Session, detail: &str) -> String {
    let heir = session.own.file_name().unwrap_or_default();
    format!("{}: {detail}", heir.to_string_lossy())
}

fn prepare(
    session: Option<&Session>,
    dir: PathBuf,
    lock: indexer::IndexLock,
    now: u64,
) -> Option<Held> {
    let Some(record) = record_in(&dir).filter(Checkout::gone) else {
        drop(lock);
        if !dir.join(RECORD).exists() {
            let _ = fs::remove_dir(&dir);
        }
        return None;
    };
    let takes = session.is_some_and(|session| session.takes(&record, &dir));
    if !takes && record.due > now {
        return None;
    }
    indexer::sweep_reporting(
        &segments_dir(&dir),
        now,
        record.days,
        &report_to(&dir, heir(session, &record)),
    );
    snapshot::sweep(&dir, now, retention::millis(record.days));
    let taking = takes.then(|| reports_of(&dir, &record.root));
    Some(Held {
        dir,
        record,
        lock,
        taking,
    })
}

fn settle(session: Option<&Session>, held: Vec<Held>, now: u64) -> io::Result<()> {
    let mut reports: Vec<Note> = Vec::new();
    for one in &held {
        let (Some(session), Some(Ok(notes))) = (session, &one.taking) else {
            continue;
        };
        let known = hashes_in(&one.dir.join(REPORTED));
        let new = notes
            .iter()
            .filter(|(detail, _)| !known.contains(&fingerprint(&note_key(session, detail))));
        reports.extend(new.cloned());
    }
    let written = session.map_or(Ok(()), |session| {
        links::record_quoting_gaps(session.workspace, GONE_GAP, &reports)
    });
    let said = written.is_ok();
    held.into_iter().fold(written, |done, one| {
        done.and(finish(session, one, said, now))
    })
}

fn finish(session: Option<&Session>, held: Held, said: bool, now: u64) -> io::Result<()> {
    let Held {
        dir,
        mut record,
        lock,
        taking,
    } = held;
    let takes = taking.is_some();
    let report = report_to(&dir, heir(session, &record));
    let mut noted = Vec::new();
    let moved = match (session, taking) {
        (Some(session), Some(read)) => read.and_then(|notes| {
            noted = notes
                .iter()
                .map(|(detail, _)| note_key(session, detail))
                .collect();
            if said {
                proposals::adopt(&dir, &session.own, record.days)
            } else {
                Err(io::Error::other("the checkout-gone gap was not written"))
            }
        }),
        _ => Ok(()),
    };
    let staged = drop_staged_files(&dir);
    let done = moved.and_then(|()| expire_drafts(&dir, record.days, now, &report));
    if done.is_err() && said && !noted.is_empty() {
        let _ = tell(&dir, noted);
    }
    record.taken |= takes && done.is_ok();
    if done.is_ok() && holds_nothing(&dir) {
        return remove(&dir, lock);
    }
    record.due = match done {
        Ok(()) if !staged => next_due(&dir, record.days, now).max(now),
        _ => now,
    };
    if record.due > now {
        let _ = fs::remove_file(dir.join(REPORTED));
    }
    let written = write_private_unsynced(&dir.join(RECORD), &encoded(&record));
    drop(lock);
    written.and(done)
}

fn written(area: &Path) -> Vec<(String, u64)> {
    let Ok(entries) = fs::read_dir(area) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.path().file_stem()?.to_str()?.to_string();
            let modified = entry.metadata().ok()?.modified().ok()?;
            let since = modified.duration_since(UNIX_EPOCH).ok()?;
            Some((name, u64::try_from(since.as_millis()).ok()?))
        })
        .collect()
}

fn drafts_written(dir: &Path) -> BTreeMap<String, u64> {
    let mut latest = BTreeMap::new();
    for (name, modified) in DRAFT_AREAS.iter().flat_map(|area| written(&dir.join(area))) {
        let held: &mut u64 = latest.entry(name).or_default();
        *held = (*held).max(modified);
    }
    latest
}

fn module_of(dir: &Path, name: &str) -> String {
    let draft = fs::read(dir.join(DRAFTS).join(format!("{name}.json")))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    draft
        .and_then(|draft| draft["module"].as_str().map(str::to_string))
        .unwrap_or_else(|| "(unreadable)".to_string())
}

fn drop_staged_files(dir: &Path) -> bool {
    let areas = [SEGMENTS, snapshot::SNAPSHOTS, DECISIONS, DERIVED];
    areas
        .into_iter()
        .chain([retention::TAKEN_DAYS])
        .chain(DRAFT_AREAS)
        .map(|area| dir.join(area))
        .chain(subdirectories(&dir.join(IMPORTS)))
        .chain([dir.to_path_buf()])
        .fold(false, |held, area| indexer::drop_staged(&area) | held)
}

fn expire_drafts(dir: &Path, days: u64, now: u64, report: &indexer::Report) -> io::Result<()> {
    let cutoff = |days| now.saturating_sub(retention::millis(days));
    let kept = |name: &str| retention::kept_days(dir, name, days);
    let due: Vec<(String, u64)> = drafts_written(dir)
        .into_iter()
        .filter(|(_, modified)| *modified < cutoff(days))
        .filter_map(|(name, modified)| {
            let days = kept(&name);
            (modified < cutoff(days)).then_some((name, days))
        })
        .collect();
    let waiting: BTreeSet<String> = proposals::waiting_in(dir).into_iter().collect();
    let gaps: Vec<(&str, String)> = due
        .iter()
        .filter(|(name, _)| waiting.contains(name))
        .map(|(name, days)| {
            let module = module_of(dir, name);
            let detail = format!("proposal {name} of module {module} was never landed and its draft is removed after {days} days without a change");
            (proposals::DRAFT_EXPIRED_GAP, detail)
        })
        .collect();
    if !gaps.is_empty() {
        report(&gaps)?;
    }
    let floor = |days| cutoff(retention::waiting_days(days));
    let decided = written(&dir.join(DECISIONS))
        .into_iter()
        .filter(|(name, modified)| *modified < floor(days) && *modified < floor(kept(name)))
        .map(|(name, _)| (DECISIONS, name));
    due.iter()
        .flat_map(|(name, _)| DRAFT_AREAS.map(|area| (area, name.clone())))
        .chain(decided)
        .try_for_each(|(area, name)| {
            unless_missing(fs::remove_file(dir.join(area).join(format!("{name}.json"))))
        })
}

fn next_due(dir: &Path, days: u64, now: u64) -> u64 {
    let own = |name: &str| retention::kept_days(dir, name, days);
    let kept = retention::millis(days);
    let held = retention::millis(retention::waiting_days(days));
    let segments = segments_dir(dir);
    let (Ok(names), Ok(scan)) = (reader::list_segments(&segments), reader::scan(&segments)) else {
        return now;
    };
    let left = links::undecided(&scan.records);
    let waiting: BTreeSet<&str> = left
        .open
        .iter()
        .chain(left.aside.iter().map(|aside| &aside.event))
        .map(|event| event.id.as_str())
        .collect();
    let mut inside: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for record in &scan.records {
        inside.entry(&record.segment).or_default().push(&record.id);
    }
    let of_segment = |name: &String| {
        let ids = inside.get(name.as_str()).map_or(&[][..], Vec::as_slice);
        let newest = ids
            .iter()
            .copied()
            .chain(name.get(..ulid::LENGTH))
            .filter_map(ulid::millis_of)
            .max()
            .unwrap_or_default();
        if newest.saturating_add(kept) > now {
            return newest.saturating_add(kept);
        }
        ids.iter()
            .filter(|id| waiting.contains(*id))
            .filter_map(|id| ulid::millis_of(id))
            .map(|made| made.saturating_add(held))
            .filter(|due| *due > now)
            .min()
            .unwrap_or(now)
    };
    let drafts = drafts_written(dir)
        .into_iter()
        .map(|(name, modified)| modified.saturating_add(retention::millis(own(&name))));
    let snapshots = written(&dir.join(snapshot::SNAPSHOTS))
        .into_iter()
        .map(|(_, modified)| modified.saturating_add(kept));
    let decisions = written(&dir.join(DECISIONS))
        .into_iter()
        .map(|(name, modified)| {
            modified.saturating_add(retention::millis(retention::waiting_days(own(&name))))
        });
    names
        .iter()
        .map(of_segment)
        .chain(drafts)
        .chain(snapshots)
        .chain(decisions)
        .min()
        .unwrap_or(NEVER_DUE)
}

fn holds_nothing(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.into_iter().all(|entry| {
        let Ok(entry) = entry else {
            return false;
        };
        match entry.file_name().to_str() {
            Some(RECORD | INDEX | LOCK | SECRET | DERIVED | retention::TAKEN_DAYS) => true,
            Some(name) if is_note(name) => true,
            Some(IMPORTS) => fileless(&entry.path()),
            Some(SEGMENTS | snapshot::SNAPSHOTS | DECISIONS) => empty(&entry.path()),
            Some(area) if DRAFT_AREAS.contains(&area) => empty(&entry.path()),
            _ => false,
        }
    })
}

fn empty(area: &Path) -> bool {
    fs::read_dir(area).is_ok_and(|mut entries| entries.next().is_none())
}

fn is_real_dir(entry: &fs::DirEntry) -> bool {
    entry.file_type().is_ok_and(|kind| kind.is_dir())
}

fn subdirectories(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(is_real_dir)
        .map(|entry| entry.path())
        .collect()
}

fn unless_missing(removed: io::Result<()>) -> io::Result<()> {
    match removed {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn remove(dir: &Path, lock: indexer::IndexLock) -> io::Result<()> {
    let removed = remove_bookkeeping(dir);
    drop(lock);
    let _ = fs::remove_dir(dir);
    removed
}

fn remove_bookkeeping(dir: &Path) -> io::Result<()> {
    [DERIVED, retention::TAKEN_DAYS]
        .into_iter()
        .try_for_each(|area| unless_missing(fs::remove_dir_all(dir.join(area))))?;
    let imports = dir.join(IMPORTS);
    let areas = [
        segments_dir(dir),
        dir.join(snapshot::SNAPSHOTS),
        dir.join(DECISIONS),
    ];
    areas
        .into_iter()
        .chain(DRAFT_AREAS.map(|area| dir.join(area)))
        .chain(subdirectories(&imports))
        .chain([imports])
        .try_for_each(|area| unless_missing(fs::remove_dir(area)))?;
    let notes = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_str().is_some_and(is_note))
        .map(|entry| entry.path());
    notes
        .chain([INDEX, SECRET, RECORD].map(|name| dir.join(name)))
        .try_for_each(|path| unless_missing(fs::remove_file(path)))
}

fn reports_of(dir: &Path, root: &str) -> io::Result<Vec<Note>> {
    let drafts = proposals::waiting_in(dir).len();
    let scan = reader::scan(&segments_dir(dir))?;
    let left = links::undecided(&scan.records);
    let mut reports: Vec<Note> = links::gaps_of(&scan)
        .iter()
        .filter(|gap| gap["reason"] == GONE_GAP)
        .filter_map(|gap| {
            let detail = gap["detail"].as_str()?.to_string();
            (!detail.starts_with(NOT_TAKEN)).then(|| (detail, gap.get(links::QUOTES).cloned()))
        })
        .collect();
    if drafts + left.open.len() + left.aside.len() > 0 {
        let what = describe(root, drafts, left.open.len(), left.aside.len());
        reports.push((what, quoting(dir, &left.open)));
    }
    Ok(reports)
}

fn quoting(dir: &Path, open: &[PromptEvent]) -> Option<Value> {
    let from = dir.file_name()?.to_str()?;
    let events: Vec<&str> = open
        .iter()
        .rev()
        .take(PREVIEWS)
        .map(|event| event.id.as_str())
        .collect();
    (!events.is_empty()).then(|| json!({"from": from, "events": events}))
}

fn describe(root: &str, drafts: usize, open: usize, aside: usize) -> String {
    format!(
        "the checkout {root} is gone: {drafts} waiting draft(s) taken over, {open} prompt(s) left open, {aside} set aside"
    )
}

fn quoted(workspace: &Path, quotes: &Value) -> Vec<String> {
    let from = quotes["from"].as_str().filter(|from| is_workspace_id(from));
    let (Some(from), Some(home)) = (from, crate::hook::data_home()) else {
        return Vec::new();
    };
    let dir = workspaces_dir(&home).join(from);
    let days = record_in(&dir).map_or(retention::DEFAULT_DAYS, |record| record.days);
    let floor =
        clock::now_millis().saturating_sub(retention::millis(retention::waiting_days(days)));
    let kept: Vec<&str> = quotes["events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|id| ulid::millis_of(id).is_some_and(|made| made >= floor))
        .collect();
    if kept.is_empty() {
        return Vec::new();
    }
    let Ok(scan) = reader::scan_mentioning(&segments_dir(&dir), &kept) else {
        return Vec::new();
    };
    let open = links::undecided(&scan.records).open;
    kept.iter()
        .filter_map(|id| open.iter().find(|event| event.id == *id))
        .map(|event| format!("\"{}\"", preview(workspace, &event.prompt, PREVIEW_CHARS)))
        .collect()
}

pub fn shown(workspace: &Path, mut gap: Value) -> Value {
    if gap["reason"] != GONE_GAP {
        return gap;
    }
    let quotes = gap
        .as_object_mut()
        .and_then(|members| members.remove(links::QUOTES));
    let Some(detail) = gap["detail"].as_str() else {
        return gap;
    };
    let head = detail
        .split_once(OPEN_LIST)
        .map_or(detail, |(head, _)| head);
    let previews = quotes.map_or_else(Vec::new, |quotes| quoted(workspace, &quotes));
    let mut said = head.to_string();
    if !previews.is_empty() {
        let list = scrub::preview(workspace, &previews.join(", "))
            .map_or_else(|| scrub::PREVIEW_WITHHELD.to_string(), |head| head.text);
        said.push_str(OPEN_LIST);
        said.push_str(&list);
    }
    gap["detail"] = Value::String(said);
    gap
}

pub fn others(workspace: &Path) -> Vec<Other> {
    let (Ok(Some(checkout)), Ok(own)) = (here(workspace, false), links::data_dir(workspace)) else {
        return Vec::new();
    };
    let mut found: Vec<Other> = checkouts_recorded()
        .filter(|(dir, sibling)| checkout.shares(sibling) && *dir != own && !sibling.gone())
        .filter_map(|(dir, sibling)| {
            let drafts = proposals::waiting_in(&dir).len();
            let records = reader::scan_newest(&segments_dir(&dir), Some(RECENT_SEGMENTS));
            let prompts = records.map_or(0, |scan| links::undecided(&scan.records).open.len());
            (drafts + prompts > 0).then_some(Other {
                root: sibling.root,
                drafts,
                prompts,
            })
        })
        .collect();
    found.sort_by(|left, right| left.root.cmp(&right.root));
    found
}
