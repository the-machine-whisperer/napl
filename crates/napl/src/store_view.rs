//! The read seam between the pure compiler and whatever holds the objects.
//!
//! Everything above this trait is a pure function of the bytes it is handed.
//! The binary implements it over `napl-store`'s on-disk object store; a test
//! implements it over a map. Neither implementation may write, so no derivation
//! in this crate can mutate anything by accident.

use std::collections::{BTreeMap, BTreeSet};

use napl_store::store_hash::{verify_object, ObjectKind, HASH_FORMAT_VERSION};
use napl_store::store_tree::{validate_tree, EntryKind, Tree};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::canon::is_object_name;
use crate::error::{error, OutcomeCode, Result};

/// A read-only view over content-addressed objects plus the head pointer.
pub trait ObjectSource {
    /// The full envelope bytes of an object, or `None` when it is absent.
    fn envelope(&self, name: &str) -> Result<Option<Vec<u8>>>;

    /// An object whose bytes verify, or `None` when it is absent.
    fn verified(&self, name: &str) -> Result<Option<Verified>> {
        self.envelope(name)?
            .map(|bytes| verify_envelope(name, &bytes))
            .transpose()
    }

    /// The current head snapshot name, or `None` for an empty store.
    fn head(&self) -> Result<Option<String>>;

    /// Every object name the store holds, sorted; used by `gc` and `fsck`.
    fn names(&self) -> Result<Vec<String>>;

    /// The notes attached to transitions. They are roots of every sweep and
    /// repack, because a note is provenance a person wrote and no HEAD move
    /// makes it garbage.
    fn note_indexes(&self) -> Result<Vec<NoteIndex>> {
        Ok(Vec::new())
    }

    /// Every object a commit marker names. They are roots too: until recovery
    /// has dropped the marker it may still have to install them.
    fn marker_roots(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// The hosted head the last `napl-sync` run saw. Its closure was fetched
    /// ahead of the branch being merged, so it is a root until it is.
    fn remote_roots(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
}

/// An object whose bytes verified: its kind, its payload, and the value of a
/// JSON payload where checking it has parsed it already.
#[derive(Debug, Clone, PartialEq)]
pub struct Verified {
    pub kind: ObjectKind,
    pub payload: Vec<u8>,
    pub value: Option<Value>,
}

/// The notes attached to one transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteIndex {
    /// The transition the index is keyed by.
    pub transition: String,
    /// The note blobs the index names.
    pub notes: BTreeSet<String>,
}

/// Every object name a note index's bytes carry.
///
/// Read token by token rather than parsed, so an index a merge left conflict
/// markers in still names every note on both sides instead of naming none.
pub fn note_names(bytes: &[u8]) -> BTreeSet<String> {
    String::from_utf8_lossy(bytes)
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| is_object_name(token))
        .map(str::to_string)
        .collect()
}

/// True when the object is present and its bytes verify.
pub fn has_object(source: &dyn ObjectSource, name: &str) -> bool {
    is_object_name(name) && matches!(source.envelope(name), Ok(Some(_)))
}

/// Read an object's verified kind and payload.
pub fn get_object(source: &dyn ObjectSource, name: &str) -> Result<(ObjectKind, Vec<u8>)> {
    let object = read_verified(source, name)?;
    Ok((object.kind, object.payload))
}

fn read_verified(source: &dyn ObjectSource, name: &str) -> Result<Verified> {
    if !is_object_name(name) {
        return Err(error(
            OutcomeCode::StoreIntegrity,
            format!("{name:?} is not an object name"),
        ));
    }
    source.verified(name)?.ok_or_else(|| {
        error(
            OutcomeCode::StoreIntegrity,
            format!("object {name} is missing"),
        )
    })
}

/// Hold an object's envelope bytes to the name they were read under.
pub fn verify_envelope(name: &str, bytes: &[u8]) -> Result<Verified> {
    if let Some(object) = passes(name, bytes) {
        return Ok(object);
    }
    let verified = verify_object(name, bytes).map_err(|e| {
        error(
            OutcomeCode::StoreIntegrity,
            format!("object {name} failed verification: {e}"),
        )
    })?;
    Ok(Verified {
        kind: verified.kind,
        payload: verified.payload,
        value: None,
    })
}

