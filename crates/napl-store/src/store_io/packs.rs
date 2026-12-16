//! Incremental packs: the loose objects of one commit become one new pack, and
//! no existing pack is rewritten outside an explicit pack rewrite.
//!
//! A pack is named by the hash of its own bytes and never changes once linked,
//! so an object-to-pack lookup built from a pack's index stays true for as long
//! as that pack exists. The lookup is kept per store root for the life of the
//! process and refreshed from the pack directory only when it cannot answer.

use super::{
    atomic_write, build_pack, create_dir_all, io, load_pack_index, loose_object_names, object_path,
    pack_index_path, pack_name, pack_names, pack_path, prune_fanout, read_optional, remove_file,
    sync_dir, write_new, PackSlice, RepackOutcome, StoreIoError, OBJECTS_DIR, PACK_DIR, TMP_DIR,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

#[derive(Default)]
struct Lookup {
    ready: bool,
    packs: BTreeSet<String>,
    entries: HashMap<String, (Arc<str>, PackSlice)>,
}

type Lookups = HashMap<PathBuf, Lookup>;

fn lookups() -> Result<MutexGuard<'static, Lookups>, StoreIoError> {
    static LOOKUPS: OnceLock<Mutex<Lookups>> = OnceLock::new();
    LOOKUPS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .map_err(|_| StoreIoError::Io("the pack lookup lock is poisoned".to_string()))
}

fn refresh(root: &Path, lookup: &mut Lookup) -> Result<(), StoreIoError> {
    let current: BTreeSet<String> = pack_names(root)?.into_iter().collect();
    if !lookup.packs.is_subset(&current) {
        *lookup = Lookup::default();
    }
    let added: Vec<String> = current.difference(&lookup.packs).cloned().collect();
    for pack in added {
        let shared: Arc<str> = Arc::from(pack.as_str());
        for (object, slice) in load_pack_index(root, &pack)? {
            lookup
                .entries
                .entry(object)
                .or_insert_with(|| (Arc::clone(&shared), slice));
        }
        lookup.packs.insert(pack);
    }
    lookup.ready = true;
    Ok(())
}

fn locate(
    root: &Path,
    hash: &str,
    fresh: bool,
) -> Result<Option<(Arc<str>, PackSlice)>, StoreIoError> {
    let mut all = lookups()?;
    let lookup = all.entry(root.to_path_buf()).or_default();
    if fresh || !lookup.ready {
        refresh(root, lookup)?;
    }
    Ok(lookup.entries.get(hash).cloned())
}

fn slice_of(root: &Path, pack: &str, slice: &PackSlice) -> Result<Option<Vec<u8>>, StoreIoError> {
    use std::io::{Read as _, Seek as _};
    let path = pack_path(root, pack);
    let mut file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io(&path, error)),
    };
    file.seek(std::io::SeekFrom::Start(slice.offset))
        .map_err(|error| io(&path, error))?;
    let length = usize::try_from(slice.length)
        .map_err(|_| StoreIoError::Integrity(format!("pack-{pack}")))?;
    let mut bytes = vec![0u8; length];
    file.read_exact(&mut bytes)
        .map_err(|error| io(&path, error))?;
    Ok(Some(bytes))
}

/// The envelope bytes a pack holds for `hash`, or `None` when no pack holds it.
///
/// The cached lookup answers first; a miss, or a pack that vanished under a
/// concurrent rewrite, refreshes the lookup from the pack directory once.
pub fn read_packed(root: &Path, hash: &str) -> Result<Option<Vec<u8>>, StoreIoError> {
    if let Some((pack, slice)) = locate(root, hash, false)? {
        if let Some(bytes) = slice_of(root, &pack, &slice)? {
            return Ok(Some(bytes));
        }
    }
    match locate(root, hash, true)? {
        Some((pack, slice)) => slice_of(root, &pack, &slice),
        None => Ok(None),
    }
}

/// Every object name the store's packs hold, from the refreshed lookup.
pub fn packed_names(root: &Path) -> Result<BTreeSet<String>, StoreIoError> {
    let mut all = lookups()?;
    let lookup = all.entry(root.to_path_buf()).or_default();
    refresh(root, lookup)?;
    Ok(lookup.entries.keys().cloned().collect())
}

/// Every pack the store holds, each with the number of objects its index names.
pub fn pack_object_counts(root: &Path) -> Result<Vec<(String, usize)>, StoreIoError> {
    let mut counts = Vec::new();
    for pack in pack_names(root)? {
        let count = load_pack_index(root, &pack)?.len();
        counts.push((pack, count));
    }
    Ok(counts)
}

