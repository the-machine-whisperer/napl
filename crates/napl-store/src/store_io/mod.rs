//! Store I/O: the on-disk object store, publication, HEAD, markers, and recovery.
//!
//! The shell of the NAPL content-addressed store: the layer that turns the pure
//! object model and the pure transaction decision core into real bytes on a real
//! filesystem. It does the syscalls; it never decides policy the decision core
//! owns.

use crate::{store_hash, store_objects, store_tree, store_txn_core};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::store_reduce::ObjectProvider;
use crate::store_txn_core::{
    AcquireDecision, AcquireObservation, AttemptOutcome, InstallStep, Liveness, LockState,
    PathClass, ReleaseDecision, StealDecision,
};

#[cfg(feature = "proto-packs")]
mod packs;
#[cfg(test)]
mod tests;

#[cfg(feature = "proto-packs")]
pub use packs::{pack_loose, pack_object_counts, plan_pack_loose, rewrite_packs};

const OBJECTS_DIR: &str = "objects";
const PACK_DIR: &str = "pack";
const PACK_MAGIC: &str = "napl-store pack v1";
const PACK_SUFFIX: &str = ".naplpack";
const PACK_INDEX_SUFFIX: &str = ".idx";
const OBJECT_MAGIC: &str = "napl-store";
const MARKERS_DIR: &str = "markers";
const ATTEMPTS_DIR: &str = "attempts";
const LOCKS_DIR: &str = "locks";
const TMP_DIR: &str = "tmp";
const HEAD_FILE: &str = "HEAD";
const INSTALLED_FILE: &str = "INSTALLED";
const HEAD_LOCK: &str = "HEAD";
const INSTALL_LOCK: &str = "install";
const JANITOR_LOCK: &str = "janitor";
const STOLEN_SUFFIX: &str = ".stolen";
const OBJECT_STAGE: &str = "object";
const PACK_STAGE: &str = "naplpack";
const MARKER_STAGE: &str = "marker";
const RECORD_STAGE: &str = "record";
const STAGE_KINDS: [&str; 4] = [OBJECT_STAGE, PACK_STAGE, MARKER_STAGE, RECORD_STAGE];

/// Why a store I/O operation failed.
#[derive(Debug)]
pub enum StoreIoError {
    /// An underlying filesystem error, carrying a human-readable context string.
    Io(String),
    /// An already-present object whose bytes fail to verify against the expected
    /// name, carrying the offending object name. Publication never degrades a
    /// mismatch into a silent replacement.
    Integrity(String),
    /// A compare-and-set whose expected prior HEAD does not match the current
    /// HEAD. The HEAD is left unchanged.
    HeadConflict {
        /// The prior HEAD the caller demanded.
        expected: Option<String>,
        /// The HEAD actually found.
        found: Option<String>,
    },
    /// A marker file whose bytes fail to parse into the decision core's type,
    /// carrying the marker's key. Recovery never silently drops a marker it
    /// cannot parse.
    Corrupt(String),
}

impl std::fmt::Display for StoreIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreIoError::Io(context) => write!(f, "store filesystem error: {context}"),
            StoreIoError::Integrity(name) => {
                write!(f, "store object failed its integrity check: {name}")
            }
            StoreIoError::HeadConflict { expected, found } => write!(
                f,
                "head compare-and-set conflict: expected {}, found {}",
                expected.as_deref().unwrap_or("none"),
                found.as_deref().unwrap_or("none")
            ),
            StoreIoError::Corrupt(key) => write!(f, "corrupt store marker: {key}"),
        }
    }
}

/// A held lock: the store root, the lock's name, and the owner token that
/// releases it.
#[derive(Debug)]
pub struct LockGuard {
    root: PathBuf,
    name: String,
    token: String,
}

/// One attempt marker the store holds, paired with the facts the commit layer
/// above this shell decides its disposition on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfacedAttempt {
    /// The token the marker is keyed by, the stem of `attempts/<owner token>.json`.
    pub owner_token: String,
    /// The parsed marker record, read back through the core's canonical type.
    pub marker: store_txn_core::AttemptMarker,
    /// The owner-liveness verdict, `false` only for a `Dead` verdict or an absent
    /// owner lock.
    pub owner_live: bool,
}

/// A disk-backed implementation of the reducer's read trait over one store root.
pub struct DiskProvider {
    root: PathBuf,
}

impl DiskProvider {
    /// Record a store root without performing any I/O.
    pub fn open(root: &Path) -> DiskProvider {
        DiskProvider {
            root: root.to_path_buf(),
        }
    }
}

impl ObjectProvider for DiskProvider {
    fn object_bytes(&self, hash: &str) -> Option<Vec<u8>> {
        read_object(&self.root, hash).ok().flatten()
    }

    fn head_snapshot_hash(&self) -> Option<String> {
        read_line_file(&self.root.join(HEAD_FILE)).ok().flatten()
    }
}

/// An object's envelope bytes, loose first and packed second.
///
/// The loose file always wins, so a reader racing a repack sees the object in
/// one place or the other and never in neither. Packs are consulted in
/// lexicographic pack-name order and the first index naming the hash answers.
/// The bytes come back exactly as they sit on disk, never re-framed and never
/// verified here.
#[cfg(not(feature = "proto-packs"))]
pub fn read_object(root: &Path, hash: &str) -> Result<Option<Vec<u8>>, StoreIoError> {
    if let Some(bytes) = read_optional(&object_path(root, hash))? {
        return Ok(Some(bytes));
    }
    for pack in pack_names(root)? {
        let index = load_pack_index(root, &pack)?;
        let Some(slice) = index.get(hash) else {
            continue;
        };
        return Ok(Some(read_slice(&pack_path(root, &pack), slice)?));
    }
    Ok(None)
}

/// An object's envelope bytes, loose first and packed second.
///
/// The loose file always wins. A packed object is found through the cached
/// object-to-pack lookup, which a miss refreshes from the pack directory.
#[cfg(feature = "proto-packs")]
pub fn read_object(root: &Path, hash: &str) -> Result<Option<Vec<u8>>, StoreIoError> {
    if let Some(bytes) = read_optional(&object_path(root, hash))? {
        return Ok(Some(bytes));
    }
    packs::read_packed(root, hash)
}

/// Where one member's envelope sits inside a pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackSlice {
    /// The byte offset of the envelope's first byte from the start of the pack.
    pub offset: u64,
    /// The envelope's length in bytes.
    pub length: u64,
}

/// A pack's members mapped to their slices, the pure derivation of its bytes.
pub type PackIndex = BTreeMap<String, PackSlice>;

/// What a repack wrote and what it removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepackOutcome {
    /// The name of the pack written, absent when there was nothing to pack.
    pub pack: Option<String>,
    /// How many objects the pack holds.
    pub objects_packed: usize,
    /// How many files the repack removed: the loose objects it packed and every
    /// older pack and index beside it.
    pub files_removed: usize,
}

