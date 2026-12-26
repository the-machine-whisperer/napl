use std::path::{Component, Path, PathBuf};

use crate::disk;
use crate::error::Result;

pub fn contained(root: &Path, relative: &str) -> bool {
    let relative = Path::new(relative);
    if !relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return false;
    }
    let Ok(base) = std::fs::canonicalize(root) else {
        return false;
    };
    let mut probe = root.join(relative);
    loop {
        if let Ok(real) = std::fs::canonicalize(&probe) {
            return real.starts_with(&base);
        }
        if std::fs::symlink_metadata(&probe).is_ok() || !probe.pop() {
            return false;
        }
    }
}

pub fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(cause) => Err(disk::io(path, &cause)),
    }
}

pub fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|cause| disk::io(parent, &cause))?;
    }
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let staged: PathBuf = target.with_file_name(format!(".{name}.napl-{}", std::process::id()));
    let permissions = std::fs::metadata(&target)
        .ok()
        .map(|meta| meta.permissions());
    let written = std::fs::write(&staged, bytes)
        .and_then(|()| match permissions {
            Some(permissions) => std::fs::set_permissions(&staged, permissions),
            None => Ok(()),
        })
        .and_then(|()| std::fs::rename(&staged, &target));
    written.map_err(|cause| {
        let _ = std::fs::remove_file(&staged);
        disk::io(&target, &cause)
    })
}

pub fn delete(path: &Path) -> Result<()> {
    std::fs::remove_file(path).map_err(|cause| disk::io(path, &cause))
}
