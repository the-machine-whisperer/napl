use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::layout::{
    create_private_file, ensure_workspace_key, segments_dir, write_private_atomic, INDEX, LOCK,
};
use super::reader::{order_digest, process_alive, scan, Scan};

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
    use crate::event_store::record::{event, frame, started};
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