/// Frame a member set into pack bytes and the index they derive.
///
/// The bytes are the header line `napl-store pack v1 <count>` followed by every
/// member's envelope bytes concatenated in ascending object-name order, nothing
/// between them, no compression and no timestamps.
pub fn build_pack(members: &BTreeMap<String, Vec<u8>>) -> (Vec<u8>, PackIndex) {
    let mut bytes = format!("{PACK_MAGIC} {}\n", members.len()).into_bytes();
    let mut index: PackIndex = BTreeMap::new();
    for (name, envelope) in members {
        index.insert(
            name.clone(),
            PackSlice {
                offset: bytes.len() as u64,
                length: envelope.len() as u64,
            },
        );
        bytes.extend_from_slice(envelope);
    }
    (bytes, index)
}

/// A pack's name: the hex SHA-256 of the pack file's own bytes, so a pack is
/// self-addressing exactly as an object is.
pub fn pack_name(bytes: &[u8]) -> String {
    hex_digest(bytes)
}

/// The canonical JSON bytes of a pack index: every member name mapped to its
/// `[offset, length]`, keys sorted.
pub fn pack_index_bytes(index: &PackIndex) -> Vec<u8> {
    let mut map = serde_json::Map::new();
    for (name, slice) in index {
        map.insert(
            name.clone(),
            serde_json::json!([slice.offset, slice.length]),
        );
    }
    store_hash::canonical_json(&serde_json::Value::Object(map))
}

/// Read an index back from its canonical bytes, or `None` when they do not
/// carry the shape an index has.
pub fn parse_pack_index(bytes: &[u8]) -> Option<PackIndex> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let map = value.as_object()?;
    let mut index: PackIndex = BTreeMap::new();
    for (name, entry) in map {
        let pair = entry.as_array()?;
        if pair.len() != 2 {
            return None;
        }
        index.insert(
            name.clone(),
            PackSlice {
                offset: pair[0].as_u64()?,
                length: pair[1].as_u64()?,
            },
        );
    }
    Some(index)
}

/// Derive a pack's index from the pack's own bytes.
///
/// The index is a pure derivation of the pack, so a missing or corrupt index is
/// repaired by rereading the pack and is never a data loss.
pub fn pack_index_of(pack: &[u8]) -> Result<PackIndex, StoreIoError> {
    let malformed = || StoreIoError::Integrity("pack".to_string());
    let newline = pack.iter().position(|byte| *byte == b'\n').ok_or_else(malformed)?;
    let header = std::str::from_utf8(&pack[..newline]).map_err(|_| malformed())?;
    let count = header
        .strip_prefix(PACK_MAGIC)
        .and_then(|rest| rest.strip_prefix(' '))
        .and_then(|digits| digits.parse::<usize>().ok())
        .ok_or_else(malformed)?;

    let mut index: PackIndex = BTreeMap::new();
    let mut cursor = newline + 1;
    while cursor < pack.len() {
        let start = cursor;
        let rest = &pack[cursor..];
        let break_at = rest.iter().position(|byte| *byte == b'\n').ok_or_else(malformed)?;
        let line = std::str::from_utf8(&rest[..break_at]).map_err(|_| malformed())?;
        let fields: Vec<&str> = line.split(' ').collect();
        if fields.len() != 4 || fields[0] != OBJECT_MAGIC {
            return Err(malformed());
        }
        let payload_len: usize = fields[3].parse().map_err(|_| malformed())?;
        let end = start + break_at + 1 + payload_len;
        if end > pack.len() {
            return Err(malformed());
        }
        index.insert(
            hex_digest(&pack[start..end]),
            PackSlice {
                offset: start as u64,
                length: (end - start) as u64,
            },
        );
        cursor = end;
    }
    if index.len() != count {
        return Err(malformed());
    }
    Ok(index)
}

/// Every pack the store holds, in lexicographic pack-name order.
pub fn pack_names(root: &Path) -> Result<Vec<String>, StoreIoError> {
    let dir = root.join(OBJECTS_DIR).join(PACK_DIR);
    let mut names: Vec<String> = entry_keys(&dir, PACK_SUFFIX)?
        .into_iter()
        .filter_map(|key| key.strip_prefix("pack-").map(str::to_string))
        .collect();
    names.sort();
    Ok(names)
}

/// One pack's index, read from its `.idx` file and regenerated from the pack
/// whenever that file is absent or unparseable.
pub fn load_pack_index(root: &Path, pack: &str) -> Result<PackIndex, StoreIoError> {
    if let Some(stored) = read_optional(&pack_index_path(root, pack))? {
        if let Some(index) = parse_pack_index(&stored) {
            return Ok(index);
        }
    }
    let bytes = read_optional(&pack_path(root, pack))?
        .ok_or_else(|| StoreIoError::Integrity(format!("pack-{pack}")))?;
    pack_index_of(&bytes)
}

/// Every object name the store's packs hold.
#[cfg(feature = "proto-packs")]
pub fn packed_object_names(root: &Path) -> Result<BTreeSet<String>, StoreIoError> {
    packs::packed_names(root)
}

/// Every object name the store's packs hold.
#[cfg(not(feature = "proto-packs"))]
pub fn packed_object_names(root: &Path) -> Result<BTreeSet<String>, StoreIoError> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    for pack in pack_names(root)? {
        names.extend(load_pack_index(root, &pack)?.into_keys());
    }
    Ok(names)
}

/// Every loose object the store holds, in ascending name order.
pub fn loose_object_names(root: &Path) -> Result<BTreeSet<String>, StoreIoError> {
    let objects = root.join(OBJECTS_DIR);
    let shards = match fs::read_dir(&objects) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeSet::new())
        }
        Err(error) => return Err(io(&objects, error)),
    };
    let mut names: BTreeSet<String> = BTreeSet::new();
    for shard in shards {
        let shard = shard.map_err(|error| io(&objects, error))?;
        let prefix = shard.file_name().to_string_lossy().into_owned();
        if prefix.len() != 2 {
            continue;
        }
        let dir = shard.path();
        for entry in fs::read_dir(&dir).map_err(|error| io(&dir, error))? {
            let entry = entry.map_err(|error| io(&dir, error))?;
            names.insert(format!("{prefix}{}", entry.file_name().to_string_lossy()));
        }
    }
    Ok(names)
}

/// How many loose object files the store holds.
pub fn loose_object_count(root: &Path) -> Result<usize, StoreIoError> {
    Ok(loose_object_names(root)?.len())
}

