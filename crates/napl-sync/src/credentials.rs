use std::any::Any;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use napl_store::store_hash::canonical_json;
use serde_json::{json, Map, Value};

use crate::keychain::Keychain;
use crate::outcome::{integrity, io_error, unauthenticated, Failure, Result, EXIT_IO};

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

    fn stored_in(&self, _server: &str) -> Result<&'static str> {
        Ok("file")
    }

    fn probe(&self, _server: &str) -> Result<()> {
        Ok(())
    }
}

enum Entry {
    Here(Credential),
    InKeychain(String),
}

pub struct FileStore {
    dir: PathBuf,
}

const FILE: &str = "credentials.json";
const LOCK_FILE: &str = "credentials.lock";

pub fn file_store(dir: PathBuf) -> FileStore {
    FileStore { dir }
}

pub struct KeychainStore {
    file: FileStore,
    keychain: Option<Keychain>,
}

pub fn keychain_store(file: FileStore, keychain: Option<Keychain>) -> KeychainStore {
    KeychainStore { file, keychain }
}

fn unanswered(server: &str, keychain: &str) -> Failure {
    Failure::new(
        "keychain-error",
        EXIT_IO,
        format!(
            "the login for {server} is in the keychain and no keychain answers here; let it answer, or set NAPL_SYNC_CREDENTIALS=file and log in again"
        ),
    )
    .with("keychain", json!(keychain))
}

fn credential(entry: &Value) -> Option<Credential> {
    Some(Credential {
        access: entry["accessToken"].as_str()?.to_string(),
        refresh: entry["refreshToken"].as_str()?.to_string(),
        principal: entry["principal"].clone(),
    })
}

fn entry_of(credential: &Credential) -> Value {
    json!({
        "accessToken": credential.access,
        "refreshToken": credential.refresh,
        "principal": credential.principal,
    })
}

fn sealed(credential: &Credential) -> String {
    canonical_json(&entry_of(credential))
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn opened(secret: &str) -> Option<Credential> {
    let bytes: Option<Vec<u8>> = secret
        .as_bytes()
        .chunks(2)
        .map(|pair| {
            let digits = std::str::from_utf8(pair).ok()?;
            u8::from_str_radix(digits, 16).ok()
        })
        .collect();
    credential(&serde_json::from_slice(&bytes?).ok()?)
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
    fn read(&self) -> Result<BTreeMap<String, Entry>> {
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
                let held = match entry["keychain"].as_str() {
                    Some(keychain) => Entry::InKeychain(keychain.to_string()),
                    None => Entry::Here(credential(&entry)?),
                };
                Some((server, held))
            })
            .collect())
    }

    fn put(&self, server: &str, entry: Entry) -> Result<()> {
        let mut entries = self.read()?;
        entries.insert(server.to_string(), entry);
        self.write(&entries)
    }

    fn write(&self, entries: &BTreeMap<String, Entry>) -> Result<()> {
        private_dir(&self.dir)?;
        let servers: Map<String, Value> = entries
            .iter()
            .map(|(server, held)| {
                let entry = match held {
                    Entry::Here(credential) => entry_of(credential),
                    Entry::InKeychain(keychain) => json!({"keychain": keychain}),
                };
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
        match self.read()?.remove(server) {
            Some(Entry::Here(credential)) => Ok(Some(credential)),
            Some(Entry::InKeychain(keychain)) => Err(unauthenticated(format!(
                "the login for {server} is in the keychain, which this run does not use because NAPL_SYNC_CREDENTIALS is `file` or no keychain answers here; let it answer, or run napl-sync login --server {server}"
            ))
            .with("keychain", json!(keychain))),
            None => Ok(None),
        }
    }

    fn save(&self, server: &str, credential: &Credential) -> Result<()> {
        self.put(server, Entry::Here(credential.clone()))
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

impl KeychainStore {
    fn holds(&self, server: &str) -> Result<Option<String>> {
        Ok(match self.file.read()?.remove(server) {
            Some(Entry::InKeychain(keychain)) => Some(keychain),
            _ => None,
        })
    }
}

impl CredentialStore for KeychainStore {
    fn load(&self, server: &str) -> Result<Option<Credential>> {
        let held = match self.file.read()?.remove(server) {
            Some(Entry::Here(credential)) => return Ok(Some(credential)),
            Some(Entry::InKeychain(keychain)) => keychain,
            None => return Ok(None),
        };
        let Some(keychain) = &self.keychain else {
            return Err(unanswered(server, &held));
        };
        keychain
            .read(server)?
            .as_deref()
            .and_then(opened)
            .map(Some)
            .ok_or_else(|| {
                unauthenticated(format!(
                    "the keychain gave no token for {server}: it is locked or the item is gone; run napl-sync login --server {server}"
                ))
                .with("keychain", json!(keychain.kind.name()))
                .with("keychainItem", json!("absent"))
            })
    }

    fn save(&self, server: &str, credential: &Credential) -> Result<()> {
        let held = self.holds(server)?;
        let Some(keychain) = &self.keychain else {
            return match held {
                Some(name) => Err(unanswered(server, &name)),
                None => self.file.save(server, credential),
            };
        };
        match keychain.write(server, &sealed(credential)) {
            Ok(()) => {
                let name = keychain.kind.name().to_string();
                self.file.put(server, Entry::InKeychain(name))
            }
            Err(failure) if held.is_some() => Err(failure),
            Err(_) => self.file.save(server, credential),
        }
    }

    fn remove(&self, server: &str) -> Result<()> {
        let held = self.holds(server)?;
        match &self.keychain {
            Some(keychain) => match keychain.delete(server) {
                Err(failure) if held.is_some() => Err(failure),
                _ => self.file.remove(server),
            },
            None => match held {
                Some(name) => Err(unanswered(server, &name)),
                None => self.file.remove(server),
            },
        }
    }

    fn servers(&self) -> Result<Vec<String>> {
        self.file.servers()
    }

    fn lock(&self) -> Result<Box<dyn Any>> {
        self.file.lock()
    }

    fn stored_in(&self, server: &str) -> Result<&'static str> {
        Ok(match self.holds(server)? {
            Some(_) => "keychain",
            None => "file",
        })
    }

    fn probe(&self, server: &str) -> Result<()> {
        let _guard = self.file.lock()?;
        let Some(held) = self.holds(server)? else {
            return Ok(());
        };
        match &self.keychain {
            Some(keychain) => keychain.probe(server),
            None => Err(unanswered(server, &held)),
        }
    }
}
