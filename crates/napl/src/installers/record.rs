use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::canon::canonical_bytes;
use crate::disk;
use crate::error::{error, OutcomeCode, Result};

pub const MANIFEST_FILE: &str = ".napl/install.json";

const MANIFEST_VERSION: u64 = 1;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Json,
    Toml,
    Block,
    Lines,
    Owned,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Json => "json",
            Kind::Toml => "toml",
            Kind::Block => "block",
            Kind::Lines => "lines",
            Kind::Owned => "owned",
        }
    }

    fn parse(name: &str) -> Option<Kind> {
        [
            Kind::Json,
            Kind::Toml,
            Kind::Block,
            Kind::Lines,
            Kind::Owned,
        ]
        .into_iter()
        .find(|kind| kind.name() == name)
    }
}

pub type Keyed = (Vec<String>, String);

pub type Added = (Vec<String>, String, Value);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Record {
    pub kind: Kind,
    pub created: bool,
    pub hash: Option<String>,
    pub text: Vec<String>,
    pub containers: Vec<Vec<String>>,
    pub emptied: Vec<Keyed>,
    pub members: Vec<Added>,
    pub hooks: Vec<Keyed>,
}

impl Record {
    pub fn of(kind: Kind) -> Record {
        Record {
            kind,
            ..Record::default()
        }
    }

    pub fn holds_nothing(&self) -> bool {
        !self.created
            && self.text.is_empty()
            && self.containers.is_empty()
            && self.members.is_empty()
            && self.hooks.is_empty()
    }

    fn to_json(&self) -> Value {
        let keyed = |pairs: &[Keyed]| {
            pairs
                .iter()
                .map(|(path, value)| json!([path, value]))
                .collect::<Vec<Value>>()
        };
        json!({
            "kind": self.kind.name(),
            "created": self.created,
            "hash": self.hash,
            "text": self.text,
            "containers": self.containers,
            "emptied": keyed(&self.emptied),
            "members": self.members,
            "hooks": keyed(&self.hooks),
        })
    }

    fn from_json(value: &Value) -> Option<Record> {
        let strings = |value: &Value| -> Option<Vec<String>> {
            value
                .as_array()?
                .iter()
                .map(|item| item.as_str().map(str::to_string))
                .collect()
        };
        let list = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        let keyed = |key: &str| -> Option<Vec<Keyed>> {
            list(key)
                .iter()
                .map(|pair| Some((strings(pair.get(0)?)?, pair.get(1)?.as_str()?.to_string())))
                .collect()
        };
        let added = list("members")
            .iter()
            .map(|entry| {
                Some((
                    strings(entry.get(0)?)?,
                    entry.get(1)?.as_str()?.to_string(),
                    entry.get(2)?.clone(),
                ))
            })
            .collect::<Option<Vec<Added>>>()?;
        Some(Record {
            kind: Kind::parse(value.get("kind")?.as_str()?)?,
            created: value.get("created")?.as_bool()?,
            hash: value
                .get("hash")
                .and_then(Value::as_str)
                .map(str::to_string),
            text: strings(value.get("text")?)?,
            containers: list("containers")
                .iter()
                .map(strings)
                .collect::<Option<Vec<_>>>()?,
            emptied: keyed("emptied")?,
            members: added,
            hooks: keyed("hooks")?,
        })
    }
}

pub type Files = BTreeMap<String, Record>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    pub harnesses: BTreeMap<String, Files>,
    pub shared: Files,
    pub dirs: BTreeSet<String>,
    pub workspace_created: bool,
}

impl Manifest {
    pub fn is_empty(&self) -> bool {
        self.harnesses.is_empty() && self.shared.is_empty()
    }

    fn to_json(&self) -> Value {
        let files = |files: &Files| {
            Value::Object(
                files
                    .iter()
                    .map(|(path, record)| (path.clone(), record.to_json()))
                    .collect::<Map<String, Value>>(),
            )
        };
        json!({
            "v": MANIFEST_VERSION,
            "harnesses": self.harnesses.iter().map(|(name, held)| (name.clone(), files(held))).collect::<Map<String, Value>>(),
            "shared": files(&self.shared),
            "dirs": self.dirs,
            "workspaceCreated": self.workspace_created,
        })
    }

    fn from_json(value: &Value) -> Option<Manifest> {
        if value.get("v").and_then(Value::as_u64) != Some(MANIFEST_VERSION) {
            return None;
        }
        let files = |value: &Value| -> Option<Files> {
            value
                .as_object()?
                .iter()
                .map(|(path, record)| Some((path.clone(), Record::from_json(record)?)))
                .collect()
        };
        Some(Manifest {
            harnesses: value
                .get("harnesses")?
                .as_object()?
                .iter()
                .map(|(name, held)| Some((name.clone(), files(held)?)))
                .collect::<Option<BTreeMap<_, _>>>()?,
            shared: files(value.get("shared")?)?,
            dirs: value
                .get("dirs")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            workspace_created: value.get("workspaceCreated")?.as_bool()?,
        })
    }
}

pub fn load(root: &Path) -> Result<Manifest> {
    let path = root.join(MANIFEST_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Manifest::default())
        }
        Err(cause) => return Err(disk::io(&path, &cause)),
    };
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|value| Manifest::from_json(&value))
        .ok_or_else(|| {
            error(
                OutcomeCode::IoError,
                format!(
                    "{MANIFEST_FILE} is not an install record this napl can read; restore it from git, then run the command again"
                ),
            )
        })
}

pub fn save(root: &Path, manifest: &Manifest) -> Result<()> {
    let path = root.join(MANIFEST_FILE);
    if manifest.is_empty() {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(cause) => Err(disk::io(&path, &cause)),
        };
    }
    let bytes = canonical_bytes(&manifest.to_json());
    if std::fs::read(&path).is_ok_and(|current| current == bytes) {
        return Ok(());
    }
    super::files::write(&path, &bytes)
}
