use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use sha2::{Digest, Sha256};

use super::layout::{create_private_file, make_dirs};
use super::{clock, record, ulid, writer};
use crate::ignore_rules::{Ignores, IGNORE_FILE};
use crate::paths::join_root;
use crate::source::SOURCE_EXTENSION;

pub const SNAPSHOTS: &str = "snapshots";
pub const FILE_CAP: usize = 10_000;
pub const OPEN_PER_SESSION: usize = 8;
const WALK_THREADS: usize = 8;
pub const LIVE_WINDOW_MILLIS: u64 = 24 * 60 * 60 * 1000;
pub const TOO_LARGE_GAP: &str = "snapshot-too-large";
pub const FAILED_GAP: &str = "snapshot-failed";
const HASHED_FILE_BYTES: u64 = 1 << 20;
const HASHED_BYTES: u64 = 8 << 20;
const DIGEST_BYTES: usize = 16;
const SESSION_BYTES: usize = 8;
const VERSION: &str = "napl-snapshot 1";
const LATEST: &str = "latest";
const OPEN: &str = "open";
const KEPT: &str = "kept";
const SKIPPED: [&str; 6] = [
    ".git",
    ".napl",
    "node_modules",
    "target",
    "tmp",
    "__pycache__",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stat {
    size: u64,
    modified: i64,
    changed: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    stat: Stat,
    digest: Option<[u8; DIGEST_BYTES]>,
}

pub type Tree = BTreeMap<String, Seen>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub event: String,
    session: String,
    kept: bool,
    path: PathBuf,
}

#[cfg(unix)]
fn stat_of(meta: &fs::Metadata) -> Stat {
    use std::os::unix::fs::MetadataExt as _;
    let nanos =
        |seconds: i64, rest: i64| seconds.saturating_mul(1_000_000_000).saturating_add(rest);
    Stat {
        size: meta.len(),
        modified: nanos(meta.mtime(), meta.mtime_nsec()),
        changed: nanos(meta.ctime(), meta.ctime_nsec()),
    }
}

#[cfg(not(unix))]
fn stat_of(meta: &fs::Metadata) -> Stat {
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| {
            i64::try_from(since.as_nanos()).unwrap_or(i64::MAX)
        });
    Stat {
        size: meta.len(),
        modified,
        changed: 0,
    }
}

fn store_of(data: &Path) -> PathBuf {
    let store = data.parent().and_then(Path::parent).unwrap_or(data);
    fs::canonicalize(store).unwrap_or_else(|_| store.to_path_buf())
}

struct Dir {
    path: String,
    ignores: Arc<Ignores>,
}

#[derive(Default)]
struct Found {
    files: Vec<(String, Seen)>,
    dirs: Vec<Dir>,
    prompts: Vec<String>,
}

fn is_prompt(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|extension| extension == SOURCE_EXTENSION)
}

struct Walk<'a> {
    root: &'a Path,
    store: PathBuf,
    count: AtomicUsize,
}

fn scan(walk: &Walk, dir: &Dir, found: &mut Found) -> io::Result<()> {
    let full = walk.root.join(&dir.path);
    if full == walk.store {
        return Ok(());
    }
    let top = dir.path.is_empty();
    let entries: Vec<fs::DirEntry> = match fs::read_dir(&full) {
        Ok(entries) => entries.filter_map(std::result::Result::ok).collect(),
        Err(error) if top => return Err(error),
        Err(_) => return Ok(()),
    };
    let named = |wanted: &str| entries.iter().find(|entry| entry.file_name() == wanted);
    let nested = !top
        && named(".napl").is_some_and(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()));
    if nested {
        return Ok(());
    }
    let mut ignores = Arc::clone(&dir.ignores);
    if !top && named(IGNORE_FILE).is_some() {
        let _ = Arc::make_mut(&mut ignores).enter(walk.root, &dir.path);
    }
    for entry in &entries {
        let (Ok(name), Ok(kind)) = (entry.file_name().into_string(), entry.file_type()) else {
            continue;
        };
        let path = join_root(&dir.path, &name);
        if kind.is_dir() {
            if !SKIPPED.contains(&name.as_str()) && !ignores.ignored(&path, true) {
                let ignores = Arc::clone(&ignores);
                found.dirs.push(Dir { path, ignores });
            }
        } else if kind.is_file() && name != ".git" {
            if is_prompt(&name) {
                found.prompts.push(path.clone());
            }
            if ignores.ignored(&path, false) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let seen = Seen {
                stat: stat_of(&meta),
                digest: None,
            };
            found.files.push((path, seen));
            if walk.count.fetch_add(1, Ordering::Relaxed) >= FILE_CAP {
                break;
            }
        }
    }
    Ok(())
}

fn scan_all(walk: &Walk, dirs: &[Dir]) -> io::Result<Found> {
    let mut found = Found::default();
    for dir in dirs {
        if walk.count.load(Ordering::Relaxed) > FILE_CAP {
            break;
        }
        scan(walk, dir, &mut found)?;
    }
    Ok(found)
}

