//! The store shell: the compiler's read seam and write path, over real bytes.
//!
//! Every syscall in this file is one `napl-store` already knows how to make.
//! Publication, the HEAD compare-and-set, module-keyed locks with dead-holder
//! steal, and commit markers are the store's; this module only points them at a
//! store root and translates their failures into the compiler's outcome
//! vocabulary.
//!
//! There is one object layout and no backend to choose: the tracked files under
//! the store root, loose until a repack folds them into a pack. A workspace
//! whose repository still carries the retired `refs/heads/napl-store` is a
//! legacy clone, and the skeleton this file creates is where that refusal is
//! raised, before any verb has written a byte.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::error::{error, CompilerError, OutcomeCode, Result};
use crate::store_view::{note_names, NoteIndex, ObjectSource};
use napl_store::store_hash::ObjectKind;
use napl_store::store_io::{self, LockGuard, PackFinding, RepackOutcome, StoreIoError};
use napl_store::store_txn_core::CommitMarker;

/// The store directory, relative to the workspace root.
pub const STORE_DIR: &str = ".napl/store";

/// The lock guarding the pointer swap and the install.
///
/// Deliberately not `HEAD`: the store's own compare-and-set takes `HEAD` for the
/// duration of its read-compare-write, and holding it here would deadlock
/// against that.
pub const POINTER_LOCK: &str = "pointer";

/// The lock guarding the object layout while a repack rewrites it.
///
/// Deliberately not the pointer lock: a repack moves no pointer and must not
/// contend with the bounded critical section, so this names the one thing it
/// does own, which files the object layout holds.
pub const OBJECTS_LOCK: &str = "objects";

/// A store rooted under one workspace.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct Store {
    pub workspace: PathBuf,
    pub root: PathBuf,
}

/// Point at a store without touching the filesystem.
pub fn open(workspace: &Path) -> Store {
    Store {
        workspace: workspace.to_path_buf(),
        root: workspace.join(STORE_DIR),
    }
}

/// Point at a store, creating its directory skeleton.
///
/// This is the door every store-writing verb passes through, so it is where a
/// legacy clone is turned away: a repository still carrying the retired store
/// ref is refused here, before a lock is taken or an object is published.
pub fn init(workspace: &Path) -> Result<Store> {
    crate::git::guard_legacy_store_ref(workspace)?;
    let store = open(workspace);
    for dir in ["objects", "locks", "markers", "attempts", "tmp", "notes"] {
        let path = store.root.join(dir);
        std::fs::create_dir_all(&path).map_err(|e| io(&path, &e))?;
    }
    Ok(store)
}

impl ObjectSource for Store {
    fn envelope(&self, name: &str) -> Result<Option<Vec<u8>>> {
        store_io::read_object(&self.root, name).map_err(store_error)
    }

    /// napl HEAD, the tracked file.
    ///
    /// Two code branches legitimately hold two different snapshots, so HEAD is
    /// branch-local state like every other file in the working tree and travels
    /// with the checkout that wrote it. That is also the one file a merge can
    /// conflict on, so a value that is not an object name is refused as store
    /// integrity naming the likely cause: the `.gitattributes` line init writes
    /// marks HEAD binary precisely so a merge holds it unmerged rather than
    /// writing conflict markers into it, and resolving is choosing a side.
    fn head(&self) -> Result<Option<String>> {
        let head = store_io::read_head(&self.root).map_err(store_error)?;
        match &head {
            Some(value) if !crate::canon::is_object_name(value) => Err(error(
                OutcomeCode::StoreIntegrity,
                format!(
                    "{}/HEAD holds {value:?}, which is not a snapshot name; if a merge wrote it, choose the snapshot this branch is on and write that hash alone, because a merge's store holds both sides' objects and either side resolves",
                    STORE_DIR
                ),
            )),
            _ => Ok(head),
        }
    }

    /// Every name the store holds: the loose files plus the packs. A packed
    /// object is present exactly as a loose one is, and an object held both ways
    /// is counted once.
    fn names(&self) -> Result<Vec<String>> {
        let mut names = store_io::loose_object_names(&self.root).map_err(store_error)?;
        names.extend(store_io::packed_object_names(&self.root).map_err(store_error)?);
        Ok(names.into_iter().collect())
    }