/// The pack a repack over `reachable` would write, without touching the store.
#[cfg(not(feature = "proto-packs"))]
pub fn plan_repack(
    root: &Path,
    reachable: &BTreeSet<String>,
) -> Result<RepackOutcome, StoreIoError> {
    let loose = loose_object_names(root)?;
    let older = pack_names(root)?;
    let members = collect_members(root, reachable)?;
    if members.is_empty() {
        return Ok(RepackOutcome {
            pack: None,
            objects_packed: 0,
            files_removed: 0,
        });
    }
    let (bytes, _) = build_pack(&members);
    Ok(RepackOutcome {
        pack: Some(pack_name(&bytes)),
        objects_packed: members.len(),
        files_removed: loose.len() + older.len() * 2,
    })
}

/// Pack the reachable closure into one pack.
///
/// The closure is the caller's: this operation holds no policy about what is
/// reachable. It writes one new pack and its index through the same
/// tmp-then-no-replace protocol publication uses, and only after both are
/// durable does it delete the loose files it enumerated and every older pack.
/// The ordering makes the race benign: an object is readable loose or packed at
/// every instant, and a crash between the link and the cleanup leaves
/// duplicates rather than absence.
#[cfg(not(feature = "proto-packs"))]
pub fn repack(
    root: &Path,
    reachable: &BTreeSet<String>,
    owner_token: &str,
) -> Result<RepackOutcome, StoreIoError> {
    let loose = loose_object_names(root)?;
    let older = pack_names(root)?;
    let members = collect_members(root, reachable)?;
    if members.is_empty() {
        return Ok(RepackOutcome {
            pack: None,
            objects_packed: 0,
            files_removed: 0,
        });
    }
    let (bytes, index) = build_pack(&members);
    let name = pack_name(&bytes);

    let staged = stage(root, owner_token, PACK_STAGE, &bytes)?;

    let pack_dir = root.join(OBJECTS_DIR).join(PACK_DIR);
    create_dir_durable(&pack_dir)?;
    let target = pack_path(root, &name);
    match fs::hard_link(&staged, &target) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(io(&target, error)),
    }
    remove_file(&staged)?;
    atomic_write(&pack_index_path(root, &name), &pack_index_bytes(&index))?;
    sync_dir(&pack_dir)?;

    let mut removed = 0usize;
    for object in &loose {
        remove_file(&object_path(root, object))?;
        removed += 1;
    }
    prune_fanout(root)?;
    for pack in older.iter().filter(|pack| *pack != &name) {
        remove_file(&pack_path(root, pack))?;
        remove_file(&pack_index_path(root, pack))?;
        removed += 2;
    }
    sync_dir(&pack_dir)?;
    Ok(RepackOutcome {
        pack: Some(name),
        objects_packed: members.len(),
        files_removed: removed,
    })
}

/// The incremental pack a repack over `reachable` would write, without
/// touching the store.
#[cfg(feature = "proto-packs")]
pub fn plan_repack(
    root: &Path,
    reachable: &BTreeSet<String>,
) -> Result<RepackOutcome, StoreIoError> {
    packs::plan_pack_loose(root, reachable)
}

/// Fold the reachable loose objects into one new incremental pack and delete
/// every loose file, leaving every existing pack byte-identical at its path.
#[cfg(feature = "proto-packs")]
pub fn repack(
    root: &Path,
    reachable: &BTreeSet<String>,
    owner_token: &str,
) -> Result<RepackOutcome, StoreIoError> {
    packs::pack_loose(root, reachable, owner_token)
}

/// One thing wrong with a pack.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum PackFinding {
    /// The pack's bytes do not hash to the name it is filed under.
    NameMismatch {
        /// The pack as named on disk.
        pack: String,
    },
    /// The stored index is absent or disagrees with the pack it describes.
    IndexDisagrees {
        /// The pack whose index is wrong.
        pack: String,
        /// What disagrees, in a human-readable phrase.
        detail: String,
    },
    /// A member's sliced bytes fail to verify against its object name.
    MemberCorrupt {
        /// The pack holding the member.
        pack: String,
        /// The member's object name.
        object: String,
    },
}

/// Verify every pack's own name against its bytes, every index against its
/// pack, and every member's sliced bytes against its object name.
pub fn verify_packs(root: &Path) -> Result<Vec<PackFinding>, StoreIoError> {
    let mut findings: Vec<PackFinding> = Vec::new();
    for pack in pack_names(root)? {
        let Some(bytes) = read_optional(&pack_path(root, &pack))? else {
            continue;
        };
        if pack_name(&bytes) != pack {
            findings.push(PackFinding::NameMismatch { pack: pack.clone() });
            continue;
        }
        let derived = match pack_index_of(&bytes) {
            Ok(derived) => derived,
            Err(_) => {
                findings.push(PackFinding::IndexDisagrees {
                    pack: pack.clone(),
                    detail: "the pack's own framing does not parse".to_string(),
                });
                continue;
            }
        };
        match read_optional(&pack_index_path(root, &pack))? {
            None => findings.push(PackFinding::IndexDisagrees {
                pack: pack.clone(),
                detail: "the index is absent".to_string(),
            }),
            Some(stored) if parse_pack_index(&stored).as_ref() != Some(&derived) => {
                findings.push(PackFinding::IndexDisagrees {
                    pack: pack.clone(),
                    detail: "the index does not match the pack".to_string(),
                })
            }
            Some(_) => {}
        }
        for (object, slice) in &derived {
            let start = slice.offset as usize;
            let end = start + slice.length as usize;
            if end > bytes.len()
                || store_hash::verify_object(object, &bytes[start..end]).is_err()
            {
                findings.push(PackFinding::MemberCorrupt {
                    pack: pack.clone(),
                    object: object.clone(),
                });
            }
        }
    }
    findings.sort();
    findings.dedup();
    Ok(findings)
}

#[cfg(not(feature = "proto-packs"))]
fn collect_members(
    root: &Path,
    reachable: &BTreeSet<String>,
) -> Result<BTreeMap<String, Vec<u8>>, StoreIoError> {
    let mut members: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for name in reachable {
        if let Some(bytes) = read_object(root, name)? {
            members.insert(name.clone(), bytes);
        }
    }
    Ok(members)
}

fn prune_fanout(root: &Path) -> Result<(), StoreIoError> {
    let objects = root.join(OBJECTS_DIR);
    let shards = match fs::read_dir(&objects) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io(&objects, error)),
    };
    for shard in shards {
        let shard = shard.map_err(|error| io(&objects, error))?;
        if shard.file_name().to_string_lossy().len() != 2 {
            continue;
        }
        let _ = fs::remove_dir(shard.path());
    }
    Ok(())
}

#[cfg(not(feature = "proto-packs"))]
fn read_slice(path: &Path, slice: &PackSlice) -> Result<Vec<u8>, StoreIoError> {
    use std::io::{Read as _, Seek as _};
    let mut file = fs::File::open(path).map_err(|error| io(path, error))?;
    file.seek(std::io::SeekFrom::Start(slice.offset))
        .map_err(|error| io(path, error))?;
    let mut bytes = vec![0u8; slice.length as usize];
    file.read_exact(&mut bytes).map_err(|error| io(path, error))?;
    Ok(bytes)
}

