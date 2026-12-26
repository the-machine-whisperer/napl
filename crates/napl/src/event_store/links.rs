use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::layout;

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

pub fn lookup(_workspace: &Path, _ids: &[String]) -> io::Result<EventLookup> {
    Ok(EventLookup::NoStore)
}

pub fn dispose(
    _workspace: &Path,
    _ids: &[String],
    _outcome: &str,
    _proposal: Option<&str>,
    _reason: Option<&str>,
) -> io::Result<()> {
    Ok(())
}

pub fn undispositioned(_workspace: &Path) -> io::Result<Vec<PromptEvent>> {
    Ok(Vec::new())
}

pub fn capture_gaps(_workspace: &Path) -> io::Result<Vec<Value>> {
    Ok(Vec::new())
}

pub fn record_gap(_workspace: &Path, _reason: &str, _detail: &str) -> io::Result<()> {
    Ok(())
}

pub fn workspace_secret(workspace: &Path) -> io::Result<[u8; 32]> {
    let dir = data_dir(workspace)?;
    layout::make_dirs(&dir)?;
    layout::ensure_workspace_key(&dir)?;
    let bytes = std::fs::read(dir.join(layout::SECRET))?;
    bytes.try_into().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "the workspace key is not 32 bytes",
        )
    })
}

pub fn data_dir(workspace: &Path) -> io::Result<PathBuf> {
    let home = layout::data_home(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "neither XDG_DATA_HOME nor HOME names an absolute data home",
            )
        })?;
    let root = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    Ok(layout::workspace_dir(&home, &layout::workspace_id(&root)))
}
