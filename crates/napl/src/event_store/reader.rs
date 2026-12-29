use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead as _};
use std::path::Path;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::clock;
use super::record::{id_of, kind_of, parse_line, LineFault};
use super::ulid::{is_valid, LENGTH};

pub const TORN_TAIL: &str = "torn-tail";
pub const CORRUPT_RECORD: &str = "corrupt-record";
pub const EMPTY_SEGMENT: &str = "empty-segment";
pub const HOOK_INCOMPLETE: &str = "hook-incomplete";
pub const UNREADABLE_SEGMENT: &str = "unreadable-segment";
const READ_ATTEMPTS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub id: String,
    pub segment: String,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gap {
    pub segment: String,
    pub reason: &'static str,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentSummary {
    pub name: String,
    pub records: usize,
    pub bytes: usize,
}

#[derive(Debug, Default)]
pub struct Scan {
    pub segments: Vec<SegmentSummary>,
    pub records: Vec<Record>,
    pub gaps: Vec<Gap>,
    pub vanished: bool,
}

pub fn segment_writer(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".jsonl")?;
    let head = stem.get(..LENGTH)?;
    let writer = stem.get(LENGTH..)?.strip_prefix('-')?;
    (is_valid(head) && !writer.is_empty()).then_some(writer)
}

#[cfg(unix)]
fn writer_alive(writer: &str) -> bool {
    let Ok(pid) = writer.parse::<i32>() else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn writer_alive(_writer: &str) -> bool {
    true
}

pub fn process_alive(pid: u64) -> bool {
    writer_alive(&pid.to_string())
}

fn split_lines(bytes: &[u8]) -> (Vec<&[u8]>, &[u8]) {
    let mut lines = Vec::new();
    let mut rest = bytes;
    loop {
        let mut after = rest;
        let taken = after.skip_until(b'\n').unwrap_or(0);
        let Some((b'\n', line)) = rest[..taken].split_last() else {
            return (lines, rest);
        };
        lines.push(line);
        rest = after;
    }
}

fn fault_text(fault: LineFault) -> &'static str {
    match fault {
        LineFault::NoChecksum => "no checksum",
        LineFault::BadChecksum => "checksum mismatch",
        LineFault::NotJson => "checksum matches but the body is not json",
    }
}

fn read_segment(
    dir: &Path,
    name: &str,
    writer: &str,
    skip: &dyn Fn(&[u8]) -> bool,
    scan: &mut Scan,
) {
    let bytes = match fs::read(dir.join(name)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            scan.vanished = true;
            return;
        }
        Err(error) => {
            scan.gaps.push(Gap {
                segment: name.to_string(),
                reason: UNREADABLE_SEGMENT,
                detail: error.to_string(),
            });
            return;
        }
    };
    let alive = writer_alive(writer);
    if bytes.is_empty() && !alive {
        scan.gaps.push(Gap {
            segment: name.to_string(),
            reason: EMPTY_SEGMENT,
            detail: "the writer died before its started record".to_string(),
        });
    }
    let (lines, tail) = split_lines(&bytes);
    let mut kept = 0;
    let mut started = false;
    let mut finished = false;
    for (number, line) in lines.iter().enumerate() {
        if skip(line) {
            continue;
        }
        match parse_line(line) {
            Ok(value) => match id_of(&value).filter(|id| is_valid(id)) {
                Some(id) => {
                    started |= kind_of(&value) == Some("started");
                    finished |= matches!(kind_of(&value), Some("event" | "gap"));
                    kept += 1;
                    scan.records.push(Record {
                        id: id.to_string(),
                        segment: name.to_string(),
                        value,
                    });
                }
                None => scan.gaps.push(Gap {
                    segment: name.to_string(),
                    reason: CORRUPT_RECORD,
                    detail: format!("line {}: no valid ulid id", number + 1),
                }),
            },
            Err(fault) => scan.gaps.push(Gap {
                segment: name.to_string(),
                reason: CORRUPT_RECORD,
                detail: format!("line {}: {}", number + 1, fault_text(fault)),
            }),
        }
    }
    if !tail.is_empty() {
        scan.gaps.push(Gap {
            segment: name.to_string(),
            reason: TORN_TAIL,
            detail: format!("{} bytes after the last newline", tail.len()),
        });
    }
    if started && !finished && !alive {
        scan.gaps.push(Gap {
            segment: name.to_string(),
            reason: HOOK_INCOMPLETE,
            detail: "a started record with no event after it".to_string(),
        });
    }
    scan.segments.push(SegmentSummary {
        name: name.to_string(),
        records: kept,
        bytes: bytes.len(),
    });
}

