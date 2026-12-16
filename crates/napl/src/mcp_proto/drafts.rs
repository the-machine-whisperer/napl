use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::tools::DRAFT_DIR;
use crate::amend_proto::Refusal;
use crate::canon::canonical_bytes;

fn draft_root(workspace: &Path) -> PathBuf {
    workspace.join(DRAFT_DIR)
}

fn proposals_dir(workspace: &Path) -> PathBuf {
    draft_root(workspace).join("proposals")
}

fn io_refusal(path: &Path, err: &std::io::Error) -> Refusal {
    Refusal::new(
        "io-error",
        "drafts",
        format!("the local draft area at {} is not writable: {err}", path.display()),
    )
}

pub fn write_proposal(workspace: &Path, id: &str, proposal: &Value) -> Result<(), Refusal> {
    let dir = proposals_dir(workspace);
    std::fs::create_dir_all(&dir).map_err(|err| io_refusal(&dir, &err))?;
    let target = dir.join(format!("{id}.json"));
    let staging = dir.join(format!("{id}.json.tmp"));
    std::fs::write(&staging, canonical_bytes(proposal)).map_err(|err| io_refusal(&staging, &err))?;
    std::fs::rename(&staging, &target).map_err(|err| io_refusal(&target, &err))
}

pub fn append_disposition(workspace: &Path, record: &Value) -> Result<(), Refusal> {
    let dir = draft_root(workspace);
    std::fs::create_dir_all(&dir).map_err(|err| io_refusal(&dir, &err))?;
    let log = dir.join("dispositions.jsonl");
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .and_then(|mut file| file.write_all(&canonical_bytes(record)))
        .map_err(|err| io_refusal(&log, &err))
}

pub fn proposal_exists(workspace: &Path, id: &str) -> bool {
    proposals_dir(workspace).join(format!("{id}.json")).is_file()
}

pub fn list_proposals(workspace: &Path) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(proposals_dir(workspace)) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .collect();
    paths.sort();
    paths
        .iter()
        .filter_map(|path| std::fs::read(path).ok())
        .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
        .collect()
}
