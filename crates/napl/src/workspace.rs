//! Workspace filesystem access: discovery, candidate scanning, install.
//!
//! Every walk sorts, skips hidden directories so the store is never mistaken for
//! source, and refuses to follow a link. Nothing here decides anything: the
//! entries a scan produces are handed to the pure compiler, which judges them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::candidate::{EntryKind, ScannedEntry};
use crate::error::{error, OutcomeCode, Result};
use crate::ignore_rules::Ignores;
use crate::paths::check_canonical_path;
use crate::source::{parse_source, SourceModule, MAX_SOURCE_BYTES, SOURCE_EXTENSION};
use napl_store::store_txn_core::{classify_path, InstallStep, PathClass};

use crate::disk::io;

/// Walk up from `start` to the nearest ancestor directory that contains a
/// `.napl` directory, and return that ancestor as the workspace root.
///
/// The search is anchored to the path handed in, never to any ambient working
/// directory: the same document resolves to the same root wherever the process
/// happens to run. A `.napl` that is a file rather than a directory does not
/// count, so the store directory alone marks a root.
pub fn find_workspace_root(start: &Path) -> Option<PathBuf> {
    let mut cursor: Option<&Path> = Some(start);
    while let Some(dir) = cursor {
        if dir.join(".napl").is_dir() {
            return Some(dir.to_path_buf());
        }
        cursor = dir.parent();
    }
    None
}

/// Resolve the workspace root a command runs against: the nearest ancestor of
/// `start` that owns a `.napl` directory, or an error when none does.
pub fn require_workspace_root(start: &Path) -> Result<PathBuf> {
    find_workspace_root(start).ok_or_else(|| {
        error(
            OutcomeCode::IoError,
            format!(
                "no workspace found: no ancestor of {} contains a .napl directory",
                start.display()
            ),
        )
    })
}

/// The workspace-relative paths of every `.napl` file under a workspace, sorted.
pub fn source_paths(root: &Path) -> Result<Vec<String>> {
    let mut files: Vec<String> = Vec::new();
    walk_sources(root, root, &mut files)?;
    files.sort();
    Ok(files)
}

/// Whether `path`, workspace-relative, is one [`source_paths`] would list,
/// judged by its name and directories so that a path not on disk answers too.
pub fn is_source_path(root: &Path, path: &str) -> bool {
    let named = Path::new(path);
    named.extension().and_then(|e| e.to_str()) == Some(SOURCE_EXTENSION)
        && !path
            .split('/')
            .any(|segment| segment.starts_with('.') || segment == "node_modules")
        && !named
            .ancestors()
            .skip(1)
            .any(|dir| !dir.as_os_str().is_empty() && root.join(dir).join(".napl").is_dir())
}

/// Whether an error says that what a walk had listed is no longer there, as
/// opposed to being there and unreadable.
pub(crate) fn vanished(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound
            | std::io::ErrorKind::NotADirectory
            | std::io::ErrorKind::IsADirectory
    )
}

/// The text of a listed file, or `None` when it has vanished since.
pub(crate) fn read_listed(full: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(full) {
        Ok(text) => Ok(Some(text)),
        Err(e) if vanished(&e) => Ok(None),
        Err(e) => Err(io(full, &e)),
    }
}

/// Discover and parse every `.napl` file under a workspace, sorted by module.
pub fn discover_sources(root: &Path) -> Result<Vec<SourceModule>> {
    discover_sources_by(root, |path| read_listed(&root.join(path)))
}

/// [`discover_sources`] with the caller's reader, so one that already holds a
/// prompt's text does not open it again.
pub(crate) fn discover_sources_by(
    root: &Path,
    mut read: impl FnMut(&str) -> Result<Option<String>>,
) -> Result<Vec<SourceModule>> {
    let files = source_paths(root)?;

    let mut modules: Vec<SourceModule> = Vec::new();
    for path in &files {
        let full = root.join(path);
        let meta = match std::fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(e) if vanished(&e) => continue,
            Err(e) => return Err(io(&full, &e)),
        };
        if meta.len() as usize > MAX_SOURCE_BYTES {
            return Err(error(
                OutcomeCode::ResourceLimit,
                format!("{path}: source exceeds {MAX_SOURCE_BYTES} bytes"),
            ));
        }
        let Some(text) = read(path)? else {
            continue;
        };
        modules.push(parse_source(path, &text)?);
    }
    modules.sort_by(|a, b| a.module.cmp(&b.module));
    Ok(modules)
}

