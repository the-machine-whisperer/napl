use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::layout::{
    create_private_file, ensure_workspace_key, segments_dir, write_private_atomic, INDEX, LOCK,
};
use super::reader::{
    list_segments, order_digest, process_alive, scan, scan_named, segment_writer, Scan,
};
use super::record::{frame, kind_of, parse_line};
use super::retention;
use super::ulid::{encode, fresh_random, millis_of, LENGTH};
use super::writer::sync_directory;
use super::{links, writer};

pub const WARNING_MILLIS: u64 = 14 * 24 * 60 * 60 * 1000;
pub const PROMPT_EXPIRED_GAP: &str = "prompt-expired";
const SWEEP_LIMIT: usize = 4096;
pub const COMPACT_THRESHOLD: usize = 128;
pub const QUIET_MILLIS: u64 = 10 * 60 * 1000;
const COMPACT_LIMIT: usize = 2048;
const COMPACT_SPAN_MILLIS: u64 = 24 * 60 * 60 * 1000;
const COMPACT_BYTES: usize = 4 << 20;
const COMPACT_FILES: usize = 8;
const COMPACT_WRITER: &str = "compact";
const STAGED: &str = ".tmp-";

#[derive(Debug)]
pub enum IndexError {
    Locked { holder: Option<u64> },
    Io(io::Error),
}

impl From<io::Error> for IndexError {
    fn from(error: io::Error) -> IndexError {
        IndexError::Io(error)
    }
}

