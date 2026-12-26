//! What the toolchain observes about the git repository a workspace sits in.
//!
//! Two questions only, and both are answered by reading files: is this workspace
//! inside a git repository, and does that repository still carry the legacy
//! `refs/heads/napl-store`. No git library is linked and no git process is run,
//! because the store is ordinary tracked files now and nothing here needs to
//! understand a pack, an index, or a revision.

use std::path::{Path, PathBuf};

use serde_json::json;

use crate::error::{error_with, CompilerError, OutcomeCode, Result};

/// The ref a workspace migrated to the side-ref layout left behind.
pub const LEGACY_STORE_REF: &str = "refs/heads/napl-store";

/// The nearest ancestor of `start`, itself included, that carries a `.git`
/// entry: a directory in an ordinary checkout, a file in a linked worktree.
pub fn enclosing_repository(start: &Path) -> Option<PathBuf> {
    let mut here = Some(start);
    while let Some(directory) = here {
        if directory.join(".git").exists() {
            return Some(directory.to_path_buf());
        }
        here = directory.parent();
    }
    None
}

/// The directory a repository keeps its refs in, following the two indirections
/// git writes as plain text.
///
/// A linked worktree's `.git` is a file holding `gitdir: <path>`, and that
/// directory holds a `commondir` file naming the repository every worktree
/// shares. Refs live in the common directory, so a worktree and its parent
/// checkout answer the legacy question identically, which is the only reason
/// this walks the indirections at all.
pub fn common_git_dir(start: &Path) -> Option<PathBuf> {
    let git_dir = git_dir(start)?;
    match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) => Some(resolve(&git_dir, Path::new(text.trim()))),
        Err(_) => Some(git_dir),
    }
}

/// The directory git keeps this checkout's own state in, its index included:
/// `.git` itself, or the directory a linked worktree's `.git` file names.
pub fn git_dir(start: &Path) -> Option<PathBuf> {
    let repository = enclosing_repository(start)?;
    let entry = repository.join(".git");
    if entry.is_dir() {
        return Some(entry);
    }
    let text = std::fs::read_to_string(&entry).ok()?;
    let target = text.strip_prefix("gitdir:")?.trim();
    Some(resolve(&repository, Path::new(target)))
}

/// A path git wrote, made absolute against the directory it was written in.
fn resolve(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

/// Whether the repository enclosing this workspace still carries the legacy
/// store ref, loose or packed.
///
/// Both spellings are read as text: `refs/heads/napl-store` as a file under the
/// common directory, and a `packed-refs` line whose ref name is exactly that.
/// A workspace outside a git repository has no legacy ref to carry.
pub fn has_legacy_store_ref(workspace: &Path) -> bool {
    let Some(common) = common_git_dir(workspace) else {
        return false;
    };
    if common.join(LEGACY_STORE_REF).exists() {
        return true;
    }
    let Ok(packed) = std::fs::read_to_string(common.join("packed-refs")) else {
        return false;
    };
    packed
        .lines()
        .filter(|line| !line.starts_with('#') && !line.starts_with('^'))
        .filter_map(|line| line.split_once(' '))
        .any(|(_, name)| name.trim() == LEGACY_STORE_REF)
}

/// Whether the workspace's own object directory holds anything at all.
///
/// This is what separates a legacy clone from stale wiring: the ref alone says
/// nothing, because a workspace that already performed the migration keeps the
/// ref until someone deletes it. One file under the objects root, loose or
/// packed, is enough to prove the store came home.
pub fn store_has_objects(workspace: &Path) -> bool {
    let root = workspace.join(crate::disk::STORE_DIR).join("objects");
    let mut stack = vec![root];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                return true;
            }
        }
    }
    false
}

/// Refuse a workspace whose repository still carries the legacy store ref, and
/// hand back the road out of it.
///
/// The refusal writes nothing, and which refusal it is depends on one further
/// observation. A ref beside an empty object directory is a legacy clone whose
/// objects are still on the branch, so the refusal is the whole migration. The
/// same ref beside a store that already holds objects is only stale wiring, and
/// saying "migrate" there would ask a reader to re-import what they already
/// have; the refusal is the one step that is actually left, deleting the ref.
pub fn guard_legacy_store_ref(workspace: &Path) -> Result<()> {
    if !has_legacy_store_ref(workspace) {
        return Ok(());
    }
    Err(if store_has_objects(workspace) {
        stale_store_ref_refusal()
    } else {
        legacy_store_ref_refusal()
    })
}

/// The refusal a legacy clone gets, naming every step of the road back.
pub fn legacy_store_ref_refusal() -> CompilerError {
    error_with(
        OutcomeCode::MappingIntegrity,
        format!(
            "this repository still carries {LEGACY_STORE_REF}, the retired side-ref store, and its objects have not come home yet: {LEGACY_STORE_REF_RECIPE}"
        ),
        json!({
            "legacyStoreRef": {
                "commands": LEGACY_STORE_REF_COMMANDS,
                "recipe": LEGACY_STORE_REF_RECIPE,
                "ref": LEGACY_STORE_REF,
                "state": "objects-still-on-the-branch",
            },
        }),
    )
}

/// The refusal stale wiring gets: the objects are already here, so the only part
/// of the old layout still standing is the ref itself.
pub fn stale_store_ref_refusal() -> CompilerError {
    error_with(
        OutcomeCode::MappingIntegrity,
        format!(
            "this repository still carries {LEGACY_STORE_REF}, but this workspace's store already holds its objects, so the ref is stale wiring and nothing needs migrating: {STALE_STORE_REF_RECIPE}"
        ),
        json!({
            "legacyStoreRef": {
                "commands": STALE_STORE_REF_COMMANDS,
                "recipe": STALE_STORE_REF_RECIPE,
                "ref": LEGACY_STORE_REF,
                "state": "objects-already-in-the-working-tree",
            },
        }),
    )
}

/// The road back from the side-ref layout, in the order the reader runs it.
pub const LEGACY_STORE_REF_RECIPE: &str = "create the objects directory, check out the store branch's tree into it, commit it on the code branch, and delete the ref locally and on every remote after lifting any delete protection the old teaching installed";

/// The exact commands the recipe names, in the order it names them.
pub const LEGACY_STORE_REF_COMMANDS: &[&str] = &[
    "mkdir -p .napl/store/objects",
    "git archive refs/heads/napl-store | tar -x -C .napl/store/objects",
    "git add .napl/store/objects && git commit -m 'the store comes home'",
    "git branch -D napl-store && git push origin --delete napl-store",
];

/// What is left to do when the objects are already here.
pub const STALE_STORE_REF_RECIPE: &str = "delete the ref locally and on every remote, after lifting any delete protection the old teaching installed, and nothing else";

/// The one step, spelled out.
pub const STALE_STORE_REF_COMMANDS: &[&str] =
    &["git branch -D napl-store && git push origin --delete napl-store"];