pub fn list_segments(segments_dir: &Path) -> io::Result<Vec<String>> {
    let mut names: Vec<String> = match fs::read_dir(segments_dir) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| segment_writer(name).is_some())
            .collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    names.sort();
    Ok(names)
}

fn marked(line: &[u8], skipped: &[&str]) -> bool {
    !skipped.is_empty()
        && std::str::from_utf8(line)
            .is_ok_and(|text| skipped.iter().any(|marker| text.contains(marker)))
}

fn merge_by_id(records: &mut Vec<Record>) {
    records.sort_by(|left, right| {
        left.id
            .cmp(&right.id)
            .then_with(|| left.segment.cmp(&right.segment))
    });
    records.dedup_by(|later, first| later.id == first.id && later.value == first.value);
}

pub fn scan_named(segments_dir: &Path, names: &[String]) -> Scan {
    let mut scanned = Scan::default();
    for name in names {
        if let Some(writer) = segment_writer(name) {
            read_segment(segments_dir, name, writer, &|_| false, &mut scanned);
        }
    }
    merge_by_id(&mut scanned.records);
    scanned
}

pub struct Bound {
    pub segments: usize,
    pub nanos: u128,
    pub always_bytes: usize,
}

pub fn scan_recent(
    segments_dir: &Path,
    bound: &Bound,
    skipped: &[&str],
) -> io::Result<(Scan, bool)> {
    let mut attempts = 1;
    loop {
        let names = list_segments(segments_dir)?;
        let until = clock::now_nanos().saturating_add(bound.nanos);
        let mut scanned = Scan::default();
        let mut unread = names.len();
        let mut bytes = 0;
        for name in names.iter().rev().take(bound.segments) {
            if let Some(writer) = segment_writer(name) {
                read_segment(
                    segments_dir,
                    name,
                    writer,
                    &|line| marked(line, skipped),
                    &mut scanned,
                );
            }
            unread -= 1;
            bytes += scanned.segments.last().map_or(0, |read| read.bytes);
            let spent = bytes >= bound.always_bytes && clock::now_nanos() >= until;
            if scanned.vanished || spent {
                break;
            }
        }
        if !scanned.vanished {
            merge_by_id(&mut scanned.records);
            return Ok((scanned, unread > 0));
        }
        if attempts >= READ_ATTEMPTS {
            return Ok((Scan::default(), true));
        }
        attempts += 1;
    }
}

pub fn scan_newest(segments_dir: &Path, newest: Option<usize>) -> io::Result<Scan> {
    let mut attempts = 1;
    loop {
        let names = list_segments(segments_dir)?;
        let skip = newest.map_or(0, |count| names.len().saturating_sub(count));
        let scanned = scan_named(segments_dir, &names[skip..]);
        if !scanned.vanished || attempts >= READ_ATTEMPTS {
            return Ok(scanned);
        }
        attempts += 1;
    }
}

pub fn scan_mentioning(segments_dir: &Path, ids: &[&str]) -> io::Result<Scan> {
    let mut scanned = Scan::default();
    for name in list_segments(segments_dir)? {
        if let Some(writer) = segment_writer(&name) {
            let unmentioned = |line: &[u8]| !marked(line, ids);
            read_segment(segments_dir, &name, writer, &unmentioned, &mut scanned);
        }
    }
    merge_by_id(&mut scanned.records);
    Ok(scanned)
}

pub fn scan(segments_dir: &Path) -> io::Result<Scan> {
    scan_newest(segments_dir, None)
}