pub struct IndexLock {
    path: PathBuf,
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn holder_of(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn claim(path: &Path) -> io::Result<File> {
    let mut file = create_private_file(path)?;
    writeln!(file, "{}", std::process::id())?;
    Ok(file)
}

pub fn acquire(workspace: &Path) -> Result<IndexLock, IndexError> {
    let path = workspace.join(LOCK);
    for _ in 0..2 {
        match claim(&path) {
            Ok(_) => return Ok(IndexLock { path }),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let holder = holder_of(&path);
                match holder {
                    Some(pid) if !process_alive(pid) => {
                        let _ = fs::remove_file(&path);
                    }
                    _ => return Err(IndexError::Locked { holder }),
                }
            }
            Err(error) => return Err(IndexError::Io(error)),
        }
    }
    Err(IndexError::Locked {
        holder: holder_of(&path),
    })
}

pub fn describe(scanned: &Scan) -> Value {
    let gaps: Vec<Value> = scanned
        .gaps
        .iter()
        .map(|gap| json!({"segment": gap.segment, "reason": gap.reason, "detail": gap.detail}))
        .collect();
    let names: Vec<&str> = scanned
        .segments
        .iter()
        .map(|segment| segment.name.as_str())
        .collect();
    json!({
        "v": 1,
        "segments": names,
        "records": scanned.records.len(),
        "orderSha256": order_digest(&scanned.records),
        "gaps": gaps,
    })
}

fn expired(segments_dir: &Path, name: &str, cutoff: u64) -> bool {
    let live = segment_writer(name)
        .and_then(|writer| writer.parse::<u64>().ok())
        .is_some_and(process_alive);
    !live
        && scan_named(segments_dir, &[name.to_string()])
            .records
            .iter()
            .all(|record| millis_of(&record.id).is_some_and(|made| made < cutoff))
}

struct Removal {
    ids: BTreeSet<String>,
    rewrites: Vec<(String, Vec<u8>)>,
}

fn target_of(record: &Value) -> Option<&str> {
    matches!(kind_of(record), Some("changes" | "disposition"))
        .then(|| record["event"].as_str())
        .flatten()
}

fn plan_removal(all: &Scan, doomed: &[String], floor: u64) -> Removal {
    let left = links::undecided(&all.records);
    let waiting: BTreeSet<&str> = left
        .open
        .iter()
        .chain(left.aside.iter().map(|aside| &aside.event))
        .map(|event| event.id.as_str())
        .filter(|id| millis_of(id).is_some_and(|made| made >= floor))
        .collect();
    let doomed_names: BTreeSet<&str> = doomed.iter().map(String::as_str).collect();
    let (going, staying): (Vec<_>, Vec<_>) = all
        .records
        .iter()
        .partition(|record| doomed_names.contains(record.segment.as_str()));
    let elsewhere: BTreeSet<&str> = staying.iter().map(|record| record.id.as_str()).collect();
    let kept = |id: &str, value: &Value| match target_of(value) {
        Some(target) => waiting.contains(target) || elsewhere.contains(target),
        None => kind_of(value) == Some("event") && waiting.contains(id),
    };
    let mut ids = BTreeSet::new();
    let mut held: BTreeSet<&str> = BTreeSet::new();
    for record in going {
        if kept(&record.id, &record.value) {
            held.insert(record.segment.as_str());
        } else {
            ids.insert(record.id.clone());
        }
    }
    let rewrites = held
        .into_iter()
        .map(|name| {
            let lines = all
                .records
                .iter()
                .filter(|record| record.segment == name && kept(&record.id, &record.value))
                .flat_map(|record| frame(&record.value))
                .collect();
            (name.to_string(), lines)
        })
        .collect();
    Removal { ids, rewrites }
}

pub type Report<'a> = dyn Fn(&[(&str, String)]) -> io::Result<()> + 'a;

fn report_removals(
    all: &Scan,
    going: &BTreeSet<String>,
    days: u64,
    report: &Report,
) -> io::Result<()> {
    let left = links::undecided(&all.records);
    let open = left.open.iter().map(|event| {
        (
            &event.id,
            format!("prompt event {} had no disposition", event.id),
        )
    });
    let aside = left.aside.iter().map(|aside| {
        let id = &aside.event.id;
        (id, format!("prompt event {id} was set aside"))
    });
    let gaps: Vec<(&str, String)> = open
        .chain(aside)
        .filter(|(id, _)| going.contains(*id))
        .map(|(_, what)| {
            let detail = format!("{what} and its record is removed after {days} days");
            (PROMPT_EXPIRED_GAP, detail)
        })
        .collect();
    if gaps.is_empty() {
        return Ok(());
    }
    report(&gaps)
}

fn staged_writer(name: &str) -> Option<u64> {
    let (_, after) = name.split_once(STAGED)?;
    after.split('-').next()?.parse().ok()
}

pub fn staged_base(name: &str) -> Option<&str> {
    staged_writer(name)?;
    name.split_once(STAGED).map(|(base, _)| base)
}

pub fn drop_staged(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut held = false;
    for entry in entries.flatten() {
        let Some(writer) = entry.file_name().to_str().and_then(staged_writer) else {
            continue;
        };
        if process_alive(writer) {
            held = true;
        } else {
            let _ = fs::remove_file(entry.path());
        }
    }
    held
}

pub fn sweep(segments_dir: &Path, now_millis: u64, retention_days: u64) -> usize {
    sweep_reporting(segments_dir, now_millis, retention_days, &|gaps| {
        let mut segment = writer::create(segments_dir, &std::process::id().to_string())?;
        links::append_gaps(&mut segment, gaps)
    })
}

pub fn sweep_reporting(
    segments_dir: &Path,
    now_millis: u64,
    retention_days: u64,
    report: &Report,
) -> usize {
    drop_staged(segments_dir);
    let cutoff = now_millis.saturating_sub(retention::millis(retention_days));
    let waiting_days = retention::waiting_days(retention_days);
    let floor = now_millis.saturating_sub(retention::millis(waiting_days));
    let Ok(names) = list_segments(segments_dir) else {
        return 0;
    };
    let doomed: Vec<String> = names
        .into_iter()
        .take_while(|name| {
            name.get(..LENGTH)
                .and_then(millis_of)
                .is_some_and(|made| made < cutoff)
        })
        .take(SWEEP_LIMIT)
        .filter(|name| expired(segments_dir, name, cutoff))
        .collect();
    if doomed.is_empty() {
        return 0;
    }
    let Ok(all) = scan(segments_dir) else {
        return 0;
    };
    let removal = plan_removal(&all, &doomed, floor);
    if report_removals(&all, &removal.ids, waiting_days, report).is_err() {
        return 0;
    }
    let held: BTreeSet<&str> = removal
        .rewrites
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    for (name, lines) in &removal.rewrites {
        let path = segments_dir.join(name);
        if fs::read(&path).is_ok_and(|bytes| bytes != *lines) {
            rewrite(&path, lines);
        }
    }
    doomed
        .iter()
        .filter(|name| !held.contains(name.as_str()))
        .filter(|name| fs::remove_file(segments_dir.join(name)).is_ok())
        .count()
}

fn rewrite(path: &Path, lines: &[u8]) {
    let written = fs::metadata(path).and_then(|found| found.modified());
    let rewritten = write_private_atomic(path, lines);
    if let (Ok(written), Ok(())) = (written, rewritten) {
        let _ = File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_modified(written));
    }
}