fn pack_path(root: &Path, name: &str) -> PathBuf {
    root.join(OBJECTS_DIR)
        .join(PACK_DIR)
        .join(format!("pack-{name}{PACK_SUFFIX}"))
}

fn pack_index_path(root: &Path, name: &str) -> PathBuf {
    root.join(OBJECTS_DIR)
        .join(PACK_DIR)
        .join(format!("pack-{name}{PACK_INDEX_SUFFIX}"))
}

fn hex_digest(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Publish an object exactly once and return its name. An already-present object
/// is verified rather than replaced: matching bytes are an idempotent success and
/// mismatched bytes are a loud `Integrity` failure.
pub fn publish_object(
    root: &Path,
    kind: store_hash::ObjectKind,
    payload: &[u8],
    owner_token: &str,
) -> Result<String, StoreIoError> {
    let bytes = store_hash::envelope_bytes(kind, payload);
    let name = store_hash::object_name(kind, payload);

    let staged = stage(root, owner_token, OBJECT_STAGE, &bytes)?;

    let fanout = root.join(OBJECTS_DIR).join(&name[..2]);
    create_dir_durable(&fanout)?;
    let target = fanout.join(&name[2..]);

    match fs::hard_link(&staged, &target) {
        Ok(()) => {
            sync_dir(&fanout)?;
            remove_file(&staged)?;
            Ok(name)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = fs::read(&target).map_err(|error| io(&target, error))?;
            match store_hash::verify_object(&name, &existing) {
                Ok(_) => {
                    remove_file(&staged)?;
                    Ok(name)
                }
                Err(_) => {
                    remove_file(&staged)?;
                    Err(StoreIoError::Integrity(name))
                }
            }
        }
        Err(error) => Err(io(&target, error)),
    }
}

/// Replace the store file at `path` with `bytes` through the crash-safe staging
/// shape: an exclusively created staging file under `tmp/`, a file fsync, an
/// atomic rename over `path`, and a directory fsync.
pub fn replace_file(
    root: &Path,
    path: &Path,
    owner_token: &str,
    bytes: &[u8],
) -> Result<(), StoreIoError> {
    let parent = parent_of(path);
    create_dir_durable(&parent)?;
    let staged = stage(root, owner_token, RECORD_STAGE, bytes)?;
    fs::rename(&staged, path).map_err(|error| io(path, error))?;
    sync_dir(&parent)
}

/// Remove the staging files that no live writer can still be using and return
/// how many went.
///
/// A staging file is named `<owner>.<process id>.<sequence>.<kind>`. One whose
/// writer `is_alive` reports running is kept, and every other one, including one
/// whose name carries no process id, is unlinked. Nothing is ever read out of a
/// staging file, so a sweep never adopts one. Other entries under `tmp/` are
/// left alone.
pub fn sweep_staging(root: &Path, is_alive: &dyn Fn(u64) -> bool) -> Result<usize, StoreIoError> {
    let dir = root.join(TMP_DIR);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(io(&dir, error)),
    };
    let mut swept = 0;
    for entry in entries {
        let entry = entry.map_err(|error| io(&dir, error))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let mut fields = name.rsplit('.');
        let Some(kind) = fields.next() else {
            continue;
        };
        let is_file = entry
            .file_type()
            .map_err(|error| io(&dir, error))?
            .is_file();
        if !is_file || !STAGE_KINDS.contains(&kind) {
            continue;
        }
        let writer = fields.nth(1).and_then(|field| field.parse::<u64>().ok());
        if writer.is_some_and(is_alive) {
            continue;
        }
        remove_file(&entry.path())?;
        swept += 1;
    }
    Ok(swept)
}

/// The current snapshot hash with its trailing newline trimmed, or `None` when
/// HEAD is absent.
pub fn read_head(root: &Path) -> Result<Option<String>, StoreIoError> {
    read_line_file(&root.join(HEAD_FILE))
}

/// Write the snapshot hash plus one trailing newline over HEAD through a temp
/// file, a file fsync, an atomic rename, and a directory fsync.
pub fn write_head(root: &Path, snapshot: &str) -> Result<(), StoreIoError> {
    write_line_file(&root.join(HEAD_FILE), snapshot)
}

/// Move HEAD forward only from an expected prior value, holding
/// `locks/HEAD.lock` across the whole read-compare-write. A mismatch returns
/// `HeadConflict` carrying both values and performs no write at all.
pub fn compare_and_set_head(
    root: &Path,
    expected: Option<&str>,
    next: &str,
) -> Result<(), StoreIoError> {
    compare_and_set_head_observed(root, expected, next, &mut |_| {})
}

/// `compare_and_set_head` with one added seam: `on_locked` is called exactly
/// once with the store root while `locks/HEAD.lock` is still held, on both the
/// success and the conflict paths.
pub fn compare_and_set_head_observed(
    root: &Path,
    expected: Option<&str>,
    next: &str,
    on_locked: &mut dyn FnMut(&Path),
) -> Result<(), StoreIoError> {
    let lock = acquire_lock(root, HEAD_LOCK, "", &always_alive)?;
    let outcome = compare_and_set_locked(root, expected, next, on_locked);
    release_lock(lock)?;
    outcome
}

/// Take the lock named `name`, whose file is `locks/<name>.lock`, by exclusive
/// atomic creation. A live or foreign-host holder is refused; a dead-local or
/// malformed holder is stolen aside under the janitor lock.
pub fn acquire_lock(
    root: &Path,
    name: &str,
    this_host: &str,
    is_alive: &dyn Fn(u64) -> bool,
) -> Result<LockGuard, StoreIoError> {
    let dir = root.join(LOCKS_DIR);
    create_dir_all(&dir)?;
    let path = lock_path(root, name);
    let guard = LockGuard {
        root: root.to_path_buf(),
        name: name.to_string(),
        token: lock_token(name),
    };
    let record = store_txn_core::LockFile {
        host: this_host.to_string(),
        pid: u64::from(std::process::id()),
        purpose: name.to_string(),
        start_time: 0,
        token: guard.token.clone(),
    };
    let bytes = store_txn_core::canonical_lock(&record);

    match write_new(&path, &bytes) {
        Ok(()) => {
            sync_dir(&dir)?;
            return Ok(guard);
        }
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(io(&path, error));
        }
        Err(_) => {}
    }

    let observed = observe_lock(&path, this_host, is_alive)?;
    if store_txn_core::acquire_decision(observed) != AcquireDecision::ContendStaleEligible {
        return Err(lock_held(&path));
    }
    if name == JANITOR_LOCK {
        return Err(lock_held(&path));
    }

    let janitor_lock = acquire_lock(root, JANITOR_LOCK, this_host, is_alive)?;
    let outcome = steal_lock(&path, &bytes, this_host, is_alive);
    release_lock(janitor_lock)?;
    outcome?;
    Ok(guard)
}