/// Scan a candidate directory into the entries the pure compiler judges.
pub fn scan_candidate(dir: &Path) -> Result<Vec<ScannedEntry>> {
    if !dir.is_dir() {
        return Err(error(
            OutcomeCode::InvalidCandidate,
            format!("candidate {} is not a directory", dir.display()),
        ));
    }
    let mut out: Vec<ScannedEntry> = Vec::new();
    scan_into(dir, dir, &mut out)?;
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// Read the working-tree text of the paths a committed state owns.
pub fn read_working_text(root: &Path, paths: &[String]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for path in paths {
        if let Ok(text) = std::fs::read_to_string(root.join(path)) {
            out.insert(path.clone(), text);
        }
    }
    out
}

/// The text files a covers declaration matches, sorted, with their bytes.
///
/// The walk starts at each glob's literal directory, so a narrow glob never
/// reads the whole tree. A hidden entry, a link, `node_modules`, a nested
/// workspace, build-local ephemera, a path a `.gitignore` file ignores, a prompt
/// and a file holding a NUL byte are never covered: a line range means nothing in
/// the last, and the rest are not code an author describes.
pub fn covered_files(root: &Path, covers: &[String]) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut paths: BTreeSet<String> = BTreeSet::new();
    for glob in covers {
        let base = literal_base(glob);
        if base.split('/').any(|segment| segment.starts_with('.')) {
            continue;
        }
        let Some(ignores) = enter_base(root, &base)? else {
            continue;
        };
        walk_covered(root, &base, glob, &ignores, &mut paths)?;
    }
    let mut out: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for path in paths {
        let full = root.join(&path);
        let bytes = match std::fs::read(&full) {
            Ok(bytes) => bytes,
            Err(e) if vanished(&e) => continue,
            Err(e) => return Err(io(&full, &e)),
        };
        if !bytes.contains(&0) {
            out.insert(path, bytes);
        }
    }
    Ok(out)
}

/// Whether these covers globs reach `path`, a workspace-relative file or
/// directory, under the exclusions [`covered_files`] walks by. A path that does
/// not exist is read as a file, and a directory is reached when a file beneath
/// it could be covered.
pub fn covers_path(root: &Path, covers: &[String], path: &str) -> bool {
    let named = path.strip_prefix("./").unwrap_or(path);
    let trimmed = named.trim_end_matches('/');
    if covers.is_empty() || trimmed.is_empty() || trimmed.starts_with('/') {
        return false;
    }
    let directory = trimmed.len() < named.len() || root.join(trimmed).is_dir();
    let reached = covers.iter().any(|glob| {
        if directory {
            glob_reaches_into(glob, trimmed)
        } else {
            glob_matches(glob, trimmed)
        }
    });
    reached && admitted(root, trimmed, directory)
}

fn admitted(root: &Path, path: &str, directory: bool) -> bool {
    let Ok(mut ignores) = Ignores::at_root(root) else {
        return false;
    };
    let mut at = String::new();
    let mut names = path.split('/').peekable();
    while let Some(name) = names.next() {
        at = crate::paths::join_root(&at, name);
        let holds_more = directory || names.peek().is_some();
        let full = root.join(&at);
        if never_covered(name, &at)
            || full.is_symlink()
            || ignores.ignored(&at, holds_more)
            || (holds_more && (full.join(".napl").is_dir() || ignores.enter(root, &at).is_err()))
        {
            return false;
        }
    }
    directory || Path::new(path).extension().and_then(|e| e.to_str()) != Some(SOURCE_EXTENSION)
}

fn never_covered(name: &str, path: &str) -> bool {
    name.is_empty()
        || name.starts_with('.')
        || name == "node_modules"
        || classify_path(path) == PathClass::BuildLocalEphemera
}

/// The leading directory of a glob that holds no wildcard.
fn literal_base(glob: &str) -> String {
    let segments: Vec<&str> = glob.split('/').collect();
    let literal: Vec<&str> = segments[..segments.len() - 1]
        .iter()
        .take_while(|segment| !segment.contains(['*', '?']))
        .copied()
        .collect();
    literal.join("/")
}

fn enter_base(root: &Path, base: &str) -> Result<Option<Ignores>> {
    let mut ignores = Ignores::at_root(root)?;
    let mut dir = String::new();
    for name in base.split('/').filter(|name| !name.is_empty()) {
        dir = crate::paths::join_root(&dir, name);
        if name == "node_modules"
            || root.join(&dir).join(".napl").is_dir()
            || ignores.ignored(&dir, true)
        {
            return Ok(None);
        }
        ignores.enter(root, &dir)?;
    }
    Ok(Some(ignores))
}

