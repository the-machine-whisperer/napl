use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Value};

use super::layout::{
    make_dirs, segments_dir, workspace_id, workspaces_dir, write_private_atomic,
    write_private_unsynced, INDEX, LOCK, SECRET, SEGMENTS,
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
const SETTINGS: &str = "config.json";
const IMPORTS: &str = "imports";
const LOOKED: &str = "looked";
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
        let id = workspace_id(Path::new(&self.root));
        data.file_name().is_some_and(|name| name == id.as_str())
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

fn as_folder(root: &Path) -> Option<Checkout> {
    let repository = git::common_git_dir(root).and_then(|common| identity_in(&common));
    Some(Checkout {
        root: root.to_str()?.to_string(),
        repository: repository.unwrap_or_default(),
        at: String::new(),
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
    Some(Checkout {
        root: value["root"].as_str()?.to_string(),
        repository: value["repository"].as_str()?.to_string(),
        at: value["at"].as_str().unwrap_or_default().to_string(),
        days: value["days"].as_u64().unwrap_or(retention::DEFAULT_DAYS),
        taken: value["taken"] == true,
        due: value["due"].as_u64().unwrap_or_default(),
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
    write_private_atomic(&target, &bytes)
}

fn is_workspace_id(name: &str) -> bool {
    name.len() == WORKSPACE_ID_CHARS && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn directories() -> impl Iterator<Item = (PathBuf, Option<Checkout>)> {
    crate::hook::data_home()
        .and_then(|home| fs::read_dir(workspaces_dir(&home)).ok())
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let dir = entry.path();
            if let Some(record) = record_in(&dir) {
                return record.names(&dir).then_some((dir, Some(record)));
            }
            let ours =
                is_real_dir(&entry) && entry.file_name().to_str().is_some_and(is_workspace_id);
            ours.then_some((dir, None))
        })
}

fn registered() -> impl Iterator<Item = (PathBuf, Checkout)> {
    directories().filter_map(|(dir, record)| Some((dir, record?)))
}

fn unrecorded(dir: &Path) -> bool {
    record_in(dir).is_none_or(|record| record.names(dir) && record.moved())
}

pub fn register(folder: &Path) -> io::Result<()> {
    let root = links::canonical(folder);
    let workspace = root.join(".napl").is_dir();
    let found = if workspace && git::enclosing_repository(&root).is_some() {
        here(&root, true)?
    } else {
        as_folder(&root)
    };
    let Some(mut checkout) = found else {
        return Ok(());
    };
    if workspace {
        checkout.days = retention::days(&root);
    }
    let data = links::data_dir(folder)?;
    if checkout.folder && holds_checkout(&data) {
        return Ok(());
    }
    write_record(&data, &checkout)
}

fn holds_checkout(data: &Path) -> bool {
    record_in(data).is_some_and(|held| !held.folder && held.names(data))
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
    let mut recorded = Vec::new();
    let mut unrecorded = Vec::new();
    for (dir, record) in directories() {
        match record {
            Some(record) if !record.moved() => recorded.push((dir, record)),
            _ => unrecorded.extend(turn_of(&dir, now).map(|looked| (looked, dir))),
        }
    }
    let (waiting, rest): (Vec<_>, Vec<_>) = recorded
        .into_iter()
        .filter_map(|(dir, record)| {
            let takes = session.is_some_and(|session| session.takes(&record, &dir));
            ((takes || record.due <= now) && record.gone()).then_some((takes, record, dir))
        })
        .partition(|(takes, record, dir)| *takes && holds_waiting(dir, record.days, now));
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
    let swept = bounded(gone, now, |dir| work_on(session, dir, now));
    let quiet = unrecorded.into_iter().map(|(_, dir)| dir);
    let settled = bounded(quiet, now, |dir| work_on_unrecorded(dir, now));
    taken.and(swept).and(settled)
}

fn bounded(
    dirs: impl Iterator<Item = PathBuf>,
    now: u64,
    work: impl Fn(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let mut done = Ok(());
    for (worked, dir) in dirs.take(WORKED_PER_SESSION).enumerate() {
        if worked > 0 && clock::now_millis() >= now.saturating_add(WORK_MILLIS) {
            break;
        }
        done = done.and(work(&dir));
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

fn written_after(dir: &Path, below: &str, floor: u64, own_sweeps: bool) -> Option<String> {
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
            if let Some(young) = written_after(dir, &path, floor, own_sweeps) {
                return Some(young);
            }
        } else if path != LOCK
            && path != LOOKED
            && (own_sweeps || !sweeps_own(&path))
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
                let bookkeeping = matches!(entry.file_name().to_str(), Some(LOCK | LOOKED));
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

fn work_on_unrecorded(dir: &Path, now: u64) -> io::Result<()> {
    let floor = quiet_floor(now);
    let young = written_after(dir, "", floor, false).or_else(|| {
        let just_made = fileless(dir) && written_at(dir).is_none_or(|at| at > floor);
        just_made.then(|| ITSELF.to_string())
    });
    if let Some(waits_for) = young {
        return note_look(dir, &waits_for);
    }
    let Ok(lock) = indexer::acquire(dir) else {
        return Ok(());
    };
    if !unrecorded(dir) || written_after(dir, "", floor, false).is_some() {
        return Ok(());
    }
    let days = retention::DEFAULT_DAYS;
    let segments = segments_dir(dir);
    let report = |gaps: &[(&str, String)]| {
        links::append_gaps(&mut writer::create(&segments, SWEEP_WRITER)?, gaps)
    };
    indexer::sweep_reporting(&segments, now, days, &report);
    snapshot::sweep(dir, now, retention::millis(days));
    expire_drafts(dir, days, now, &report)?;
    if holds_nothing(dir, false) {
        return remove(dir, lock, false);
    }
    let waits_for = written_after(dir, "", floor, true).unwrap_or_else(|| {
        let settled = next_due(dir, days, now) == NEVER_DUE;
        if settled { LOOKED } else { "" }.to_string()
    });
    note_look(dir, &waits_for)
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
    settle(Some(session), held, now).and(say_left(session.workspace, &left))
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

fn say_left(workspace: &Path, left: &[String]) -> io::Result<()> {
    if left.is_empty() {
        return Ok(());
    }
    let named: Vec<&str> = left.iter().take(PREVIEWS).map(String::as_str).collect();
    let detail = format!(
        "{NOT_TAKEN}: {}, another process holds them or time ran out, a later session-start takes them over: {}",
        left.len(),
        named.join(", ")
    );
    links::record_gaps(workspace, &[(GONE_GAP, detail)])
}

fn work_on(session: Option<&Session>, dir: &Path, now: u64) -> io::Result<()> {
    let Ok(lock) = indexer::acquire(dir) else {
        return Ok(());
    };
    let held = prepare(session, dir.to_path_buf(), lock, now);
    settle(session, held.into_iter().collect(), now)
}

fn heir<'a>(session: Option<&Session<'a>>, record: &Checkout) -> Option<&'a Path> {
    session
        .filter(|session| session.checkout.repository == record.repository)
        .map(|session| session.workspace)
}

fn report_to(heir: Option<&Path>) -> impl Fn(&[(&str, String)]) -> io::Result<()> + '_ {
    move |gaps| heir.map_or(Ok(()), |workspace| links::record_gaps(workspace, gaps))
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
    let report = report_to(heir(session, &record));
    indexer::sweep_reporting(&segments_dir(&dir), now, record.days, &report);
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
    let reports: Vec<Note> = held
        .iter()
        .filter_map(|one| one.taking.as_ref()?.as_ref().ok())
        .flatten()
        .cloned()
        .collect();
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
    let report = report_to(heir(session, &record));
    let moved = match (session, taking) {
        (Some(session), Some(read)) => read.and_then(|_| {
            if said {
                proposals::adopt(&dir, &session.own)
            } else {
                Err(io::Error::other("the checkout-gone gap was not written"))
            }
        }),
        _ => Ok(()),
    };
    let done = moved.and_then(|()| expire_drafts(&dir, record.days, now, &report));
    record.taken |= takes && done.is_ok();
    if done.is_ok() && holds_nothing(&dir, true) {
        return remove(&dir, lock, true);
    }
    record.due = match done {
        Ok(()) => next_due(&dir, record.days, now).max(now),
        Err(_) => now,
    };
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

fn expire_drafts(dir: &Path, days: u64, now: u64, report: &indexer::Report) -> io::Result<()> {
    for area in DRAFT_AREAS.iter().chain([&DECISIONS]) {
        indexer::drop_staged(&dir.join(area));
    }
    indexer::drop_staged(&dir.join(snapshot::SNAPSHOTS));
    for source in subdirectories(&dir.join(IMPORTS)) {
        indexer::drop_staged(&source);
    }
    indexer::drop_staged(dir);
    let cutoff = |days| now.saturating_sub(retention::millis(days));
    let due: Vec<String> = drafts_written(dir)
        .into_iter()
        .filter(|(_, modified)| *modified < cutoff(days))
        .map(|(name, _)| name)
        .collect();
    let waiting: BTreeSet<String> = proposals::waiting_in(dir).into_iter().collect();
    let gaps: Vec<(&str, String)> = due
        .iter()
        .filter(|name| waiting.contains(*name))
        .map(|name| {
            let module = module_of(dir, name);
            let detail = format!("proposal {name} of module {module} was never landed and its draft is removed after {days} days without a change");
            (proposals::DRAFT_EXPIRED_GAP, detail)
        })
        .collect();
    if !gaps.is_empty() {
        report(&gaps)?;
    }
    let decided = written(&dir.join(DECISIONS))
        .into_iter()
        .filter(|(_, modified)| *modified < cutoff(retention::waiting_days(days)))
        .map(|(name, _)| (DECISIONS, name));
    due.iter()
        .flat_map(|name| DRAFT_AREAS.map(|area| (area, name.clone())))
        .chain(decided)
        .try_for_each(|(area, name)| {
            unless_missing(fs::remove_file(dir.join(area).join(format!("{name}.json"))))
        })
}

fn next_due(dir: &Path, days: u64, now: u64) -> u64 {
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
        .into_values()
        .map(|modified| modified.saturating_add(kept));
    let snapshots = written(&dir.join(snapshot::SNAPSHOTS))
        .into_iter()
        .map(|(_, modified)| modified.saturating_add(kept));
    let decisions = written(&dir.join(DECISIONS))
        .into_iter()
        .map(|(_, modified)| modified.saturating_add(held));
    names
        .iter()
        .map(of_segment)
        .chain(drafts)
        .chain(snapshots)
        .chain(decisions)
        .min()
        .unwrap_or(NEVER_DUE)
}

fn holds_nothing(dir: &Path, gone: bool) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.into_iter().all(|entry| {
        let Ok(entry) = entry else {
            return false;
        };
        match entry.file_name().to_str() {
            Some(RECORD | INDEX | LOCK | SECRET | DERIVED | LOOKED) => true,
            Some(SETTINGS) => gone,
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

fn remove(dir: &Path, lock: indexer::IndexLock, gone: bool) -> io::Result<()> {
    let removed = remove_bookkeeping(dir, gone);
    drop(lock);
    let _ = fs::remove_dir(dir);
    removed
}

fn remove_bookkeeping(dir: &Path, gone: bool) -> io::Result<()> {
    unless_missing(fs::remove_dir_all(dir.join(DERIVED)))?;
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
    [INDEX, SECRET, LOOKED]
        .into_iter()
        .chain(gone.then_some(SETTINGS))
        .chain([RECORD])
        .try_for_each(|name| unless_missing(fs::remove_file(dir.join(name))))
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
    let mut found: Vec<Other> = registered()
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