/// The checks of `verify_object` for an envelope that passes them all, without
/// formatting each byte of the digest and copying each key to compare. It says
/// nothing of one that does not: `verify_object` judges that one.
fn passes(name: &str, bytes: &[u8]) -> Option<Verified> {
    let newline = bytes.iter().position(|byte| *byte == b'\n')?;
    let header = std::str::from_utf8(&bytes[..newline]).ok()?;
    let payload = &bytes[newline + 1..];
    let mut fields = header.split(' ');
    let magic = fields.next()?;
    let kind = ObjectKind::from_wire(fields.next()?)?;
    let version = fields.next()?.strip_prefix('v')?;
    let declared = fields.next()?;
    let framed = fields.next().is_none()
        && magic == "napl-store"
        && version == HASH_FORMAT_VERSION.to_string()
        && declared == payload.len().to_string();
    if !framed || hex_sha256(bytes) != name {
        return None;
    }
    let mut value = None;
    if !matches!(kind, ObjectKind::Blob | ObjectKind::LineMap) {
        let parsed: Value = serde_json::from_slice(payload).ok()?;
        let mut canonical = Vec::with_capacity(payload.len());
        write_canonical(&parsed, &mut canonical)?;
        canonical.push(b'\n');
        if canonical != payload {
            return None;
        }
        value = Some(parsed);
    }
    Some(Verified {
        kind,
        payload: payload.to_vec(),
        value,
    })
}

fn write_canonical(value: &Value, out: &mut Vec<u8>) -> Option<()> {
    match value {
        Value::Object(map) => {
            let mut members: Vec<(&String, &Value)> = map.iter().collect();
            members.sort_unstable_by(|a, b| a.0.cmp(b.0));
            out.push(b'{');
            for (index, (key, member)) in members.into_iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                serde_json::to_writer(&mut *out, key).ok()?;
                out.push(b':');
                write_canonical(member, out)?;
            }
            out.push(b'}');
        }
        Value::Array(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_canonical(item, out)?;
            }
            out.push(b']');
        }
        scalar => serde_json::to_writer(&mut *out, scalar).ok()?,
    }
    Some(())
}

/// The lowercase hex SHA-256 of `bytes`, the spelling of every object name.
pub(crate) fn hex_sha256(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push(char::from(DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    hex
}

/// Read an object of an expected kind and parse its payload as JSON.
pub fn get_json(source: &dyn ObjectSource, name: &str, expected: ObjectKind) -> Result<Value> {
    let object = read_verified(source, name)?;
    let kind = object.kind;
    if kind != expected {
        return Err(error(
            OutcomeCode::StoreIntegrity,
            format!(
                "object {name} is a {} but a {} was expected",
                kind.as_wire(),
                expected.as_wire()
            ),
        ));
    }
    if let Some(value) = object.value {
        return Ok(value);
    }
    serde_json::from_slice(&object.payload).map_err(|e| {
        error(
            OutcomeCode::StoreIntegrity,
            format!("object {name} is not JSON: {e}"),
        )
    })
}

/// Read one tree object.
pub fn get_tree(source: &dyn ObjectSource, name: &str) -> Result<Tree> {
    let value = get_json(source, name, ObjectKind::Tree)?;
    validate_tree(value).map_err(|e| {
        error(
            OutcomeCode::StoreIntegrity,
            format!("tree {name} is malformed: {e}"),
        )
    })
}

/// Load a tree and every subtree it reaches, keyed by object name, in the shape
/// `napl-store`'s differ expects.
pub fn load_tree_objects(
    source: &dyn ObjectSource,
    root: &str,
    out: &mut BTreeMap<String, Tree>,
) -> Result<()> {
    if out.contains_key(root) {
        return Ok(());
    }
    let tree = get_tree(source, root)?;
    out.insert(root.to_string(), tree.clone());
    for entry in &tree.entries {
        if entry.kind == EntryKind::Dir {
            load_tree_objects(source, &entry.hash, out)?;
        }
    }
    Ok(())
}

/// Flatten a tree into `path -> (blob, mode)`.
pub fn flatten_tree(
    source: &dyn ObjectSource,
    root: &str,
) -> Result<BTreeMap<String, (String, u32)>> {
    let mut out = BTreeMap::new();
    flatten_into(source, root, "", &mut out)?;
    Ok(out)
}

fn flatten_into(
    source: &dyn ObjectSource,
    name: &str,
    prefix: &str,
    out: &mut BTreeMap<String, (String, u32)>,
) -> Result<()> {
    let tree = get_tree(source, name)?;
    for entry in &tree.entries {
        let path = if prefix.is_empty() {
            entry.name.clone()
        } else {
            format!("{prefix}/{}", entry.name)
        };
        match entry.kind {
            EntryKind::File => {
                out.insert(path, (entry.hash.clone(), entry.mode));
            }
            EntryKind::Dir => flatten_into(source, &entry.hash, &path, out)?,
        }
    }
    Ok(())
}

/// Read a blob's payload bytes.
pub fn get_blob(source: &dyn ObjectSource, name: &str) -> Result<Vec<u8>> {
    let (kind, payload) = get_object(source, name)?;
    if kind != ObjectKind::Blob {
        return Err(error(
            OutcomeCode::StoreIntegrity,
            format!(
                "object {name} is a {} but a blob was expected",
                kind.as_wire()
            ),
        ));
    }
    Ok(payload)
}
