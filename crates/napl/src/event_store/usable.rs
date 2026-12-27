use std::fs;
use std::io;
use std::path::Path;

use super::layout::segments_dir;
use super::links::data_dir;

pub fn check(workspace: &Path) -> io::Result<()> {
    writable(&segments_dir(&data_dir(workspace)?))
}

pub fn writable(target: &Path) -> io::Result<()> {
    let mut at = target;
    let found = loop {
        match fs::metadata(at) {
            Ok(found) => break found,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                match fs::symlink_metadata(at) {
                    Ok(entry) if entry.is_symlink() => {
                        return Err(named(at, io::Error::other("is a link to nothing")));
                    }
                    Ok(_) => continue,
                    Err(_) => {}
                }
                at = at
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .ok_or_else(|| named(target, err))?;
            }
            Err(err) => return Err(named(at, err)),
        }
    };
    if !found.is_dir() {
        return Err(named(at, io::Error::from(io::ErrorKind::NotADirectory)));
    }
    permitted(at, &found, at == target).map_err(|err| named(at, err))
}

fn named(path: &Path, err: io::Error) -> io::Error {
    io::Error::new(err.kind(), format!("{}: {err}", path.display()))
}

#[cfg(unix)]
fn permitted(path: &Path, _found: &fs::Metadata, listed: bool) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    let spelled = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::other("the path holds a nul byte"))?;
    let wanted = libc::W_OK | libc::X_OK | if listed { libc::R_OK } else { 0 };
    if unsafe { libc::access(spelled.as_ptr(), wanted) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
fn permitted(_path: &Path, found: &fs::Metadata, _listed: bool) -> io::Result<()> {
    if found.permissions().readonly() {
        Err(io::Error::from(io::ErrorKind::PermissionDenied))
    } else {
        Ok(())
    }
}