    fn note_indexes(&self) -> Result<Vec<NoteIndex>> {
        let dir = self.root.join("notes");
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io(&dir, &e)),
        };
        let mut transitions: Vec<String> = Vec::new();
        for entry in entries {
            let name = entry.map_err(|e| io(&dir, &e))?.file_name();
            if let Some(stem) = name.to_string_lossy().strip_suffix(".json") {
                if crate::canon::is_object_name(stem) {
                    transitions.push(stem.to_string());
                }
            }
        }
        transitions.sort();
        transitions
            .into_iter()
            .map(|transition| {
                let notes = attached_note_names(self, &transition)?;
                Ok(NoteIndex { transition, notes })
            })
            .collect()
    }
}

fn note_index_path(store: &Store, transition: &str) -> PathBuf {
    store.root.join("notes").join(format!("{transition}.json"))
}

/// The note blobs attached to one transition, empty when it has none.
pub fn attached_note_names(store: &Store, transition: &str) -> Result<BTreeSet<String>> {
    let index = note_index_path(store, transition);
    match std::fs::read(&index) {
        Ok(bytes) => Ok(note_names(&bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) => Err(io(&index, &e)),
    }
}

/// Atomically replace one transition's note index.
pub fn write_note_index(store: &Store, transition: &str, bytes: &[u8]) -> Result<()> {
    let index = note_index_path(store, transition);
    store_io::replace_file(&store.root, &index, transition, bytes).map_err(store_error)
}

/// Unlink the staging files dead writers left under `tmp/`.
pub fn sweep_staging(store: &Store) -> Result<usize> {
    store_io::sweep_staging(&store.root, &process_is_alive).map_err(store_error)
}

/// How many loose object files the store holds, the count that decides whether
/// the automatic repack has anything to do.
pub fn loose_object_count(store: &Store) -> Result<usize> {
    store_io::loose_object_count(&store.root).map_err(store_error)
}

/// Pack the reachable closure into one pack, deleting the loose files it packed,
/// the loose files no head reaches, and every older pack once the new one is
/// durable.
///
/// It runs under the objects lock, which buys exactly one thing: two repacks, or
/// a repack and a sweeping gc, never rewrite the layout at once. Publication
/// takes no lock, so a publisher racing a repack can still lose a just-written
/// loose object before any snapshot names it; that window is open by design and
/// closes only when the store learns a waiting lock.
///
/// The count of what it swept is read inside the lock, so the number reported is
/// the number of files this repack actually removed rather than one another
/// writer could have moved under it.
pub fn repack(
    store: &Store,
    reachable: &BTreeSet<String>,
    owner: &str,
) -> Result<(RepackOutcome, usize)> {
    let guard = take_stealable_lock(store, OBJECTS_LOCK)?;
    let counted = store_io::loose_object_names(&store.root)
        .map_err(store_error)
        .map(|loose| loose.iter().filter(|name| !reachable.contains(*name)).count());
    let outcome = sweep_staging(store)
        .and_then(|_| store_io::repack(&store.root, reachable, owner).map_err(store_error));
    release_lock(guard)?;
    Ok((outcome?, counted?))
}

/// The pack a repack over `reachable` would write, without touching the store.
pub fn plan_repack(store: &Store, reachable: &BTreeSet<String>) -> Result<RepackOutcome> {
    store_io::plan_repack(&store.root, reachable).map_err(store_error)
}

/// Every pack finding the store's packs carry.
pub fn verify_packs(store: &Store) -> Result<Vec<PackFinding>> {
    store_io::verify_packs(&store.root).map_err(store_error)
}

/// Publish one object; publishing an existing object is an idempotent no-op and
/// a byte mismatch under an existing name is a loud store-integrity failure.
pub fn publish(store: &Store, kind: ObjectKind, payload: &[u8], owner: &str) -> Result<String> {
    store_io::publish_object(&store.root, kind, payload, owner).map_err(store_error)
}

/// Move HEAD forward only from the value the caller observed.
///
/// The compare-and-swap is the tracked file's, with the decision table behind
/// it, and it is the whole of the pointer move.
pub fn compare_and_set_head(store: &Store, expected: Option<&str>, next: &str) -> Result<()> {
    store_io::compare_and_set_head(&store.root, expected, next).map_err(store_error)
}

/// Take a lock, mapping a live holder to `lock-contended`.
///
/// The liveness probe always answers "alive" and the host is the empty string:
/// neither a pid table nor a hostname may decide a semantic outcome, so a held
/// lock is simply contended and the caller retries.
pub fn take_lock(store: &Store, name: &str) -> Result<LockGuard> {
    acquire(store, name, &|_| true)
}

/// Take a lock whose abandoned copy is stolen rather than waited on.
///
/// Reserved for the objects lock, and lawful only there: it holds no invariant a
/// crashed holder could corrupt, because the pack it guards is staged under a
/// temporary name and linked into place, so a holder that died mid-repack left
/// nothing but a file nobody references. Asking whether the writer is still
/// running therefore decides no semantic outcome, only whether a dead lock is a
/// wedge, and it must not be one.
pub fn take_stealable_lock(store: &Store, name: &str) -> Result<LockGuard> {
    acquire(store, name, &process_is_alive)
}

fn acquire(store: &Store, name: &str, is_alive: &dyn Fn(u64) -> bool) -> Result<LockGuard> {
    store_io::acquire_lock(&store.root, name, "", is_alive).map_err(|e| match &e {
        StoreIoError::Io(detail) if detail.starts_with("lock held:") => error(
            OutcomeCode::LockContended,
            format!("lock {name:?} is held by another operation"),
        ),
        _ => store_error(e),
    })
}

/// Whether the process that wrote a lock file is still running.
///
/// The null signal is the whole probe: it asks the kernel about the process and
/// delivers nothing to it. A process this one may not signal is still a process,
/// so a permission refusal reads as alive.
#[cfg(unix)]
fn process_is_alive(pid: u64) -> bool {
    if pid == 0 {
        return true;
    }
    let Ok(pid) = i32::try_from(pid) else {
        return true;
    };
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Where the null signal does not exist, nothing is ever stolen. A wedge is the
/// worse outcome, but guessing a holder dead is the unrecoverable one.
#[cfg(not(unix))]
fn process_is_alive(_pid: u64) -> bool {
    true
}

/// Release a held lock.
pub fn release_lock(guard: LockGuard) -> Result<()> {
    store_io::release_lock(guard).map_err(store_error)
}

/// Write the commit marker that makes the pointer swap recoverable.
pub fn write_marker(store: &Store, marker: &CommitMarker) -> Result<()> {
    store_io::write_commit_marker(&store.root, marker).map_err(store_error)
}

/// Read a commit marker back.
pub fn read_marker(store: &Store, snapshot: &str) -> Result<Option<CommitMarker>> {
    store_io::read_commit_marker(&store.root, snapshot).map_err(store_error)
}

/// Drop a commit marker whose work is durably applied.
pub fn delete_marker(store: &Store, snapshot: &str) -> Result<()> {
    store_io::delete_commit_marker(&store.root, snapshot).map_err(store_error)
}

/// Every commit marker the store holds, in ascending snapshot order.
pub fn marker_snapshots(store: &Store) -> Result<Vec<String>> {
    let dir = store.root.join("markers");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io(&dir, &e)),
    };
    let mut out: Vec<String> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| io(&dir, &e))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(stem) = name.strip_suffix(".json") {
            out.push(stem.to_string());
        }
    }
    out.sort();
    Ok(out)
}