fn made_of(name: &str) -> Option<u64> {
    name.get(..LENGTH).and_then(millis_of)
}

fn carried_lines(segments_dir: &Path, name: &str) -> Option<Vec<u8>> {
    let scanned = scan_named(segments_dir, &[name.to_string()]);
    let has = |kind: &str| {
        scanned
            .records
            .iter()
            .any(|record| kind_of(&record.value) == Some(kind))
    };
    if !scanned.gaps.is_empty()
        || scanned.vanished
        || (has("started") && !has("event") && !has("gap"))
    {
        return None;
    }
    let bytes = fs::read(segments_dir.join(name)).ok()?;
    let mut carried = Vec::new();
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        let body = line.strip_suffix(b"\n")?;
        if kind_of(&parse_line(body).ok()?) != Some("started") {
            carried.extend_from_slice(line);
        }
    }
    (!carried.is_empty()).then_some(carried)
}

struct Chunk {
    oldest: u64,
    bytes: Vec<u8>,
    sources: Vec<String>,
}

fn gather(segments_dir: &Path, loose: Vec<(u64, String)>) -> Vec<Chunk> {
    let mut chunks: Vec<Chunk> = Vec::new();
    for (made, name) in loose.into_iter().take(COMPACT_LIMIT) {
        let Some(lines) = carried_lines(segments_dir, &name) else {
            continue;
        };
        let fits = chunks.last().is_some_and(|chunk| {
            made.saturating_sub(chunk.oldest) <= COMPACT_SPAN_MILLIS
                && chunk.bytes.len() + lines.len() <= COMPACT_BYTES
        });
        if !fits {
            if chunks.len() == COMPACT_FILES {
                break;
            }
            chunks.push(Chunk {
                oldest: made,
                bytes: Vec::new(),
                sources: Vec::new(),
            });
        }
        if let Some(chunk) = chunks.last_mut() {
            chunk.bytes.extend(lines);
            chunk.sources.push(name);
        }
    }
    chunks
}

fn merge_segments(segments_dir: &Path, now_millis: u64) -> io::Result<usize> {
    let quiet = now_millis.saturating_sub(QUIET_MILLIS);
    let loose: Vec<(u64, String)> = list_segments(segments_dir)?
        .into_iter()
        .filter(|name| segment_writer(name) != Some(COMPACT_WRITER))
        .filter_map(|name| made_of(&name).map(|made| (made, name)))
        .filter(|(made, _)| *made < quiet)
        .collect();
    if loose.len() < COMPACT_THRESHOLD {
        return Ok(0);
    }
    let chunks = gather(segments_dir, loose);
    for chunk in &chunks {
        let name = format!(
            "{}-{COMPACT_WRITER}.jsonl",
            encode(chunk.oldest, fresh_random())
        );
        write_private_atomic(&segments_dir.join(name), &chunk.bytes)?;
    }
    sync_directory(segments_dir)?;
    let merged = chunks
        .iter()
        .flat_map(|chunk| &chunk.sources)
        .filter(|source| fs::remove_file(segments_dir.join(source)).is_ok())
        .count();
    Ok(merged)
}

pub fn compact(workspace: &Path, now_millis: u64) -> usize {
    let Ok(_lock) = acquire(workspace) else {
        return 0;
    };
    merge_segments(&segments_dir(workspace), now_millis).unwrap_or(0)
}

