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

#[derive(Debug, Clone, PartialEq)]
pub struct SignIn {
    pub id: String,
    pub principal: Value,
    pub projects: Option<Vec<String>>,
}

impl SignIn {
    pub fn reaches(&self, project: &str) -> bool {
        self.projects
            .iter()
            .flatten()
            .any(|reached| reached == project)
    }
}

pub trait CredentialStore {
    fn sign_ins(&self, server: &str) -> Result<Vec<SignIn>>;
    fn load(&self, server: &str, id: &str) -> Result<Option<Credential>>;
    fn save(&self, server: &str, id: &str, credential: &Credential) -> Result<()>;
    fn remember(
        &self,
        server: &str,
        id: &str,
        principal: &Value,
        projects: &[String],
    ) -> Result<()>;
    fn remove(&self, server: &str, id: &str) -> Result<()>;
    fn servers(&self) -> Result<Vec<String>>;
    fn lock(&self) -> Result<Box<dyn Any>>;

    fn stored_in(&self, _server: &str, _id: &str) -> Result<&'static str> {
        Ok("file")
    }

    fn probe(&self, _server: &str) -> Result<()> {
        Ok(())
    }
}

#[derive(Clone)]
enum Held {
    Here(Credential),
    InKeychain(String),
}

#[derive(Clone)]
struct Entry {
    sign_in: SignIn,
    held: Held,
}

type Entries = BTreeMap<String, Vec<Entry>>;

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
    options.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

fn entry_in(value: &Value) -> Option<Entry> {
    let held = match value["keychain"].as_str() {
        Some(keychain) => Held::InKeychain(keychain.to_string()),
        None => Held::Here(credential(value)?),
    };
    let projects = value["projects"].as_array().map(|listed| {
        listed
            .iter()
            .filter_map(|project| project.as_str().map(str::to_string))
            .collect()
    });
    Some(Entry {
        sign_in: SignIn {
            id: value["id"].as_str().unwrap_or_default().to_string(),
            principal: value["principal"].clone(),
            projects,
        },
        held,
    })
}

fn written(entry: &Entry) -> Value {
    let mut value = match &entry.held {
        Held::Here(credential) => entry_of(credential),
        Held::InKeychain(keychain) => {
            json!({"keychain": keychain, "principal": entry.sign_in.principal})
        }
    };
    value["id"] = json!(entry.sign_in.id);
    if let Some(projects) = &entry.sign_in.projects {
        value["projects"] = json!(projects);
    }
    value
}

impl FileStore {
    fn read(&self) -> Result<Entries> {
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
        let servers = value["servers"].as_object().cloned().unwrap_or_default();
        Ok(servers
            .into_iter()
            .filter_map(|(server, held)| {
                let entries: Vec<Entry> = match held {
                    Value::Array(listed) => listed.iter().filter_map(entry_in).collect(),
                    single => entry_in(&single).into_iter().collect(),
                };
                (!entries.is_empty()).then_some((server, entries))
            })
            .collect())
    }

    fn entry(&self, server: &str, id: &str) -> Result<Option<Entry>> {
        Ok(self
            .read()?
            .remove(server)
            .into_iter()
            .flatten()
            .find(|entry| entry.sign_in.id == id))
    }

    fn put(&self, server: &str, id: &str, held: Held, principal: &Value) -> Result<()> {
        let mut servers = self.read()?;
        let entries = servers.entry(server.to_string()).or_default();
        match entries.iter_mut().find(|entry| entry.sign_in.id == id) {
            Some(entry) => {
                entry.held = held;
                entry.sign_in.principal = principal.clone();
            }
            None => entries.push(Entry {
                sign_in: SignIn {
                    id: id.to_string(),
                    principal: principal.clone(),
                    projects: None,
                },
                held,
            }),
        }
        self.write(&servers)
    }