/// Release a held lock: the guard's owner token is checked through
/// `store_txn_core::release_decision` before `locks/<name>.lock` is removed.
pub fn release_lock(guard: LockGuard) -> Result<(), StoreIoError> {
    let path = lock_path(&guard.root, &guard.name);
    let Some(bytes) = read_optional(&path)? else {
        return Ok(());
    };
    let held = match store_txn_core::parse_lock(&bytes) {
        LockState::Parsed(lock) => lock.token,
        LockState::MalformedStaleEligible => String::new(),
    };
    if store_txn_core::release_decision(&held, &guard.token) == ReleaseDecision::Released {
        remove_file(&path)?;
    }
    Ok(())
}

/// Publish a commit marker's canonical bytes at `markers/<snapshot>.json`
/// no-replace: identical bytes are an idempotent success and differing bytes are
/// a loud `Integrity` failure naming the marker's snapshot.
pub fn write_commit_marker(
    root: &Path,
    marker: &store_txn_core::CommitMarker,
) -> Result<(), StoreIoError> {
    let bytes = store_txn_core::canonical_commit_marker(marker);

    let staged = stage(root, &marker.snapshot, MARKER_STAGE, &bytes)?;

    let dir = root.join(MARKERS_DIR);
    create_dir_durable(&dir)?;
    let path = dir.join(format!("{}.json", marker.snapshot));

    match fs::hard_link(&staged, &path) {
        Ok(()) => {
            sync_dir(&dir)?;
            remove_file(&staged)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = fs::read(&path).map_err(|error| io(&path, error))?;
            remove_file(&staged)?;
            if existing == bytes {
                Ok(())
            } else {
                Err(StoreIoError::Integrity(marker.snapshot.clone()))
            }
        }
        Err(error) => Err(io(&path, error)),
    }
}

/// Write an attempt marker's canonical bytes to `attempts/<owner token>.json`
/// through a temp write, a file fsync, a replacing atomic rename, and a
/// directory fsync.
pub fn write_attempt_marker(
    root: &Path,
    owner_token: &str,
    marker: &store_txn_core::AttemptMarker,
) -> Result<(), StoreIoError> {
    let dir = root.join(ATTEMPTS_DIR);
    create_dir_all(&dir)?;
    let path = dir.join(format!("{owner_token}.json"));
    atomic_write(&path, &store_txn_core::canonical_attempt_marker(marker))
}

/// Read the commit marker keyed by `snapshot`, or `None` when it is absent. A
/// marker whose bytes do not parse is a loud `Corrupt` failure.
pub fn read_commit_marker(
    root: &Path,
    snapshot: &str,
) -> Result<Option<store_txn_core::CommitMarker>, StoreIoError> {
    let path = root.join(MARKERS_DIR).join(format!("{snapshot}.json"));
    let Some(bytes) = read_optional(&path)? else {
        return Ok(None);
    };
    store_txn_core::parse_commit_marker(&bytes)
        .map(Some)
        .map_err(|_| StoreIoError::Corrupt(snapshot.to_string()))
}

/// Read the attempt marker keyed by `owner_token`, or `None` when it is absent.
/// A marker whose bytes do not parse is a loud `Corrupt` failure.
pub fn read_attempt_marker(
    root: &Path,
    owner_token: &str,
) -> Result<Option<store_txn_core::AttemptMarker>, StoreIoError> {
    let path = root.join(ATTEMPTS_DIR).join(format!("{owner_token}.json"));
    let Some(bytes) = read_optional(&path)? else {
        return Ok(None);
    };
    store_txn_core::parse_attempt_marker(&bytes)
        .map(Some)
        .map_err(|_| StoreIoError::Corrupt(owner_token.to_string()))
}

/// Enumerate the attempt markers under `attempts/` in ascending owner-token
/// order, pairing each parsed marker with its owner's liveness verdict. The pass
/// reads only: it deletes no marker, writes no marker, and moves no HEAD.
pub fn surface_attempt_markers(
    root: &Path,
    this_host: &str,
    is_alive: &dyn Fn(u64) -> bool,
) -> Result<Vec<SurfacedAttempt>, StoreIoError> {
    let mut surfaced = Vec::new();
    for owner_token in entry_keys(&root.join(ATTEMPTS_DIR), ".json")? {
        let Some(marker) = read_attempt_marker(root, &owner_token)? else {
            continue;
        };
        let owner_live = owner_live(root, &owner_token, this_host, is_alive)?;
        surfaced.push(SurfacedAttempt {
            owner_token,
            marker,
            owner_live,
        });
    }
    Ok(surfaced)
}

/// Remove the attempt marker at `attempts/<owner token>.json`. The delete is
/// atomic and idempotent: an already absent marker is a success.
pub fn delete_attempt_marker(root: &Path, owner_token: &str) -> Result<(), StoreIoError> {
    remove_file(&root.join(ATTEMPTS_DIR).join(format!("{owner_token}.json")))
}

/// Remove the commit marker at `markers/<snapshot>.json`. The delete is atomic
/// and idempotent: an already absent marker is a success. It never moves HEAD,
/// never touches the `INSTALLED` stamp, and never collects an object.
pub fn delete_commit_marker(root: &Path, snapshot: &str) -> Result<(), StoreIoError> {
    remove_file(&root.join(MARKERS_DIR).join(format!("{snapshot}.json")))
}

/// Materialize HEAD into the live tree behind a durable stamp, looping when HEAD
/// moves past the snapshot being installed. The stamp is written last, so it
/// never certifies files that are not durably in place.
pub fn install_to_head(root: &Path, live_tree: &Path) -> Result<(), StoreIoError> {
    loop {
        let Some(target) = read_head(root)? else {
            return Ok(());
        };
        let installed = read_line_file(&root.join(INSTALLED_FILE))?;
        if installed.as_deref() != Some(target.as_str()) {
            let provider = DiskProvider::open(root);
            let changes = snapshot_changes(&provider, installed.as_deref(), Some(&target))?;
            let steps = store_txn_core::plan_install_steps(&changes);
            preflight_payloads(&provider, &steps)?;
            for step in &steps {
                apply_step(&provider, live_tree, step)?;
            }
            write_line_file(&root.join(INSTALLED_FILE), &target)?;
        }
        if read_head(root)?.as_deref() == Some(target.as_str()) {
            return Ok(());
        }
    }
}

