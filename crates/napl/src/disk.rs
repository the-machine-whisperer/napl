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

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::{error, CompilerError, OutcomeCode, Result};
use crate::store_view::{note_names, NoteIndex, ObjectSource};
use napl_store::store_hash::ObjectKind;
use napl_store::store_io::{self, LockGuard, PackFinding, RepackOutcome, StoreIoError};
use napl_store::store_kinds::validate_payload;
use napl_store::store_txn_core::{marker_references, CommitMarker};

/// The store directory, relative to the workspace root.
pub const STORE_DIR: &str = ".napl/store";

/// Where `napl-sync` records the hosted head it last saw, relative to the
/// workspace root.
pub(crate) const SYNC_STATE_FILE: &str = ".napl/sync-state.json";
/// The committed file `napl-sync link` writes: the workspace has a hosted copy.
pub const REMOTE_FILE: &str = ".napl/remote.json";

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

/// The lock a writer holds from its first published object until a head or a
/// record names what it published.
///
/// Deliberately not the objects lock: a commit that finds a repack running
/// still lands and reports the skip, while a sweep or repack that finds a writer
/// publishing must stand off, so the two sides need a name each.
pub use napl_store::store_io::PUBLISH_LOCK;

const LOCK_ATTEMPTS: u32 = 3000;

const LOCK_RETRY: Duration = Duration::from_millis(10);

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

/// Point at a store to write to it, creating its directory skeleton.
///
/// This is the door every store-writing verb passes through, so it is where a
/// legacy clone is turned away: a repository still carrying the retired store
/// ref is refused here, before a lock is taken or an object is published. It is
/// also where a branch from before this contract is converted, or refused while
/// its pin has not been raised.
pub fn init(workspace: &Path) -> Result<Store> {
    crate::git::guard_legacy_store_ref(workspace)?;
    crate::migrate::before_a_write(workspace)?;
    skeleton(workspace)
}

/// Point at a store, creating its directory skeleton and converting nothing: for
/// a new workspace, and for the two verbs that convert a side themselves.
pub fn skeleton(workspace: &Path) -> Result<Store> {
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

    fn marker_roots(&self) -> Result<Vec<String>> {
        let mut roots = Vec::new();
        for snapshot in marker_snapshots(self)? {
            if let Some(marker) = read_marker(self, &snapshot)? {
                roots.extend(marker_references(&marker));
            }
        }
        Ok(roots)
    }

    fn remote_roots(&self) -> Result<Vec<String>> {
        let path = self.workspace.join(SYNC_STATE_FILE);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io(&path, &e)),
        };
        let remote = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|state| state["remote"].as_str().map(str::to_string));
        Ok(remote
            .into_iter()
            .filter(|name| crate::canon::is_object_name(name))
            .collect())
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

/// Atomically replace one transition's note index, or remove the index that no
/// longer names a note.
pub fn write_note_index(store: &Store, transition: &str, notes: &[String]) -> Result<()> {
    let index = note_index_path(store, transition);
    if notes.is_empty() {
        return match std::fs::remove_file(&index) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io(&index, &e)),
        };
    }
    let bytes = crate::canon::canonical_bytes(&serde_json::json!(notes));
    store_io::replace_file(&store.root, &index, transition, &bytes).map_err(store_error)
}

/// Unlink the staging files dead writers left under `tmp/`.
pub fn sweep_staging(store: &Store) -> Result<usize> {
    store_io::sweep_staging(&store.root, &process_is_alive).map_err(store_error)
}