    fn write(&self, servers: &Entries) -> Result<()> {
        private_dir(&self.dir)?;
        let servers: Map<String, Value> = servers
            .iter()
            .filter(|(_, entries)| !entries.is_empty())
            .map(|(server, entries)| {
                (
                    server.clone(),
                    Value::Array(entries.iter().map(written).collect()),
                )
            })
            .collect();
        let bytes = canonical_json(&json!({"v": 2, "servers": servers}));
        let staging = self.dir.join(format!("{FILE}.{}.tmp", std::process::id()));
        let _ = fs::remove_file(&staging);
        let mut file = private_options()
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
    fn sign_ins(&self, server: &str) -> Result<Vec<SignIn>> {
        Ok(self
            .read()?
            .remove(server)
            .into_iter()
            .flatten()
            .map(|entry| entry.sign_in)
            .collect())
    }

    fn load(&self, server: &str, id: &str) -> Result<Option<Credential>> {
        match self.entry(server, id)?.map(|entry| entry.held) {
            Some(Held::Here(credential)) => Ok(Some(credential)),
            Some(Held::InKeychain(keychain)) => Err(unauthenticated(format!(
                "the login for {server} is in the keychain, which this run does not use because NAPL_SYNC_CREDENTIALS is `file` or no keychain answers here; let it answer, or run napl-sync login --server {server}"
            ))
            .with("keychain", json!(keychain))),
            None => Ok(None),
        }
    }

    fn save(&self, server: &str, id: &str, credential: &Credential) -> Result<()> {
        self.put(
            server,
            id,
            Held::Here(credential.clone()),
            &credential.principal,
        )
    }

    fn remember(
        &self,
        server: &str,
        id: &str,
        principal: &Value,
        projects: &[String],
    ) -> Result<()> {
        let mut servers = self.read()?;
        let Some(entry) = servers
            .get_mut(server)
            .and_then(|entries| entries.iter_mut().find(|entry| entry.sign_in.id == id))
        else {
            return Ok(());
        };
        let principal = match principal {
            Value::Null => entry.sign_in.principal.clone(),
            given => given.clone(),
        };
        if entry.sign_in.principal == principal
            && entry.sign_in.projects.as_deref() == Some(projects)
        {
            return Ok(());
        }
        entry.sign_in.principal = principal;
        entry.sign_in.projects = Some(projects.to_vec());
        self.write(&servers)
    }

    fn remove(&self, server: &str, id: &str) -> Result<()> {
        let mut servers = self.read()?;
        let Some(entries) = servers.get_mut(server) else {
            return Ok(());
        };
        let held = entries.len();
        entries.retain(|entry| entry.sign_in.id != id);
        if entries.len() == held {
            return Ok(());
        }
        self.write(&servers)
    }

    fn servers(&self) -> Result<Vec<String>> {
        Ok(self.read()?.into_keys().collect())
    }

    fn lock(&self) -> Result<Box<dyn Any>> {
        private_dir(&self.dir)?;
        let path = self.dir.join(LOCK_FILE);
        let file = private_options()
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|error| io_error(&path, &error))?;
        file.lock().map_err(|error| io_error(&path, &error))?;
        Ok(Box::new(file))
    }
}

fn account(server: &str, id: &str) -> String {
    if id.is_empty() {
        server.to_string()
    } else {
        format!("{server}#{id}")
    }
}

impl KeychainStore {
    fn holds(&self, server: &str, id: &str) -> Result<Option<String>> {
        Ok(match self.file.entry(server, id)?.map(|entry| entry.held) {
            Some(Held::InKeychain(keychain)) => Some(keychain),
            _ => None,
        })
    }

    fn holds_any(&self, server: &str) -> Result<Option<String>> {
        Ok(self
            .file
            .read()?
            .remove(server)
            .into_iter()
            .flatten()
            .find_map(|entry| match entry.held {
                Held::InKeychain(keychain) => Some(keychain),
                Held::Here(_) => None,
            }))
    }
}

impl CredentialStore for KeychainStore {
    fn sign_ins(&self, server: &str) -> Result<Vec<SignIn>> {
        self.file.sign_ins(server)
    }

    fn load(&self, server: &str, id: &str) -> Result<Option<Credential>> {
        let held = match self.file.entry(server, id)?.map(|entry| entry.held) {
            Some(Held::Here(credential)) => return Ok(Some(credential)),
            Some(Held::InKeychain(keychain)) => keychain,
            None => return Ok(None),
        };
        let Some(keychain) = &self.keychain else {
            return Err(unanswered(server, &held));
        };
        keychain
            .read(&account(server, id))?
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

    fn save(&self, server: &str, id: &str, credential: &Credential) -> Result<()> {
        let held = self.holds(server, id)?;
        let Some(keychain) = &self.keychain else {
            return match held {
                Some(name) => Err(unanswered(server, &name)),
                None => self.file.save(server, id, credential),
            };
        };
        match keychain.write(&account(server, id), &sealed(credential)) {
            Ok(()) => {
                let name = keychain.kind.name().to_string();
                self.file
                    .put(server, id, Held::InKeychain(name), &credential.principal)
            }
            Err(failure) if held.is_some() => Err(failure),
            Err(_) => self.file.save(server, id, credential),
        }
    }

    fn remember(
        &self,
        server: &str,
        id: &str,
        principal: &Value,
        projects: &[String],
    ) -> Result<()> {
        self.file.remember(server, id, principal, projects)
    }

    fn remove(&self, server: &str, id: &str) -> Result<()> {
        let held = self.holds(server, id)?;
        match &self.keychain {
            Some(keychain) => match keychain.delete(&account(server, id)) {
                Err(failure) if held.is_some() => Err(failure),
                _ => self.file.remove(server, id),
            },
            None => match held {
                Some(name) => Err(unanswered(server, &name)),
                None => self.file.remove(server, id),
            },
        }
    }

    fn servers(&self) -> Result<Vec<String>> {
        self.file.servers()
    }

    fn lock(&self) -> Result<Box<dyn Any>> {
        self.file.lock()
    }

    fn stored_in(&self, server: &str, id: &str) -> Result<&'static str> {
        Ok(match self.holds(server, id)? {
            Some(_) => "keychain",
            None => "file",
        })
    }

    fn probe(&self, server: &str) -> Result<()> {
        let _guard = self.file.lock()?;
        let Some(held) = self.holds_any(server)? else {
            return Ok(());
        };
        match &self.keychain {
            Some(keychain) => keychain.probe(server),
            None => Err(unanswered(server, &held)),
        }
    }
}