/// The startup recovery pass: under the install lock, drive the pure decision
/// core over every attempt and commit marker the store holds.
pub fn recover(
    root: &Path,
    live_tree: &Path,
    this_host: &str,
    is_alive: &dyn Fn(u64) -> bool,
) -> Result<(), StoreIoError> {
    let lock = acquire_lock(root, INSTALL_LOCK, this_host, is_alive)?;
    let outcome = recover_locked(root, live_tree, this_host, is_alive);
    release_lock(lock)?;
    outcome
}

/// Collect dead-writer litter: the `tmp/` staging scratch, dead-owner attempt
/// markers once their interrupted events are recorded, and dead non-ancestor
/// commit markers, judging every owner through the same pure liveness decision
/// recovery uses.
pub fn janitor(
    root: &Path,
    this_host: &str,
    is_alive: &dyn Fn(u64) -> bool,
) -> Result<(), StoreIoError> {
    let lock = acquire_lock(root, JANITOR_LOCK, this_host, is_alive)?;
    let outcome = janitor_locked(root, this_host, is_alive);
    release_lock(lock)?;
    outcome
}

/// Materialize an object's payload into a staging tree by copying its bytes into
/// a new file, never by hardlinking the store object into a writable tree, and
/// return the staged path.
pub fn stage_object_payload(
    root: &Path,
    staging: &Path,
    name: &str,
) -> Result<PathBuf, StoreIoError> {
    let path = object_path(root, name);
    let bytes = fs::read(&path).map_err(|error| io(&path, error))?;
    let verified = store_hash::verify_object(name, &bytes)
        .map_err(|_| StoreIoError::Integrity(name.to_string()))?;
    create_dir_all(staging)?;
    let staged = staging.join(name);
    write_and_sync(&staged, &verified.payload)?;
    Ok(staged)
}

fn compare_and_set_locked(
    root: &Path,
    expected: Option<&str>,
    next: &str,
    on_locked: &mut dyn FnMut(&Path),
) -> Result<(), StoreIoError> {
    let found = read_head(root)?;
    if found.as_deref() != expected {
        on_locked(root);
        return Err(StoreIoError::HeadConflict {
            expected: expected.map(str::to_string),
            found,
        });
    }
    write_head(root, next)?;
    on_locked(root);
    Ok(())
}

fn recover_locked(
    root: &Path,
    live_tree: &Path,
    this_host: &str,
    is_alive: &dyn Fn(u64) -> bool,
) -> Result<(), StoreIoError> {
    let provider = DiskProvider::open(root);
    let head = read_head(root)?;
    for snapshot in entry_keys(&root.join(MARKERS_DIR), ".json")? {
        let Some(marker) = read_commit_marker(root, &snapshot)? else {
            continue;
        };
        let ancestor = match head.as_deref() {
            Some(head) => is_ancestor_or_equal(&provider, head, &marker.snapshot),
            None => false,
        };
        let live = owner_live(root, &marker.owner, this_host, is_alive)?;
        let path = root.join(MARKERS_DIR).join(format!("{snapshot}.json"));
        match store_txn_core::classify_marker(ancestor, live) {
            store_txn_core::MarkerDisposition::RollForwardDelete => {
                install_to_head(root, live_tree)?;
                remove_file(&path)?;
            }
            store_txn_core::MarkerDisposition::LeavePreHeadWindow => {}
            store_txn_core::MarkerDisposition::DeleteAndCollect => remove_file(&path)?,
        }
    }
    Ok(())
}

fn janitor_locked(
    root: &Path,
    this_host: &str,
    is_alive: &dyn Fn(u64) -> bool,
) -> Result<(), StoreIoError> {
    clear_dir(&root.join(TMP_DIR))?;

    for owner in entry_keys(&root.join(ATTEMPTS_DIR), ".json")? {
        let Some(marker) = read_attempt_marker(root, &owner)? else {
            continue;
        };
        if owner_live(root, &owner, this_host, is_alive)? {
            continue;
        }
        if store_txn_core::attempt_disposition(marker.state, false)
            != AttemptOutcome::EmitInterrupted
        {
            remove_file(&root.join(ATTEMPTS_DIR).join(format!("{owner}.json")))?;
        }
    }

    let provider = DiskProvider::open(root);
    let head = read_head(root)?;
    for snapshot in entry_keys(&root.join(MARKERS_DIR), ".json")? {
        let Some(marker) = read_commit_marker(root, &snapshot)? else {
            continue;
        };
        let ancestor = match head.as_deref() {
            Some(head) => is_ancestor_or_equal(&provider, head, &marker.snapshot),
            None => false,
        };
        let live = owner_live(root, &marker.owner, this_host, is_alive)?;
        if store_txn_core::classify_marker(ancestor, live)
            == store_txn_core::MarkerDisposition::DeleteAndCollect
        {
            remove_file(&root.join(MARKERS_DIR).join(format!("{snapshot}.json")))?;
        }
    }
    Ok(())
}

fn owner_live(
    root: &Path,
    owner: &str,
    this_host: &str,
    is_alive: &dyn Fn(u64) -> bool,
) -> Result<bool, StoreIoError> {
    let path = lock_path(root, owner);
    let Some(bytes) = read_optional(&path)? else {
        return Ok(false);
    };
    match store_txn_core::parse_lock(&bytes) {
        LockState::Parsed(lock) => {
            let liveness =
                store_txn_core::liveness_decision(&lock.host, this_host, is_alive(lock.pid));
            Ok(liveness != Liveness::Dead)
        }
        LockState::MalformedStaleEligible => Ok(true),
    }
}

fn observe_lock(
    path: &Path,
    this_host: &str,
    is_alive: &dyn Fn(u64) -> bool,
) -> Result<AcquireObservation, StoreIoError> {
    let Some(bytes) = read_optional(path)? else {
        return Ok(AcquireObservation::Absent);
    };
    Ok(match store_txn_core::parse_lock(&bytes) {
        LockState::Parsed(lock) => {
            match store_txn_core::liveness_decision(&lock.host, this_host, is_alive(lock.pid)) {
                Liveness::Live => AcquireObservation::HeldLive,
                Liveness::Dead => AcquireObservation::HeldDead,
                Liveness::ForeignHost => AcquireObservation::HeldForeignHost,
            }
        }
        LockState::MalformedStaleEligible => AcquireObservation::HeldMalformed,
    })
}

fn observed_liveness(observed: &AcquireObservation) -> Liveness {
    match observed {
        AcquireObservation::HeldLive => Liveness::Live,
        AcquireObservation::HeldForeignHost => Liveness::ForeignHost,
        AcquireObservation::Absent
        | AcquireObservation::HeldDead
        | AcquireObservation::HeldMalformed => Liveness::Dead,
    }
}