/// Fold the reachable loose objects that no pack holds into one new pack, then
/// delete every loose file, leaving every existing pack byte-identical.
///
/// It takes the objects lock, so two repacks or a repack and a sweeping gc
/// never rewrite the layout at once, and the publication lock, so no writer
/// holds an object nothing names yet. Either being held is `lock-contended`.
/// What is reachable is asked for only once both are held: an answer computed
/// before could miss a commit that landed since.
pub fn repack(
    store: &Store,
    owner: &str,
    reachable: impl FnOnce(&BTreeSet<String>) -> Result<BTreeSet<String>>,
) -> Result<(RepackOutcome, usize)> {
    let _layout = try_hold(store, OBJECTS_LOCK)?;
    let _publication = try_hold(store, PUBLISH_LOCK)?;
    let loose = store_io::loose_object_names(&store.root).map_err(store_error)?;
    let reachable = reachable(&loose)?;
    let swept = loose
        .iter()
        .filter(|name| !reachable.contains(*name))
        .count();
    sweep_staging(store)?;
    let outcome = store_io::repack(&store.root, &reachable, owner).map_err(store_error)?;
    Ok((outcome, swept))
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
///
/// A record whose payload is not what its kind says is refused before a byte is
/// written.
pub fn publish(store: &Store, kind: ObjectKind, payload: &[u8], owner: &str) -> Result<String> {
    validate_payload(kind, payload).map_err(|detail| {
        error(
            OutcomeCode::StoreIntegrity,
            format!("this is not a valid {} object: {detail}", kind.as_wire()),
        )
    })?;
    store_io::publish_object(&store.root, kind, payload, owner).map_err(store_error)
}

/// Move HEAD forward only from the value the caller observed.
///
/// The compare-and-swap is the tracked file's, with the decision table behind
/// it, and it is the whole of the pointer move.
pub fn compare_and_set_head(store: &Store, expected: Option<&str>, next: &str) -> Result<()> {
    store_io::compare_and_set_head_probed(&store.root, expected, next, &process_is_alive)
        .map_err(store_error)
}

/// Take a lock, mapping a live holder to `lock-contended` and stealing the lock
/// of a holder whose process is gone.
///
/// No lock here holds an invariant a dead holder could corrupt: what each guards
/// is staged and linked or renamed into place, and a commit that died between its
/// pointer move and its installs left a marker the next writer rolls forward. So
/// asking whether the writer is still running decides no semantic outcome, only
/// whether a dead lock is a wedge, and it must not be one. The probe is the pid
/// alone, so two containers sharing one workspace in separate pid namespaces
/// cannot see each other's writers.
pub fn take_lock(store: &Store, name: &str) -> Result<LockGuard> {
    acquire(store, name, &process_is_alive)
}

thread_local! {
    static PUBLISHING: RefCell<BTreeSet<PathBuf>> = const { RefCell::new(BTreeSet::new()) };
}

/// A lock held until the value is dropped.
pub struct Held {
    guard: Option<LockGuard>,
    publishing: Option<PathBuf>,
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(root) = self.publishing.take() {
            PUBLISHING.with(|held| held.borrow_mut().remove(&root));
        }
        if let Some(guard) = self.guard.take() {
            let _ = store_io::release_lock(guard);
        }
    }
}

/// Keep every sweep and repack off the store while objects this writer
/// published, or an index it is rewriting, are not yet named.
///
/// A second writer waits its turn rather than failing, so two writers never
/// read one index and each write it without the other's entry. The wait is
/// bounded, and a holder that never lets go is reported as `lock-contended`.
/// A thread that already holds it gets a second hold that releases nothing, so a
/// writer may call another without waiting on itself.
pub fn hold_publication(store: &Store) -> Result<Held> {
    if PUBLISHING.with(|held| held.borrow().contains(&store.root)) {
        return Ok(Held {
            guard: None,
            publishing: None,
        });
    }
    let mut held = wait_for(store, PUBLISH_LOCK)?;
    PUBLISHING.with(|set| set.borrow_mut().insert(store.root.clone()));
    held.publishing = Some(store.root.clone());
    Ok(held)
}

/// The two locks a sweeping gc holds: the object layout, refused at once while
/// another rewrite has it, and publication, waited for so a commit in flight
/// finishes first.
pub fn hold_for_sweep(store: &Store) -> Result<[Held; 2]> {
    Ok([
        try_hold(store, OBJECTS_LOCK)?,
        wait_for(store, PUBLISH_LOCK)?,
    ])
}

fn try_hold(store: &Store, name: &str) -> Result<Held> {
    take_lock(store, name).map(|guard| Held {
        guard: Some(guard),
        publishing: None,
    })
}

fn wait_for(store: &Store, name: &str) -> Result<Held> {
    for _ in 1..LOCK_ATTEMPTS {
        match try_hold(store, name) {
            Err(err) if err.code == OutcomeCode::LockContended => std::thread::sleep(LOCK_RETRY),
            other => return other,
        }
    }
    try_hold(store, name)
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

/// Install bytes at a working-tree path without ever opening the file that is
/// there: a new file is staged beside it and renamed over it, so another hard
/// link to the old file keeps its own bytes. An existing file's permissions
/// carry over.
pub fn replace_output(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| io(parent, &e))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("output");
    let mut sequence = 0u32;
    let (staged, mut file) = loop {
        let staged = parent.join(format!(".{name}.{}.{sequence}.restore", std::process::id()));
        match std::fs::File::options()
            .write(true)
            .create_new(true)
            .open(&staged)
        {
            Ok(file) => break (staged, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => sequence += 1,
            Err(e) => return Err(io(&staged, &e)),
        }
    };
    let installed = file
        .write_all(bytes)
        .and_then(|()| match std::fs::symlink_metadata(path) {
            Ok(found) if found.is_file() => file.set_permissions(found.permissions()),
            _ => Ok(()),
        })
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&staged, path));
    installed.map_err(|e| {
        let _ = std::fs::remove_file(&staged);
        io(path, &e)
    })
}

/// Wrap a filesystem failure as an `io-error` outcome, naming the path.
pub fn io(path: &Path, err: &std::io::Error) -> CompilerError {
    error(OutcomeCode::IoError, format!("{}: {err}", path.display()))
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