pub fn rebuild(workspace: &Path) -> Result<Value, IndexError> {
    let _lock = acquire(workspace)?;
    ensure_workspace_key(workspace)?;
    let index = describe(&scan(&segments_dir(workspace))?);
    let mut bytes = serde_json::to_vec(&index).map_err(io::Error::other)?;
    bytes.push(b'\n');
    write_private_atomic(&workspace.join(INDEX), &bytes)?;
    Ok(index)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;
    use crate::event_store::layout::SECRET;
    use crate::event_store::record::{event, started};
    use crate::event_store::test_support::scratch;

    const A: &str = "01J2KBENCH0000000000000001";
    const B: &str = "01J2KBENCH0000000000000002";
    const DEAD: &str = "2147483646";

    fn seeded(label: &str) -> PathBuf {
        let workspace = scratch(label);
        let dir = segments_dir(&workspace);
        fs::create_dir_all(&dir).unwrap();
        let mut bytes = frame(&started(A, "codex", "prompt", "t", DEAD));
        bytes.extend(frame(&event(B, json!({"prompt": "hello"}))));
        fs::write(dir.join(format!("{A}-{DEAD}.jsonl")), bytes).unwrap();
        workspace
    }

    #[test]
    fn a_rebuild_writes_a_private_index_the_key_and_leaves_no_lock() {
        let workspace = seeded("indexer-rebuild");
        let index = rebuild(&workspace).unwrap();
        assert_eq!(index["records"], 2);
        assert_eq!(index["segments"][0], format!("{A}-{DEAD}.jsonl"));
        let on_disk: Value =
            serde_json::from_slice(&fs::read(workspace.join(INDEX)).unwrap()).unwrap();
        assert_eq!(on_disk, index);
        for name in [INDEX, SECRET] {
            let mode = fs::metadata(workspace.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "{name}");
        }
        assert!(!workspace.join(LOCK).exists());
    }

    #[test]
    fn two_rebuilds_of_the_same_segments_are_byte_identical() {
        let workspace = seeded("indexer-deterministic");
        rebuild(&workspace).unwrap();
        let first = fs::read(workspace.join(INDEX)).unwrap();
        rebuild(&workspace).unwrap();
        assert_eq!(first, fs::read(workspace.join(INDEX)).unwrap());
    }

    #[test]
    fn a_sweep_removes_only_dead_segments_past_retention() {
        let workspace = seeded("indexer-sweep");
        let dir = segments_dir(&workspace);
        let now = millis_of(A).unwrap() + 2 * retention::millis(retention::DEFAULT_DAYS);
        let fresh = crate::event_store::ulid::encode(now, 1);
        let kept = format!("{fresh}-{DEAD}.jsonl");
        fs::write(
            dir.join(&kept),
            frame(&started(&fresh, "codex", "prompt", "t", DEAD)),
        )
        .unwrap();
        assert_eq!(sweep(&dir, now, retention::DEFAULT_DAYS), 1);
        assert_eq!(list_segments(&dir).unwrap(), vec![kept]);
    }

    #[test]
    fn a_live_holder_blocks_the_indexer_and_is_never_stolen() {
        let workspace = seeded("indexer-held");
        fs::write(workspace.join(LOCK), format!("{}\n", std::process::id())).unwrap();
        match rebuild(&workspace) {
            Err(IndexError::Locked { holder }) => {
                assert_eq!(holder, Some(u64::from(std::process::id())))
            }
            other => panic!("expected a held lock, got {other:?}"),
        }
        assert!(workspace.join(LOCK).exists());
        assert!(!workspace.join(INDEX).exists());
    }

    #[test]
    fn a_dead_holder_is_stolen() {
        let workspace = seeded("indexer-stale");
        fs::write(workspace.join(LOCK), format!("{DEAD}\n")).unwrap();
        assert!(rebuild(&workspace).is_ok());
        assert!(!workspace.join(LOCK).exists());
    }

    #[test]
    fn a_lock_with_no_readable_holder_is_never_stolen() {
        let workspace = seeded("indexer-anonymous");
        fs::write(workspace.join(LOCK), "garbage").unwrap();
        assert!(matches!(
            rebuild(&workspace),
            Err(IndexError::Locked { holder: None })
        ));
    }
}