fn steal_lock(
    path: &Path,
    bytes: &[u8],
    this_host: &str,
    is_alive: &dyn Fn(u64) -> bool,
) -> Result<(), StoreIoError> {
    let observed = observe_lock(path, this_host, is_alive)?;
    if store_txn_core::steal_decision(observed_liveness(&observed), true) != StealDecision::Steal {
        return Err(lock_held(path));
    }
    let aside = path.with_file_name(format!(
        "{}{STOLEN_SUFFIX}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("lock")
    ));
    fs::rename(path, &aside).map_err(|error| io(path, error))?;
    write_new(path, bytes).map_err(|error| io(path, error))?;
    sync_parent(path)
}

fn lock_path(root: &Path, name: &str) -> PathBuf {
    root.join(LOCKS_DIR).join(format!("{name}.lock"))
}

fn lock_held(path: &Path) -> StoreIoError {
    StoreIoError::Io(format!("lock held: {}", path.display()))
}

fn lock_token(name: &str) -> String {
    format!("{name}-{}", std::process::id())
}

fn always_alive(_pid: u64) -> bool {
    true
}

fn is_ancestor_or_equal(provider: &DiskProvider, head: &str, candidate: &str) -> bool {
    let floor = load_snapshot(provider, candidate).map(|snapshot| snapshot.seq);
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    queue.push_back(head.to_string());
    while let Some(name) = queue.pop_front() {
        if name == candidate {
            return true;
        }
        if !seen.insert(name.clone()) {
            continue;
        }
        let Some(snapshot) = load_snapshot(provider, &name) else {
            continue;
        };
        if floor.is_some_and(|floor| snapshot.seq <= floor) {
            continue;
        }
        for parent in snapshot.parents {
            queue.push_back(parent);
        }
    }
    false
}

fn load_snapshot(provider: &DiskProvider, name: &str) -> Option<store_objects::Snapshot> {
    let bytes = provider.object_bytes(name)?;
    let verified = store_hash::verify_object(name, &bytes).ok()?;
    if verified.kind != store_hash::ObjectKind::Snapshot {
        return None;
    }
    let value = serde_json::from_slice(&verified.payload).ok()?;
    store_objects::validate_snapshot(value).ok()
}

fn verified_payload(
    provider: &DiskProvider,
    name: &str,
    kind: store_hash::ObjectKind,
) -> Result<Vec<u8>, StoreIoError> {
    let bytes = provider
        .object_bytes(name)
        .ok_or_else(|| StoreIoError::Integrity(name.to_string()))?;
    let verified = store_hash::verify_object(name, &bytes)
        .map_err(|_| StoreIoError::Integrity(name.to_string()))?;
    if verified.kind != kind {
        return Err(StoreIoError::Integrity(name.to_string()));
    }
    Ok(verified.payload)
}

fn require_snapshot(
    provider: &DiskProvider,
    name: &str,
) -> Result<store_objects::Snapshot, StoreIoError> {
    let payload = verified_payload(provider, name, store_hash::ObjectKind::Snapshot)?;
    let value =
        serde_json::from_slice(&payload).map_err(|_| StoreIoError::Integrity(name.to_string()))?;
    store_objects::validate_snapshot(value).map_err(|_| StoreIoError::Integrity(name.to_string()))
}

fn snapshot_trees(
    provider: &DiskProvider,
    snapshot: Option<&str>,
) -> Result<BTreeMap<(String, String), String>, StoreIoError> {
    let mut roots = BTreeMap::new();
    let Some(name) = snapshot else {
        return Ok(roots);
    };
    let snapshot = require_snapshot(provider, name)?;
    for (module, entry) in &snapshot.root {
        let payload = verified_payload(
            provider,
            &entry.module_state,
            store_hash::ObjectKind::ModuleState,
        )?;
        let value = serde_json::from_slice(&payload)
            .map_err(|_| StoreIoError::Integrity(entry.module_state.clone()))?;
        let state = store_objects::validate_module_state(value)
            .map_err(|_| StoreIoError::Integrity(entry.module_state.clone()))?;
        for (target, artifacts) in &state.targets {
            roots.insert(
                (module.clone(), target.clone()),
                artifacts.generated_tree.clone(),
            );
        }
    }
    Ok(roots)
}

fn collect_trees(
    provider: &DiskProvider,
    name: &str,
    objects: &mut BTreeMap<String, store_tree::Tree>,
) -> Result<(), StoreIoError> {
    if objects.contains_key(name) {
        return Ok(());
    }
    let payload = verified_payload(provider, name, store_hash::ObjectKind::Tree)?;
    let value =
        serde_json::from_slice(&payload).map_err(|_| StoreIoError::Integrity(name.to_string()))?;
    let tree =
        store_tree::validate_tree(value).map_err(|_| StoreIoError::Integrity(name.to_string()))?;
    objects.insert(name.to_string(), tree.clone());
    for entry in &tree.entries {
        if entry.kind == store_tree::EntryKind::Dir {
            collect_trees(provider, &entry.hash, objects)?;
        }
    }
    Ok(())
}

fn snapshot_changes(
    provider: &DiskProvider,
    old: Option<&str>,
    new: Option<&str>,
) -> Result<Vec<store_tree::TreeChange>, StoreIoError> {
    let old_roots = snapshot_trees(provider, old)?;
    let new_roots = snapshot_trees(provider, new)?;

    let mut objects = BTreeMap::new();
    for name in old_roots.values().chain(new_roots.values()) {
        collect_trees(provider, name, &mut objects)?;
    }

    let keys: BTreeSet<&(String, String)> = old_roots.keys().chain(new_roots.keys()).collect();
    let mut changes = Vec::new();
    for key in keys {
        let diff = store_tree::diff_trees(
            old_roots.get(key).map(String::as_str),
            new_roots.get(key).map(String::as_str),
            &objects,
        )
        .map_err(|_| StoreIoError::Integrity(key.0.clone()))?;
        for change in diff {
            changes.push(prefix_change(&key.0, change));
        }
    }
    Ok(changes)
}

fn prefix_change(module: &str, change: store_tree::TreeChange) -> store_tree::TreeChange {
    match change {
        store_tree::TreeChange::Added { path, hash, mode } => store_tree::TreeChange::Added {
            path: format!("{module}/{path}"),
            hash,
            mode,
        },
        store_tree::TreeChange::Removed { path, hash, mode } => store_tree::TreeChange::Removed {
            path: format!("{module}/{path}"),
            hash,
            mode,
        },
        store_tree::TreeChange::Modified {
            path,
            old_hash,
            old_mode,
            new_hash,
            new_mode,
        } => store_tree::TreeChange::Modified {
            path: format!("{module}/{path}"),
            old_hash,
            old_mode,
            new_hash,
            new_mode,
        },
    }
}

