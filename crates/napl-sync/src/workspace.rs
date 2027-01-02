use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use napl_store::store_hash::canonical_json;
use serde_json::{json, Value};

use crate::config::normalize_server;
use crate::objects::is_hash;
use crate::outcome::{integrity, io_error, prerequisite, Result};

pub const REMOTE_FILE: &str = "remote.json";
pub const SYNC_STATE_FILE: &str = "sync-state.json";
pub const SYNC_NOTICE_FILE: &str = "sync-notice.json";
const OWN_DECISIONS: &str = "decisions";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    pub root: PathBuf,
    pub data: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub server: String,
    pub project: String,
}

pub fn find_workspace(cwd: &Path, explicit: Option<&str>) -> Result<Workspace> {
    let found = match explicit {
        Some(given) => Some(cwd.join(given)).filter(|dir| dir.join(".napl").is_dir()),
        None => cwd
            .ancestors()
            .find(|dir| dir.join(".napl").is_dir())
            .map(Path::to_path_buf),
    };
    found
        .map(|root| Workspace { root, data: None })
        .ok_or_else(|| {
            let at = explicit.map_or_else(|| cwd.to_path_buf(), |given| cwd.join(given));
            prerequisite(
                "workspace",
                format!("no .napl directory at {}", at.display()),
            )
        })
}

