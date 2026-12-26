use std::any::Any;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use napl_store::store_hash::canonical_json;
use serde_json::{json, Map, Value};

use crate::outcome::{integrity, io_error, Result};

#[derive(Debug, Clone, PartialEq)]
pub struct Credential {
    pub access: String,
    pub refresh: String,
    pub principal: Value,
}

pub trait CredentialStore {
    fn load(&self, server: &str) -> Result<Option<Credential>>;
    fn save(&self, server: &str, credential: &Credential) -> Result<()>;
    fn remove(&self, server: &str) -> Result<()>;
    fn servers(&self) -> Result<Vec<String>>;
    fn lock(&self) -> Result<Box<dyn Any>>;
}

pub struct FileStore {
    dir: PathBuf,
}

const FILE: &str = "credentials.json";
const LOCK_FILE: &str = "credentials.lock";

pub fn file_store(dir: PathBuf) -> FileStore {
    FileStore { dir }
}

fn private_dir(dir: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir).map_err(|error| io_error(dir, &error))
}

fn private_options() -> fs::OpenOptions {
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

impl FileStore {
    fn read(&self) -> Result<BTreeMap<String, Credential>> {
        let path = self.dir.join(FILE);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(BTreeMap::new())
            }
            Err(error) => return Err(io_error(&path, &error)),
        };
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|error| integrity(format!("{} is not JSON: {error}", path.display())))?;
        let entries = value["servers"].as_object().cloned().unwrap_or_default();
        Ok(entries
            .into_iter()
            .filter_map(|(server, entry)| {
                let access = entry["accessToken"].as_str()?.to_string();
                let refresh = entry["refreshToken"].as_str()?.to_string();
                let principal = entry["principal"].clone();
                Some((
                    server,
                    Credential {
                        access,
                        refresh,
                        principal,
                    },
                ))
            })
            .collect())
    }

    fn write(&self, entries: &BTreeMap<String, Credential>) -> Result<()> {
        private_dir(&self.dir)?;
        let servers: Map<String, Value> = entries
            .iter()
            .map(|(server, credential)| {
                let entry = json!({
                    "accessToken": credential.access,
                    "refreshToken": credential.refresh,
                    "principal": credential.principal,
                });
                (server.clone(), entry)
            })
            .collect();
        let bytes = canonical_json(&json!({"v": 1, "servers": servers}));
        let staging = self.dir.join(format!("{FILE}.{}.tmp", std::process::id()));
        let _ = fs::remove_file(&staging);
        let mut file = private_options()
            .write(true)
            .create_new(true)
            .open(&staging)
            .map_err(|error| io_error(&staging, &error))?;
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|error| io_error(&staging, &error))?;
        let target = self.dir.join(FILE);
        fs::rename(&staging, &target).map_err(|error| io_error(&target, &error))
    }
}

impl CredentialStore for FileStore {
    fn load(&self, server: &str) -> Result<Option<Credential>> {
        Ok(self.read()?.remove(server))
    }

    fn save(&self, server: &str, credential: &Credential) -> Result<()> {
        let mut entries = self.read()?;
        entries.insert(server.to_string(), credential.clone());
        self.write(&entries)
    }

    fn remove(&self, server: &str) -> Result<()> {
        let mut entries = self.read()?;
        if entries.remove(server).is_some() {
            self.write(&entries)?;
        }
        Ok(())
    }

    fn servers(&self) -> Result<Vec<String>> {
        Ok(self.read()?.into_keys().collect())
    }

    fn lock(&self) -> Result<Box<dyn Any>> {
        private_dir(&self.dir)?;
        let path = self.dir.join(LOCK_FILE);
        let file = private_options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|error| io_error(&path, &error))?;
        file.lock().map_err(|error| io_error(&path, &error))?;
        Ok(Box::new(file))
    }
}