fn loose_members(
    root: &Path,
    loose: &BTreeSet<String>,
    reachable: &BTreeSet<String>,
) -> Result<BTreeMap<String, Vec<u8>>, StoreIoError> {
    let wanted: Vec<&String> = {
        let mut all = lookups()?;
        let lookup = all.entry(root.to_path_buf()).or_default();
        refresh(root, lookup)?;
        loose
            .iter()
            .filter(|name| reachable.contains(*name) && !lookup.entries.contains_key(*name))
            .collect()
    };
    let mut members: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for name in wanted {
        if let Some(bytes) = read_optional(&object_path(root, name))? {
            members.insert(name.clone(), bytes);
        }
    }
    Ok(members)
}

fn stage_pack(staged: &Path, bytes: &[u8]) -> Result<(), StoreIoError> {
    remove_file(staged)?;
    write_new(staged, bytes).map_err(|error| io(staged, error))
}

fn link_pack(
    root: &Path,
    members: &BTreeMap<String, Vec<u8>>,
    owner_token: &str,
) -> Result<String, StoreIoError> {
    let (bytes, index) = build_pack(members);
    let name = pack_name(&bytes);
    let tmp_dir = root.join(TMP_DIR);
    create_dir_all(&tmp_dir)?;
    let staged = tmp_dir.join(format!("{owner_token}.naplpack"));
    stage_pack(&staged, &bytes)?;
    let pack_dir = root.join(OBJECTS_DIR).join(PACK_DIR);
    create_dir_all(&pack_dir)?;
    let target = pack_path(root, &name);
    match std::fs::hard_link(&staged, &target) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(io(&target, error)),
    }
    remove_file(&staged)?;
    atomic_write(
        &pack_index_path(root, &name),
        &super::pack_index_bytes(&index),
    )?;
    sync_dir(&pack_dir)?;
    Ok(name)
}

/// The pack an incremental repack over `reachable` would write, without
/// touching the store.
pub fn plan_pack_loose(
    root: &Path,
    reachable: &BTreeSet<String>,
) -> Result<RepackOutcome, StoreIoError> {
    let loose = loose_object_names(root)?;
    let members = loose_members(root, &loose, reachable)?;
    let pack = (!members.is_empty()).then(|| pack_name(&build_pack(&members).0));
    Ok(RepackOutcome {
        pack,
        objects_packed: members.len(),
        files_removed: loose.len(),
    })
}

/// Fold the reachable loose objects that no pack holds yet into one new pack,
/// then delete every loose file.
///
/// Existing packs are neither read for rewriting nor removed: their paths and
/// bytes are exactly what they were before the call. The loose files are
/// deleted only after the new pack and its index are durable, so an object is
/// readable loose or packed at every instant.
pub fn pack_loose(
    root: &Path,
    reachable: &BTreeSet<String>,
    owner_token: &str,
) -> Result<RepackOutcome, StoreIoError> {
    let loose = loose_object_names(root)?;
    let members = loose_members(root, &loose, reachable)?;
    let pack = if members.is_empty() {
        None
    } else {
        Some(link_pack(root, &members, owner_token)?)
    };
    for object in &loose {
        remove_file(&object_path(root, object))?;
    }
    prune_fanout(root)?;
    Ok(RepackOutcome {
        pack,
        objects_packed: members.len(),
        files_removed: loose.len(),
    })
}

/// Merge the named packs into one pack holding their reachable members, then
/// remove the named packs and their indexes.
///
/// This is the only operation that removes a pack. Members no head reaches are
/// dropped, and the merged pack is durable before any named pack is removed.
pub fn rewrite_packs(
    root: &Path,
    packs: &[String],
    reachable: &BTreeSet<String>,
    owner_token: &str,
) -> Result<RepackOutcome, StoreIoError> {
    let mut members: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for pack in packs {
        let index = load_pack_index(root, pack)?;
        let Some(bytes) = read_optional(&pack_path(root, pack))? else {
            continue;
        };
        for (object, slice) in index {
            if !reachable.contains(&object) || members.contains_key(&object) {
                continue;
            }
            let start = usize::try_from(slice.offset).unwrap_or(usize::MAX);
            let end = start.saturating_add(usize::try_from(slice.length).unwrap_or(usize::MAX));
            let envelope = bytes
                .get(start..end)
                .ok_or_else(|| StoreIoError::Integrity(format!("pack-{pack}")))?;
            members.insert(object, envelope.to_vec());
        }
    }
    let written = if members.is_empty() {
        None
    } else {
        Some(link_pack(root, &members, owner_token)?)
    };
    let mut removed = 0usize;
    for pack in packs.iter().filter(|pack| Some(*pack) != written.as_ref()) {
        remove_file(&pack_path(root, pack))?;
        remove_file(&pack_index_path(root, pack))?;
        removed += 2;
    }
    sync_dir(&root.join(OBJECTS_DIR).join(PACK_DIR))?;
    Ok(RepackOutcome {
        pack: written,
        objects_packed: members.len(),
        files_removed: removed,
    })
}