/// Delete one object, used only by a sweep that already proved it unreachable.
pub fn remove_object(store: &Store, name: &str) -> Result<()> {
    let path = object_path(&store.root, name);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io(&path, &e)),
    }
}

fn object_path(root: &Path, name: &str) -> PathBuf {
    if name.len() < 3 {
        return root.join("objects").join(name);
    }
    root.join("objects").join(&name[..2]).join(&name[2..])
}

/// Wrap a filesystem failure as an `io-error` outcome, naming the path.
pub fn io(path: &Path, err: &std::io::Error) -> CompilerError {
    error(
        OutcomeCode::IoError,
        format!("{}: {err}", path.display()),
    )
}

fn store_error(err: StoreIoError) -> CompilerError {
    match err {
        StoreIoError::Io(detail) => error(OutcomeCode::IoError, detail),
        StoreIoError::Integrity(name) => error(
            OutcomeCode::StoreIntegrity,
            format!("object {name} failed its integrity check"),
        ),
        StoreIoError::HeadConflict { expected, found } => error(
            OutcomeCode::LockContended,
            format!(
                "head moved under the pointer lock: expected {}, found {}",
                expected.as_deref().unwrap_or("none"),
                found.as_deref().unwrap_or("none")
            ),
        ),
        StoreIoError::Corrupt(key) => error(
            OutcomeCode::StoreIntegrity,
            format!("corrupt store marker {key}"),
        ),
    }
}