fn walk_covered(
    root: &Path,
    dir: &str,
    glob: &str,
    ignores: &Ignores,
    out: &mut BTreeSet<String>,
) -> Result<()> {
    let full = root.join(dir);
    let entries = match std::fs::read_dir(&full) {
        Ok(entries) => entries,
        Err(e) if vanished(&e) => return Ok(()),
        Err(e) => return Err(io(&full, &e)),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if vanished(&e) => break,
            Err(e) => return Err(io(&full, &e)),
        };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let path = crate::paths::join_root(dir, &name);
        if never_covered(&name, &path) {
            continue;
        }
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(e) if vanished(&e) => continue,
            Err(e) => return Err(io(&entry.path(), &e)),
        };
        if ignores.ignored(&path, kind.is_dir()) {
            continue;
        }
        if kind.is_dir() {
            if !entry.path().join(".napl").is_dir() {
                let mut inner = ignores.clone();
                inner.enter(root, &path)?;
                walk_covered(root, &path, glob, &inner, out)?;
            }
        } else if kind.is_file()
            && Path::new(&name).extension().and_then(|e| e.to_str()) != Some(SOURCE_EXTENSION)
            && glob_matches(glob, &path)
        {
            out.insert(path);
        }
    }
    Ok(())
}

/// Whether a covers glob matches a workspace-relative path: `**` spans any
/// number of whole segments, `*` any run inside one segment, `?` one character.
pub fn glob_matches(glob: &str, path: &str) -> bool {
    let pattern: Vec<&str> = glob.split('/').collect();
    let segments: Vec<&str> = path.split('/').collect();
    segments_match(&pattern, &segments)
}

fn glob_reaches_into(glob: &str, dir: &str) -> bool {
    let pattern: Vec<&str> = glob.split('/').collect();
    let segments: Vec<&str> = dir.split('/').collect();
    segments_reach(&pattern, &segments)
}

fn segments_reach(pattern: &[&str], dir: &[&str]) -> bool {
    match (pattern.split_first(), dir.split_first()) {
        (None, _) => false,
        (Some((&"**", _)), _) | (Some(_), None) => true,
        (Some((first, rest)), Some((segment, others))) => {
            let wanted: Vec<char> = first.chars().collect();
            let given: Vec<char> = segment.chars().collect();
            segment_matches(&wanted, &given) && segments_reach(rest, others)
        }
    }
}

fn segments_match(pattern: &[&str], segments: &[&str]) -> bool {
    match pattern.split_first() {
        None => segments.is_empty(),
        Some((&"**", rest)) => {
            (0..=segments.len()).any(|skipped| segments_match(rest, &segments[skipped..]))
        }
        Some((first, rest)) => segments.split_first().is_some_and(|(segment, others)| {
            let wanted: Vec<char> = first.chars().collect();
            let given: Vec<char> = segment.chars().collect();
            segment_matches(&wanted, &given) && segments_match(rest, others)
        }),
    }
}

fn segment_matches(pattern: &[char], text: &[char]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some(('*', rest)) => (0..=text.len()).any(|taken| segment_matches(rest, &text[taken..])),
        Some(('?', rest)) => !text.is_empty() && segment_matches(rest, &text[1..]),
        Some((want, rest)) => text.first() == Some(want) && segment_matches(rest, &text[1..]),
    }
}

/// Apply one install step to the live tree.
///
/// Build-local ephemera is never installed, which is why a `target/` directory
/// in a candidate cannot reach the workspace even if it survived ingestion.
pub fn apply_step(
    root: &Path,
    step: &InstallStep,
    payload: &dyn Fn(&str) -> Result<Vec<u8>>,
) -> Result<()> {
    let path = step_path(step);
    if classify_path(path) == PathClass::BuildLocalEphemera {
        return Ok(());
    }
    let target = root.join(path);
    match step {
        InstallStep::WriteFile { hash, mode, .. } => {
            write_file(&target, &payload(hash)?)?;
            set_mode(&target, *mode)
        }
        InstallStep::WriteView { hash, .. } => write_file(&target, &payload(hash)?),
        InstallStep::SetMode { mode, .. } => set_mode(&target, *mode),
        InstallStep::DeleteFile { .. } => match std::fs::remove_file(&target) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io(&target, &e)),
        },
    }
}