pub fn valid_project(project: &str) -> bool {
    !project.is_empty()
        && project.len() <= 128
        && project != "."
        && project != ".."
        && project
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn valid_branch(branch: &str) -> bool {
    !branch.is_empty()
        && branch.len() <= 200
        && !branch.contains("..")
        && !branch.ends_with('/')
        && branch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
}

fn git_dir(from: &Path) -> Result<PathBuf> {
    for dir in from.ancestors() {
        let dot = dir.join(".git");
        if dot.is_dir() {
            return Ok(dot);
        }
        if dot.is_file() {
            let text = fs::read_to_string(&dot).map_err(|error| io_error(&dot, &error))?;
            let target = text.trim().strip_prefix("gitdir:").ok_or_else(|| {
                prerequisite("git", format!("{} is not a gitdir file", dot.display()))
            })?;
            return Ok(dir.join(target.trim()));
        }
    }
    Err(prerequisite(
        "git",
        "the workspace is not inside a git checkout",
    ))
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let staging = path.with_file_name(format!("{name}.{}.tmp", std::process::id()));
    fs::File::create(&staging)
        .and_then(|mut file| file.write_all(bytes).and_then(|()| file.sync_all()))
        .and_then(|()| fs::rename(&staging, path))
        .map_err(|error| io_error(path, &error))
}

impl Workspace {
    pub fn napl(&self) -> PathBuf {
        self.root.join(".napl")
    }

    pub fn store(&self) -> PathBuf {
        self.napl().join("store")
    }

    pub fn branch(&self) -> Result<String> {
        let path = git_dir(&self.root)?.join("HEAD");
        let text = fs::read_to_string(&path).map_err(|error| io_error(&path, &error))?;
        let branch = text
            .trim()
            .strip_prefix("ref: refs/heads/")
            .ok_or_else(|| {
                prerequisite("branch", "HEAD is detached; check out a branch to sync")
            })?;
        if !valid_branch(branch) {
            return Err(prerequisite(
                "branch-name",
                format!("the hosted service cannot name the branch `{branch}`"),
            ));
        }
        Ok(branch.to_string())
    }

    pub fn link(&self) -> Result<Link> {
        let path = self.napl().join(REMOTE_FILE);
        let bytes = fs::read(&path).map_err(|_| {
            prerequisite(
                "link",
                "the workspace is not linked; run napl-sync link --project <id>",
            )
        })?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|error| integrity(format!("{} is not JSON: {error}", path.display())))?;
        if value["v"] != 1 {
            return Err(integrity(format!("{} is not version 1", path.display())));
        }
        let (Some(server), Some(project)) = (value["server"].as_str(), value["project"].as_str())
        else {
            return Err(integrity(format!(
                "{} names no server and project",
                path.display()
            )));
        };
        if !valid_project(project) {
            return Err(integrity(format!(
                "{} names an invalid project",
                path.display()
            )));
        }
        Ok(Link {
            server: normalize_server(server)?,
            project: project.to_string(),
        })
    }

    pub fn write_link(&self, link: &Link) -> Result<()> {
        let body = json!({"v": 1, "server": link.server, "project": link.project});
        write_atomic(&self.napl().join(REMOTE_FILE), &canonical_json(&body))?;
        self.ignore_local_state()
    }

    pub fn keep_notice(&self, notice: &Value) -> Result<()> {
        self.ignore(SYNC_NOTICE_FILE)?;
        write_atomic(&self.napl().join(SYNC_NOTICE_FILE), &canonical_json(notice))
    }

    pub fn drop_notice(&self) -> Result<()> {
        let path = self.napl().join(SYNC_NOTICE_FILE);
        match fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(io_error(&path, &error))
            }
            _ => Ok(()),
        }
    }

    fn ignore_local_state(&self) -> Result<()> {
        self.ignore(SYNC_STATE_FILE)
    }

    fn ignore(&self, file: &str) -> Result<()> {
        let path = self.napl().join(".gitignore");
        let current = fs::read_to_string(&path).unwrap_or_default();
        if current.lines().any(|line| line.trim() == file) {
            return Ok(());
        }
        let separator = if current.is_empty() || current.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        write_atomic(&path, format!("{current}{separator}{file}\n").as_bytes())
    }

    fn sync_state(&self) -> Value {
        fs::read(self.napl().join(SYNC_STATE_FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Value::Null)
    }

    pub fn attested(&self) -> BTreeMap<String, BTreeSet<String>> {
        serde_json::from_value(self.sync_state()["attested"].clone()).unwrap_or_default()
    }

    pub fn write_attested(&self, remote: &str, decisions: BTreeSet<String>) -> Result<()> {
        self.ignore_local_state()?;
        let mut body = self.sync_state();
        if !body.is_object() {
            body = json!({"v": 1});
        }
        body["attested"] = json!(BTreeMap::from([(remote, decisions)]));
        write_atomic(&self.napl().join(SYNC_STATE_FILE), &canonical_json(&body))
    }

    pub fn verified(&self) -> BTreeMap<String, BTreeSet<String>> {
        serde_json::from_value(self.sync_state()["verified"].clone()).unwrap_or_default()
    }

    pub fn write_verified(&self, remote: &str, names: BTreeSet<String>) -> Result<()> {
        self.ignore_local_state()?;
        let mut body = self.sync_state();
        if !body.is_object() {
            body = json!({"v": 1});
        }
        let mut verified = self.verified();
        verified.insert(remote.to_string(), names);
        body["verified"] = json!(verified);
        write_atomic(&self.napl().join(SYNC_STATE_FILE), &canonical_json(&body))
    }

    pub fn own_decisions(&self) -> BTreeSet<String> {
        let Some(entries) = self
            .data
            .as_ref()
            .and_then(|data| fs::read_dir(data.join(OWN_DECISIONS)).ok())
        else {
            return BTreeSet::new();
        };
        entries
            .flatten()
            .filter_map(|entry| {
                let name = entry
                    .file_name()
                    .to_str()?
                    .strip_suffix(".json")?
                    .to_string();
                is_hash(&name).then_some(name)
            })
            .collect()
    }

    pub fn write_sync_state(
        &self,
        branch: &str,
        local: Option<&str>,
        remote: Option<&str>,
        relation: &str,
    ) -> Result<()> {
        self.ignore_local_state()?;
        let mut body = json!({"v": 1, "branch": branch, "local": local, "remote": remote, "relation": relation});
        let attested = self.attested();
        if !attested.is_empty() {
            body["attested"] = json!(attested);
        }
        let verified = self.verified();
        if !verified.is_empty() {
            body["verified"] = json!(verified);
        }
        write_atomic(&self.napl().join(SYNC_STATE_FILE), &canonical_json(&body))
    }
}
