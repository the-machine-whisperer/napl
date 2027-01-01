use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

use serde_json::Value;

use super::layout::{create_private_file, make_dirs};
use super::record::frame;
use super::ulid::Generator;

const CREATE_ATTEMPTS: usize = 16;

pub struct Segment {
    file: File,
    name: String,
    ids: Generator,
}

pub fn create(segments_dir: &Path, writer: &str) -> io::Result<Segment> {
    make_dirs(segments_dir)?;
    let mut ids = Generator::new();
    let mut refused = io::Error::new(io::ErrorKind::AlreadyExists, "no free segment name");
    for _ in 0..CREATE_ATTEMPTS {
        let name = format!("{}-{writer}.jsonl", ids.next_id());
        match create_private_file(&segments_dir.join(&name)) {
            Ok(file) => {
                sync_directory(segments_dir)?;
                return Ok(Segment { file, name, ids });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => refused = error,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                make_dirs(segments_dir)?;
                refused = error;
            }
            Err(error) => return Err(error),
        }
    }
    Err(refused)
}

#[cfg(unix)]
pub(super) fn sync_directory(dir: &Path) -> io::Result<()> {
    match File::open(dir)?.sync_all() {
        Err(error) if error.kind() != io::ErrorKind::InvalidInput => Err(error),
        _ => Ok(()),
    }
}

#[cfg(not(unix))]
pub(super) fn sync_directory(_dir: &Path) -> io::Result<()> {
    Ok(())
}

impl Segment {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn next_id(&mut self) -> String {
        self.ids.next_id()
    }

    pub fn append(&mut self, record: &Value) -> io::Result<()> {
        self.file.write_all(&frame(record))?;
        self.file.sync_data()
    }

    pub fn append_all(&mut self, records: &[Value]) -> io::Result<()> {
        let lines: Vec<u8> = records.iter().flat_map(frame).collect();
        self.file.write_all(&lines)?;
        self.file.sync_data()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;
    use crate::event_store::record::{id_of, parse_line};
    use crate::event_store::test_support::scratch;
    use crate::event_store::ulid::is_valid;

    #[test]
    fn a_segment_is_named_by_ulid_and_writer_and_is_private() {
        let root = scratch("writer-name");
        let dir = root.join("segments");
        let segment = create(&dir, "4242").unwrap();
        let name = segment.name().to_string();
        assert!(name.ends_with("-4242.jsonl"));
        assert!(is_valid(&name[..26]));
        let mode = fs::metadata(dir.join(&name)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn appended_records_are_framed_lines_in_id_order() {
        let root = scratch("writer-append");
        let dir = root.join("segments");
        let mut segment = create(&dir, "1").unwrap();
        let first = segment.next_id();
        segment
            .append(&serde_json::json!({"v": 1, "kind": "started", "id": first}))
            .unwrap();
        let second = segment.next_id();
        segment
            .append(&serde_json::json!({"v": 1, "kind": "event", "id": second}))
            .unwrap();
        let text = fs::read(dir.join(segment.name())).unwrap();
        let lines: Vec<&[u8]> = text
            .strip_suffix(b"\n")
            .unwrap()
            .split(|byte| *byte == b'\n')
            .collect();
        assert_eq!(lines.len(), 2);
        let ids: Vec<String> = lines
            .iter()
            .map(|line| id_of(&parse_line(line).unwrap()).unwrap().to_string())
            .collect();
        assert!(ids[0] < ids[1]);
        assert!(segment.name().as_bytes()[..26] < *ids[0].as_bytes());
    }

    #[test]
    fn creating_a_segment_syncs_the_directory_that_names_it() {
        let root = scratch("writer-dirsync");
        let dir = root.join("segments");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o300)).unwrap();
        let unsyncable = File::open(&dir).is_err();
        let created = create(&dir, "9");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(created.is_err(), unsyncable);
    }

    #[test]
    fn two_segments_in_one_process_never_share_a_name() {
        let root = scratch("writer-distinct");
        let dir = root.join("segments");
        let first = create(&dir, "7").unwrap();
        let second = create(&dir, "7").unwrap();
        assert_ne!(first.name(), second.name());
    }
}