fn preflight_payloads(provider: &DiskProvider, steps: &[InstallStep]) -> Result<(), StoreIoError> {
    for step in steps {
        let InstallStep::WriteFile { path, hash, .. } = step else {
            continue;
        };
        if store_txn_core::classify_path(path) == PathClass::BuildLocalEphemera {
            continue;
        }
        let bytes = provider
            .object_bytes(hash)
            .ok_or_else(|| StoreIoError::Integrity(hash.to_string()))?;
        let verified = store_hash::verify_object(hash, &bytes)
            .map_err(|_| StoreIoError::Integrity(hash.to_string()))?;
        if verified.kind != store_hash::ObjectKind::Blob {
            return Err(StoreIoError::Integrity(hash.to_string()));
        }
    }
    Ok(())
}

fn apply_step(
    provider: &DiskProvider,
    live_tree: &Path,
    step: &InstallStep,
) -> Result<(), StoreIoError> {
    let path = step_path(step);
    if store_txn_core::classify_path(path) == PathClass::BuildLocalEphemera {
        return Ok(());
    }
    let target = live_tree.join(path);
    match step {
        InstallStep::WriteFile { hash, mode, .. } => {
            install_payload(provider, &target, hash)?;
            set_mode(&target, *mode)
        }
        InstallStep::WriteView { hash, .. } => install_payload(provider, &target, hash),
        InstallStep::SetMode { mode, .. } => set_mode(&target, *mode),
        InstallStep::DeleteFile { .. } => {
            remove_file(&target)?;
            sync_parent(&target)
        }
    }
}

fn install_payload(provider: &DiskProvider, target: &Path, hash: &str) -> Result<(), StoreIoError> {
    let bytes = provider
        .object_bytes(hash)
        .ok_or_else(|| StoreIoError::Integrity(hash.to_string()))?;
    let verified = store_hash::verify_object(hash, &bytes)
        .map_err(|_| StoreIoError::Integrity(hash.to_string()))?;
    let parent = parent_of(target);
    create_dir_all(&parent)?;
    let staged = parent.join(format!(
        ".{}.staged",
        target
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("entry")
    ));
    write_and_sync(&staged, &verified.payload)?;
    fs::rename(&staged, target).map_err(|error| io(target, error))?;
    sync_dir(&parent)
}

#[cfg(unix)]
fn set_mode(target: &Path, mode: u32) -> Result<(), StoreIoError> {
    use std::os::unix::fs::PermissionsExt as _;
    let permissions = fs::Permissions::from_mode(mode & 0o7777);
    fs::set_permissions(target, permissions).map_err(|error| io(target, error))?;
    let file = fs::File::open(target).map_err(|error| io(target, error))?;
    file.sync_all().map_err(|error| io(target, error))
}

/// Where permission bits are not the filesystem's model, a mode names nothing to
/// set, and nothing in the store reads one back.
#[cfg(not(unix))]
fn set_mode(_target: &Path, _mode: u32) -> Result<(), StoreIoError> {
    Ok(())
}

fn step_path(step: &InstallStep) -> &str {
    match step {
        InstallStep::WriteFile { path, .. }
        | InstallStep::WriteView { path, .. }
        | InstallStep::SetMode { path, .. }
        | InstallStep::DeleteFile { path } => path,
    }
}

fn object_path(root: &Path, hash: &str) -> PathBuf {
    if hash.len() < 3 {
        return root.join(OBJECTS_DIR).join(hash);
    }
    root.join(OBJECTS_DIR).join(&hash[..2]).join(&hash[2..])
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, StoreIoError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io(path, error)),
    }
}

fn read_line_file(path: &Path) -> Result<Option<String>, StoreIoError> {
    let Some(bytes) = read_optional(path)? else {
        return Ok(None);
    };
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if text.ends_with('\n') {
        text.pop();
    }
    Ok(Some(text))
}

fn write_line_file(path: &Path, value: &str) -> Result<(), StoreIoError> {
    atomic_write(path, format!("{value}\n").as_bytes())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), StoreIoError> {
    let parent = parent_of(path);
    create_dir_all(&parent)?;
    let staged = parent.join(format!(
        ".{}.staged",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("entry")
    ));
    write_and_sync(&staged, bytes)?;
    fs::rename(&staged, path).map_err(|error| io(path, error))?;
    sync_dir(&parent)
}

fn write_and_sync(path: &Path, bytes: &[u8]) -> Result<(), StoreIoError> {
    create_dir_all(&parent_of(path))?;
    let mut file = fs::File::create(path).map_err(|error| io(path, error))?;
    file.write_all(bytes).map_err(|error| io(path, error))?;
    file.sync_all().map_err(|error| io(path, error))
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    let mut file = fs::File::options()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn stage(
    root: &Path,
    owner_token: &str,
    kind: &str,
    bytes: &[u8],
) -> Result<PathBuf, StoreIoError> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let dir = root.join(TMP_DIR);
    create_dir_all(&dir)?;
    loop {
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let staged = dir.join(format!(
            "{owner_token}.{}.{sequence}.{kind}",
            std::process::id()
        ));
        match write_new(&staged, bytes) {
            Ok(()) => return Ok(staged),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io(&staged, error)),
        }
    }
}

fn create_dir_durable(path: &Path) -> Result<(), StoreIoError> {
    if path.is_dir() {
        return Ok(());
    }
    create_dir_all(path)?;
    sync_dir(&parent_of(path))
}

fn parent_of(path: &Path) -> PathBuf {
    path.parent().unwrap_or(Path::new(".")).to_path_buf()
}

fn create_dir_all(path: &Path) -> Result<(), StoreIoError> {
    fs::create_dir_all(path).map_err(|error| io(path, error))
}

fn remove_file(path: &Path) -> Result<(), StoreIoError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io(path, error)),
    }
}

fn clear_dir(path: &Path) -> Result<(), StoreIoError> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io(path, error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| io(path, error))?;
        let target = entry.path();
        let removed = if target.is_dir() {
            fs::remove_dir_all(&target)
        } else {
            fs::remove_file(&target)
        };
        removed.map_err(|error| io(&target, error))?;
    }
    sync_dir(path)
}

fn entry_keys(dir: &Path, suffix: &str) -> Result<Vec<String>, StoreIoError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io(dir, error)),
    };
    let mut keys = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| io(dir, error))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(key) = name.strip_suffix(suffix) {
            keys.push(key.to_string());
        }
    }
    keys.sort();
    Ok(keys)
}

fn sync_parent(path: &Path) -> Result<(), StoreIoError> {
    sync_dir(&parent_of(path))
}

fn sync_dir(path: &Path) -> Result<(), StoreIoError> {
    let dir = fs::File::open(path).map_err(|error| io(path, error))?;
    match dir.sync_all() {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
        Err(error) => Err(io(path, error)),
    }
}

fn io(path: &Path, error: std::io::Error) -> StoreIoError {
    StoreIoError::Io(format!("{}: {error}", path.display()))
}