fn scan_level(walk: &Walk, level: &[Dir], threads: usize) -> Vec<io::Result<Found>> {
    if threads < 2 || level.len() < threads {
        return vec![scan_all(walk, level)];
    }
    std::thread::scope(|scope| {
        let running: Vec<_> = level
            .chunks(level.len().div_ceil(threads))
            .map(|dirs| scope.spawn(move || scan_all(walk, dirs)))
            .collect();
        running
            .into_iter()
            .map(|one| {
                one.join()
                    .unwrap_or_else(|_| Err(io::Error::other("a walking thread aborted")))
            })
            .collect()
    })
}

pub fn walk(root: &Path, data: &Path) -> io::Result<Option<Tree>> {
    walk_listing(root, data, &mut Vec::new())
}

fn walk_listing(root: &Path, data: &Path, prompts: &mut Vec<String>) -> io::Result<Option<Tree>> {
    let ignores = Ignores::at_root(root).map_err(|error| io::Error::other(error.detail))?;
    let walk = Walk {
        root,
        store: store_of(data),
        count: AtomicUsize::new(0),
    };
    let threads = std::thread::available_parallelism()
        .map_or(1, NonZeroUsize::get)
        .min(WALK_THREADS);
    let mut files = Vec::new();
    let mut level = vec![Dir {
        path: String::new(),
        ignores: Arc::new(ignores),
    }];
    while !level.is_empty() {
        let scanned = scan_level(&walk, &level, threads);
        level = Vec::new();
        for found in scanned {
            let found = found?;
            files.extend(found.files);
            level.extend(found.dirs);
            prompts.extend(found.prompts);
        }
        if walk.count.load(Ordering::Relaxed) > FILE_CAP {
            return Ok(None);
        }
    }
    Ok(Some(files.into_iter().collect()))
}

fn digest_file(path: &Path, size: u64, budget: &mut u64) -> Option<[u8; DIGEST_BYTES]> {
    if size > HASHED_FILE_BYTES || size > *budget {
        return None;
    }
    *budget -= size;
    let digest = Sha256::digest(fs::read(path).ok()?);
    digest[..DIGEST_BYTES].try_into().ok()
}

fn remember(root: &Path, tree: &mut Tree, previous: &Tree) {
    let mut budget = HASHED_BYTES;
    for (path, seen) in tree.iter_mut() {
        seen.digest = match previous.get(path) {
            Some(old) if old.stat == seen.stat => old.digest,
            _ => digest_file(&root.join(path), seen.stat.size, &mut budget),
        };
    }
}

