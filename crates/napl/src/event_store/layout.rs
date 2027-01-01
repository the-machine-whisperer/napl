use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::ulid::random_bytes;

pub const SEGMENTS: &str = "segments";
pub const INDEX: &str = "index.json";
pub const LOCK: &str = "index.lock";
pub const SECRET: &str = "workspace.key";
pub const BASE_VARIABLE: &str = if cfg!(windows) {
    "LOCALAPPDATA"
} else {
    "HOME"
};

const ID_BYTES: usize = 8;
const SECRET_BYTES: usize = 32;

pub fn data_home(xdg: Option<OsString>, base: Option<OsString>) -> Option<PathBuf> {
    let absolute = |value: OsString| Some(PathBuf::from(value)).filter(|path| path.is_absolute());
    xdg.and_then(absolute)
        .or_else(|| base.and_then(absolute).map(|base| platform_data_dir(&base)))
}

#[cfg(target_os = "macos")]
fn platform_data_dir(home: &Path) -> PathBuf {
    home.join("Library").join("Application Support")
}

#[cfg(windows)]
fn platform_data_dir(local_app_data: &Path) -> PathBuf {
    local_app_data.to_path_buf()
}

#[cfg(not(any(target_os = "macos", windows)))]
fn platform_data_dir(home: &Path) -> PathBuf {
    home.join(".local").join("share")
}

pub fn workspace_id(root: &Path) -> String {
    let digest = Sha256::digest(root.as_os_str().as_encoded_bytes());
    digest[..ID_BYTES]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn workspaces_dir(data_home: &Path) -> PathBuf {
    data_home.join("napl").join("workspaces")
}

pub fn folder_records_dir(data_home: &Path) -> PathBuf {
    data_home.join("napl").join("folder-records")
}

pub fn workspace_dir(data_home: &Path, id: &str) -> PathBuf {
    workspaces_dir(data_home).join(id)
}

pub fn segments_dir(workspace: &Path) -> PathBuf {
    workspace.join(SEGMENTS)
}

#[cfg(unix)]
pub fn make_dirs(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

#[cfg(not(unix))]
pub fn make_dirs(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).create(path)
}

#[cfg(unix)]
fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    use std::os::unix::fs::OpenOptionsExt as _;
    options.mode(0o600)
}

#[cfg(not(unix))]
fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    options
}

pub fn create_private_file(path: &Path) -> io::Result<File> {
    private(OpenOptions::new().append(true).create_new(true)).open(path)
}

pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace(path, bytes, true)
}

pub fn write_private_unsynced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace(path, bytes, false)
}

fn replace(path: &Path, bytes: &[u8], synced: bool) -> io::Result<()> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let staged = path.with_file_name(format!("{name}.tmp-{}", std::process::id()));
    let _ = fs::remove_file(&staged);
    let mut file = create_private_file(&staged)?;
    let written = file
        .write_all(bytes)
        .and_then(|()| if synced { file.sync_data() } else { Ok(()) });
    match written.and_then(|()| fs::rename(&staged, path)) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&staged);
            Err(error)
        }
    }
}

pub fn ensure_workspace_key(workspace: &Path) -> io::Result<bool> {
    match create_private_file(&workspace.join(SECRET)) {
        Ok(mut file) => {
            file.write_all(&random_bytes(SECRET_BYTES))?;
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;
    use crate::event_store::test_support::scratch;

    fn os(text: &str) -> Option<OsString> {
        Some(OsString::from(text))
    }

    #[test]
    fn an_absolute_xdg_data_home_wins_over_home() {
        assert_eq!(
            data_home(os("/x/data"), os("/h")),
            Some(PathBuf::from("/x/data"))
        );
    }

    #[test]
    fn a_relative_xdg_data_home_is_ignored_for_home() {
        let found = data_home(os("relative/data"), os("/h")).unwrap();
        assert!(found.starts_with("/h"));
        assert!(found.ends_with("share") || found.ends_with("Application Support"));
    }

    #[test]
    fn nothing_absolute_means_no_data_home() {
        assert_eq!(data_home(None, None), None);
        assert_eq!(data_home(os(""), os("rel")), None);
    }

    #[test]
    fn the_workspace_dir_follows_the_c08_path() {
        let id = workspace_id(Path::new("/work/project"));
        assert_eq!(id.len(), 16);
        assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(
            workspace_dir(Path::new("/x/data"), &id),
            PathBuf::from(format!("/x/data/napl/workspaces/{id}"))
        );
        assert_ne!(id, workspace_id(Path::new("/work/other")));
        assert_eq!(id, workspace_id(Path::new("/work/project")));
    }

    #[test]
    fn created_dirs_are_0700_and_files_0600() {
        let root = scratch("layout-modes");
        let deep = root.join("a").join("b").join("c");
        make_dirs(&deep).unwrap();
        for dir in [root.join("a"), root.join("a/b"), deep.clone()] {
            assert_eq!(
                fs::metadata(dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        let file = deep.join("f");
        drop(create_private_file(&file).unwrap());
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            create_private_file(&file).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
    }

    #[test]
    fn an_atomic_write_replaces_the_file_and_leaves_no_stage() {
        let root = scratch("layout-atomic");
        let target = root.join("index.json");
        write_private_atomic(&target, b"one").unwrap();
        write_private_atomic(&target, b"two").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"two");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    fn the_workspace_key_is_created_once_with_thirty_two_bytes() {
        let root = scratch("layout-key");
        assert!(ensure_workspace_key(&root).unwrap());
        assert!(!ensure_workspace_key(&root).unwrap());
        let key = root.join(SECRET);
        assert_eq!(fs::read(&key).unwrap().len(), 32);
        assert_eq!(
            fs::metadata(&key).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