pub fn order_digest(records: &[Record]) -> String {
    let mut hasher = Sha256::new();
    for record in records {
        hasher.update(record.id.as_bytes());
        hasher.update(b"\n");
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn latest_dispositions(records: &[Record]) -> BTreeMap<String, &Record> {
    let mut latest = BTreeMap::new();
    for record in records {
        if kind_of(&record.value) != Some("disposition") {
            continue;
        }
        if let Some(target) = record.value.get("event").and_then(Value::as_str) {
            latest.insert(target.to_string(), record);
        }
    }
    latest
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_store::record::{disposition, event, frame, gap, started};
    use crate::event_store::test_support::scratch;

    const A: &str = "01J2KBENCH0000000000000001";
    const B: &str = "01J2KBENCH0000000000000002";
    const C: &str = "01J2KBENCH0000000000000003";
    const D: &str = "01J2KBENCH0000000000000004";
    const DEAD: &str = "2147483646";

    fn put(dir: &Path, name: &str, bytes: &[u8]) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(name), bytes).unwrap();
    }

    fn reasons(scan: &Scan) -> Vec<&'static str> {
        scan.gaps.iter().map(|gap| gap.reason).collect()
    }

    #[test]
    fn segment_names_split_into_ulid_and_writer() {
        assert_eq!(
            segment_writer("01J2KBENCH0000000000000000-1.jsonl"),
            Some("1")
        );
        assert_eq!(segment_writer("01J2KBENCH0000000000000000-.jsonl"), None);
        assert_eq!(segment_writer("stub.log"), None);
        assert_eq!(
            segment_writer("01J2KBENCH0000000000000000-1.jsonl.tmp"),
            None
        );
        assert_eq!(segment_writer("é1J2KBENCH0000000000000000-1.jsonl"), None);
    }

    #[test]
    fn records_from_many_segments_merge_by_ulid() {
        let dir = scratch("reader-merge").join("segments");
        let mut first = frame(&started(A, "codex", "prompt", "t", "7"));
        first.extend(frame(&event(C, serde_json::json!({}))));
        let mut second = frame(&started(B, "codex", "prompt", "t", "8"));
        second.extend(frame(&event(D, serde_json::json!({}))));
        put(&dir, &format!("{A}-{DEAD}.jsonl"), &first);
        put(&dir, &format!("{B}-{DEAD}.jsonl"), &second);
        let scanned = scan(&dir).unwrap();
        let ids: Vec<&str> = scanned
            .records
            .iter()
            .map(|record| record.id.as_str())
            .collect();
        assert_eq!(ids, vec![A, B, C, D]);
        assert!(scanned.gaps.is_empty());
        assert_eq!(scanned.segments.len(), 2);
    }

    #[test]
    fn a_torn_last_record_is_skipped_and_reported() {
        let dir = scratch("reader-torn").join("segments");
        let mut bytes = frame(&started(A, "codex", "prompt", "t", "7"));
        bytes.extend(frame(&event(B, serde_json::json!({}))));
        let torn = frame(&event(C, serde_json::json!({"prompt": "cut here"})));
        bytes.extend(&torn[..torn.len() / 2]);
        put(&dir, &format!("{A}-{DEAD}.jsonl"), &bytes);
        let scanned = scan(&dir).unwrap();
        assert_eq!(scanned.records.len(), 2);
        assert_eq!(reasons(&scanned), vec![TORN_TAIL]);
    }

    #[test]
    fn a_corrupt_middle_record_is_skipped_and_the_rest_survive() {
        let dir = scratch("reader-corrupt").join("segments");
        let mut bytes = frame(&started(A, "codex", "prompt", "t", "7"));
        let mut bad = frame(&event(B, serde_json::json!({"prompt": "x"})));
        bad[10] ^= 0x04;
        bytes.extend(bad);
        bytes.extend(frame(&event(C, serde_json::json!({}))));
        put(&dir, &format!("{A}-{DEAD}.jsonl"), &bytes);
        let scanned = scan(&dir).unwrap();
        assert_eq!(scanned.records.len(), 2);
        assert_eq!(reasons(&scanned), vec![CORRUPT_RECORD]);
    }

    #[test]
    fn a_dead_writer_with_only_a_started_record_is_hook_incomplete() {
        let dir = scratch("reader-incomplete").join("segments");
        put(
            &dir,
            &format!("{A}-{DEAD}.jsonl"),
            &frame(&started(A, "codex", "prompt", "t", DEAD)),
        );
        put(&dir, &format!("{B}-{DEAD}.jsonl"), b"");
        let scanned = scan(&dir).unwrap();
        let mut found = reasons(&scanned);
        found.sort();
        assert_eq!(found, vec![EMPTY_SEGMENT, HOOK_INCOMPLETE]);
    }

    #[test]
    fn a_live_writer_is_never_reported_incomplete() {
        let dir = scratch("reader-live").join("segments");
        let me = std::process::id().to_string();
        put(
            &dir,
            &format!("{A}-{me}.jsonl"),
            &frame(&started(A, "codex", "prompt", "t", &me)),
        );
        put(&dir, &format!("{B}-{me}.jsonl"), b"");
        assert!(scan(&dir).unwrap().gaps.is_empty());
    }

    #[test]
    fn a_gap_record_counts_as_a_finished_hook() {
        let dir = scratch("reader-gap-finished").join("segments");
        let mut bytes = frame(&started(A, "codex", "prompt", "t", DEAD));
        bytes.extend(frame(&gap(B, "malformed-payload", "eof", "t")));
        put(&dir, &format!("{A}-{DEAD}.jsonl"), &bytes);
        assert!(scan(&dir).unwrap().gaps.is_empty());
    }

    #[test]
    fn a_named_scan_reads_only_the_named_segments() {
        let dir = scratch("reader-named").join("segments");
        put(
            &dir,
            &format!("{A}-{DEAD}.jsonl"),
            &frame(&started(A, "codex", "prompt", "t", DEAD)),
        );
        put(
            &dir,
            &format!("{B}-{DEAD}.jsonl"),
            &frame(&started(B, "codex", "prompt", "t", DEAD)),
        );
        put(&dir, "stub.log", b"ignored");
        let names = list_segments(&dir).unwrap();
        assert_eq!(
            names,
            vec![format!("{A}-{DEAD}.jsonl"), format!("{B}-{DEAD}.jsonl")]
        );
        let scanned = scan_named(&dir, &names[1..]);
        assert_eq!(scanned.records.len(), 1);
        assert_eq!(scanned.records[0].id, B);
    }

    #[test]
    fn a_bounded_scan_reads_the_newest_segments_and_says_what_it_left() {
        let dir = scratch("reader-recent").join("segments");
        for id in [A, B, C] {
            put(
                &dir,
                &format!("{id}-{DEAD}.jsonl"),
                &frame(&event(id, serde_json::json!({}))),
            );
        }
        let read = |segments: usize, nanos: u128, always_bytes: usize| {
            let bound = Bound {
                segments,
                nanos,
                always_bytes,
            };
            let (scanned, partial) = scan_recent(&dir, &bound, &[]).unwrap();
            let ids: Vec<String> = scanned.records.into_iter().map(|found| found.id).collect();
            (ids, partial)
        };
        let minute = 60_000_000_000;
        let each = frame(&event(A, serde_json::json!({}))).len();
        assert_eq!(
            read(2, minute, 0),
            (vec![B.to_string(), C.to_string()], true)
        );
        assert_eq!(read(3, 0, 0), (vec![C.to_string()], true));
        assert_eq!(
            read(3, 0, each + 1),
            (vec![B.to_string(), C.to_string()], true)
        );
        assert_eq!(
            read(3, minute, 0),
            (vec![A.to_string(), B.to_string(), C.to_string()], false)
        );
    }

    #[test]
    fn a_missing_segments_dir_is_an_empty_scan() {
        let scanned = scan(&scratch("reader-missing").join("none")).unwrap();
        assert!(scanned.records.is_empty() && scanned.gaps.is_empty());
    }

    #[test]
    fn the_latest_disposition_by_ulid_wins() {
        let dir = scratch("reader-dispositions").join("segments");
        let mut bytes = frame(&disposition(B, A, "pending", None, "t"));
        bytes.extend(frame(&disposition(D, A, "accepted", Some("p1"), "t")));
        bytes.extend(frame(&disposition(C, A, "rejected", None, "t")));
        put(&dir, &format!("{A}-{DEAD}.jsonl"), &bytes);
        let scanned = scan(&dir).unwrap();
        let latest = latest_dispositions(&scanned.records);
        assert_eq!(latest.len(), 1);
        assert_eq!(latest[A].value["disposition"], "accepted");
    }

    #[test]
    fn the_order_digest_depends_on_order_and_content() {
        let make = |id: &str| Record {
            id: id.to_string(),
            segment: "s".to_string(),
            value: Value::Null,
        };
        let forward = order_digest(&[make(A), make(B)]);
        assert_eq!(forward, order_digest(&[make(A), make(B)]));
        assert_ne!(forward, order_digest(&[make(B), make(A)]));
        assert_ne!(forward, order_digest(&[make(A)]));
    }

    #[test]
    fn this_process_reads_as_alive_and_an_absent_pid_as_dead() {
        assert!(process_alive(u64::from(std::process::id())));
        assert!(!process_alive(2_147_483_646));
        assert!(!process_alive(0));
    }
}