fn changed(root: &Path, before: &Tree, now: &Tree) -> Vec<String> {
    let mut budget = HASHED_BYTES;
    let mut paths = Vec::new();
    for (path, old) in before {
        let differs = match now.get(path) {
            Some(new) if new.stat == old.stat => false,
            Some(new) => {
                new.stat.size != old.stat.size
                    || old.digest.is_none()
                    || digest_file(&root.join(path), new.stat.size, &mut budget) != old.digest
            }
            None => fs::symlink_metadata(root.join(path))
                .map_or(true, |meta| stat_of(&meta) != old.stat),
        };
        if differs {
            paths.push(path.clone());
        }
    }
    paths.extend(
        now.keys()
            .filter(|path| !before.contains_key(*path))
            .cloned(),
    );
    paths
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<[u8; DIGEST_BYTES]> {
    let mut out = [0u8; DIGEST_BYTES];
    if text.len() != DIGEST_BYTES * 2 || !text.is_ascii() {
        return None;
    }
    for (at, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[at * 2..at * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn encode(tree: &Tree) -> String {
    let mut out = format!("{VERSION}\0");
    for (path, seen) in tree {
        let digest = seen
            .digest
            .map_or_else(|| "-".to_string(), |held| hex(&held));
        let Stat {
            size,
            modified,
            changed,
        } = seen.stat;
        let _ = write!(out, "{size} {modified} {changed} {digest} {path}\0");
    }
    out
}

fn decode_entry(entry: &str) -> Option<(String, Seen)> {
    let mut fields = entry.splitn(5, ' ');
    let stat = Stat {
        size: fields.next()?.parse().ok()?,
        modified: fields.next()?.parse().ok()?,
        changed: fields.next()?.parse().ok()?,
    };
    let digest = unhex(fields.next()?);
    Some((fields.next()?.to_string(), Seen { stat, digest }))
}

fn decode(text: &str) -> Option<Tree> {
    let mut entries = text.strip_suffix('\0')?.split('\0');
    if entries.next()? != VERSION {
        return None;
    }
    entries.map(decode_entry).collect()
}

fn read(path: &Path) -> io::Result<Tree> {
    decode(&fs::read_to_string(path)?).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a snapshot", path.display()),
        )
    })
}

fn session_key(session: &str) -> String {
    hex(&Sha256::digest(session.as_bytes())[..SESSION_BYTES])
}

fn named(path: PathBuf) -> Option<Held> {
    let (stem, state) = path.file_name()?.to_str()?.split_once('.')?;
    let (event, session) = stem.split_once('-')?;
    if !ulid::is_valid(event) || !(state == OPEN || state == KEPT) {
        return None;
    }
    Some(Held {
        event: event.to_string(),
        session: session.to_string(),
        kept: state == KEPT,
        path,
    })
}

pub fn held(data: &Path) -> Vec<Held> {
    let Ok(entries) = fs::read_dir(data.join(SNAPSHOTS)) else {
        return Vec::new();
    };
    let mut held: Vec<Held> = entries
        .filter_map(|entry| named(entry.ok()?.path()))
        .collect();
    held.sort_by(|left, right| left.event.cmp(&right.event));
    held
}

fn of_session(data: &Path, session: &str) -> Vec<Held> {
    let key = session_key(session);
    held(data)
        .into_iter()
        .filter(|held| held.session == key)
        .collect()
}

pub fn differences(root: &Path, held: &Held, now: &Tree) -> Vec<String> {
    read(&held.path).map_or_else(|_| Vec::new(), |before| changed(root, &before, now))
}

fn save(data: &Path, event: &str, session: &str, tree: &Tree) -> io::Result<()> {
    let dir = data.join(SNAPSHOTS);
    make_dirs(&dir)?;
    let process = std::process::id();
    let staged = dir.join(format!("{event}.tmp-{process}"));
    create_private_file(&staged)?.write_all(encode(tree).as_bytes())?;
    let target = dir.join(format!("{event}-{}.{OPEN}", session_key(session)));
    fs::rename(&staged, &target)?;
    let link = dir.join(format!("{LATEST}.tmp-{process}"));
    let _ = fs::remove_file(&link);
    if fs::hard_link(&target, &link).is_ok() {
        let _ = fs::rename(&link, dir.join(LATEST));
    }
    Ok(())
}

fn append_gap(segment: &mut writer::Segment, reason: &str, detail: &str) -> io::Result<()> {
    let id = segment.next_id();
    let at = clock::rfc3339(clock::now_millis());
    segment.append(&record::gap(&id, reason, detail, &at))
}

fn too_large(segment: &mut writer::Segment, event: &str) -> io::Result<()> {
    let detail = format!("the workspace holds more than {FILE_CAP} files that are not ignored, so a file changed by anything but an edit tool is not listed for prompt event {event}");
    append_gap(segment, TOO_LARGE_GAP, &detail)
}

fn record_changes(
    segment: &mut writer::Segment,
    root: &Path,
    now: &Tree,
    held: &Held,
) -> io::Result<()> {
    let before = match read(&held.path) {
        Ok(before) => before,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            close(std::slice::from_ref(held));
            let detail = format!(
                "the snapshot of prompt event {} does not read: {error}",
                held.event
            );
            return append_gap(segment, FAILED_GAP, &detail);
        }
    };
    let paths = changed(root, &before, now);
    if paths.is_empty() {
        return Ok(());
    }
    let id = segment.next_id();
    let at = clock::rfc3339(clock::now_millis());
    segment.append(&record::changes(&id, &held.event, &paths, &at))
}

pub fn begin(
    segment: &mut writer::Segment,
    data: &Path,
    root: &Path,
    session: &str,
    event: &str,
    prompts: &mut Option<Vec<String>>,
) -> io::Result<()> {
    let mut listed = Vec::new();
    let walked = walk_listing(root, data, &mut listed)?;
    *prompts = Some(listed);
    let Some(mut tree) = walked else {
        return too_large(segment, event);
    };
    let (stopped, running): (Vec<Held>, Vec<Held>) = of_session(data, session)
        .into_iter()
        .partition(|held| held.kept);
    let surplus = (running.len() + 1).saturating_sub(OPEN_PER_SESSION);
    for held in stopped.iter().chain(running.iter().take(surplus)) {
        record_changes(segment, root, &tree, held)?;
        close(std::slice::from_ref(held));
    }
    if let Ok(previous) = read(&data.join(SNAPSHOTS).join(LATEST)) {
        remember(root, &mut tree, &previous);
    }
    save(data, event, session, &tree)
}

pub fn settle(
    segment: &mut writer::Segment,
    data: &Path,
    root: &Path,
    session: &str,
) -> io::Result<Vec<Held>> {
    let held = of_session(data, session);
    let Some(first) = held.first() else {
        return Ok(held);
    };
    match walk(root, data)? {
        Some(now) => {
            for one in &held {
                record_changes(segment, root, &now, one)?;
            }
        }
        None => too_large(segment, &first.event)?,
    }
    Ok(held)
}

pub fn keep(held: &[Held]) {
    for one in held.iter().filter(|one| !one.kept) {
        let _ = fs::rename(&one.path, one.path.with_extension(KEPT));
    }
}

pub fn close(held: &[Held]) {
    for one in held {
        let _ = fs::remove_file(&one.path);
    }
}

pub fn sweep(data: &Path, now_millis: u64, retention_millis: u64) {
    let cutoff = now_millis.saturating_sub(retention_millis);
    let Ok(entries) = fs::read_dir(data.join(SNAPSHOTS)) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .is_some_and(|since| since.as_millis() < u128::from(cutoff));
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
}
