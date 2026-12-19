use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use napl_store::hash::content_hash;
use serde_json::{json, Value};

use crate::canon::canonical_bytes;
use crate::error::{error, OutcomeCode, Result};

pub const DECISION_DIR: &str = ".napl/proto-review/decisions";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subject {
    pub kind: &'static str,
    pub id: String,
}

pub fn decision_json(subject: &Subject, outcome: &str, principal: &str, surface: &str) -> Value {
    json!({
        "v": 1,
        "subject": {"kind": subject.kind, "id": subject.id},
        "outcome": outcome,
        "principal": principal,
        "surface": surface,
    })
}

fn decisions_dir(workspace: &Path) -> PathBuf {
    workspace.join(DECISION_DIR)
}

fn io_error(path: &Path, err: &std::io::Error) -> crate::error::CompilerError {
    error(OutcomeCode::IoError, format!("{} is not writable: {err}", path.display()))
}

pub fn write_decision(workspace: &Path, decision: &Value) -> Result<String> {
    let dir = decisions_dir(workspace);
    std::fs::create_dir_all(&dir).map_err(|err| io_error(&dir, &err))?;
    let bytes = canonical_bytes(decision);
    let id = format!("d-{}", &content_hash(&String::from_utf8_lossy(&bytes))[..16]);
    let target = dir.join(format!("{id}.json"));
    let staging = dir.join(format!("{id}.json.tmp"));
    std::fs::write(&staging, &bytes).map_err(|err| io_error(&staging, &err))?;
    std::fs::rename(&staging, &target).map_err(|err| io_error(&target, &err))?;
    Ok(id)
}

pub fn list_decisions(workspace: &Path) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(decisions_dir(workspace)) else {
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

fn concerns(decision: &Value, kind: &str, id: &str) -> bool {
    decision["subject"]["kind"].as_str() == Some(kind) && decision["subject"]["id"].as_str() == Some(id)
}

pub fn approved_principals(decisions: &[Value], kind: &str, id: &str) -> BTreeSet<String> {
    decisions
        .iter()
        .filter(|decision| concerns(decision, kind, id))
        .filter(|decision| decision["outcome"].as_str() == Some("approved"))
        .filter(|decision| decision["surface"].as_str() != Some("auto-policy"))
        .filter_map(|decision| decision["principal"].as_str().map(str::to_string))
        .collect()
}

pub fn is_decided(decisions: &[Value], kind: &str, id: &str) -> bool {
    decisions.iter().any(|decision| concerns(decision, kind, id))
}