/// Write bytes to a path, creating parents.
pub fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io(parent, &e))?;
    }
    std::fs::write(path, bytes).map_err(|e| io(path, &e))
}

/// The path an install step names.
pub fn step_path(step: &InstallStep) -> &str {
    match step {
        InstallStep::WriteFile { path, .. }
        | InstallStep::WriteView { path, .. }
        | InstallStep::SetMode { path, .. }
        | InstallStep::DeleteFile { path } => path,
    }
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o7777))
        .map_err(|e| io(path, &e))
}

/// Where permission bits are not the filesystem's model, a mode names nothing to
/// set, and nothing in the toolchain reads one back.
#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

fn walk_sources(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if vanished(&e) => return Ok(()),
        Err(e) => return Err(io(dir, &e)),
    };
    let mut children: Vec<PathBuf> = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => children.push(entry.path()),
            Err(e) if vanished(&e) => break,
            Err(e) => return Err(io(dir, &e)),
        }
    }
    children.sort();
    for child in children {
        visit_listed(root, &child, out)?;
    }
    Ok(())
}

fn visit_listed(root: &Path, child: &Path, out: &mut Vec<String>) -> Result<()> {
    let Some(name) = child.file_name().and_then(|n| n.to_str()) else {
        return Ok(());
    };
    if name.starts_with('.') {
        return Ok(());
    }
    let meta = match std::fs::symlink_metadata(child) {
        Ok(meta) => meta,
        Err(e) if vanished(&e) => return Ok(()),
        Err(e) => return Err(io(child, &e)),
    };
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.is_dir() {
        if name != "node_modules" && !child.join(".napl").is_dir() {
            walk_sources(root, child, out)?;
        }
    } else if meta.is_file() && child.extension().and_then(|e| e.to_str()) == Some(SOURCE_EXTENSION)
    {
        out.push(relative(root, child, OutcomeCode::MappingIntegrity)?);
    }
    Ok(())
}

fn scan_into(root: &Path, dir: &Path, out: &mut Vec<ScannedEntry>) -> Result<()> {
    let entries = std::fs::read_dir(dir).map_err(|e| io(dir, &e))?;
    let mut children: Vec<PathBuf> = Vec::new();
    for entry in entries {
        children.push(entry.map_err(|e| io(dir, &e))?.path());
    }
    children.sort();
    for child in children {
        let meta = std::fs::symlink_metadata(&child).map_err(|e| io(&child, &e))?;
        let kind = meta.file_type();
        let relative = relative(root, &child, OutcomeCode::InvalidCandidate)?;
        if kind.is_symlink() {
            out.push(ScannedEntry {
                path: relative,
                kind: EntryKind::Link,
                bytes: Vec::new(),
            });
        } else if kind.is_dir() {
            scan_into(root, &child, out)?;
        } else if kind.is_file() {
            let bytes = std::fs::read(&child).map_err(|e| io(&child, &e))?;
            out.push(ScannedEntry {
                path: relative,
                kind: EntryKind::File,
                bytes,
            });
        } else {
            out.push(ScannedEntry {
                path: relative,
                kind: EntryKind::Device,
                bytes: Vec::new(),
            });
        }
    }
    Ok(())
}

fn relative(root: &Path, path: &Path, code: OutcomeCode) -> Result<String> {
    let rest = path.strip_prefix(root).map_err(|_| {
        error(
            code,
            format!("{} escapes the root {}", path.display(), root.display()),
        )
    })?;
    let mut parts: Vec<String> = Vec::new();
    for component in rest.components() {
        match component {
            std::path::Component::Normal(os) => {
                let text = os
                    .to_str()
                    .ok_or_else(|| error(code, format!("{} is not valid UTF-8", path.display())))?;
                parts.push(text.to_string());
            }
            _ => {
                return Err(error(
                    code,
                    format!("{} contains a non-portable component", path.display()),
                ))
            }
        }
    }
    let joined = parts.join("/");
    check_canonical_path(&joined, code)?;
    Ok(joined)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_walk_listed_and_cannot_find_any_more_is_absent() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("no-such-folder");
        let mut listed = Vec::new();
        visit_listed(&root, &root.join("gone.napl"), &mut listed).unwrap();
        walk_sources(&root, &root.join("gone"), &mut listed).unwrap();
        assert!(listed.is_empty());
        assert_eq!(read_listed(&root.join("gone.napl")).unwrap(), None);
    }
}
