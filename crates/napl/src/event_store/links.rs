use std::io;
use std::path::{Path, PathBuf};

use super::layout;

pub fn data_dir(workspace: &Path) -> io::Result<PathBuf> {
    let home = layout::data_home(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "neither XDG_DATA_HOME nor HOME names an absolute data home",
            )
        })?;
    Ok(layout::workspace_dir(
        &home,
        &layout::workspace_id(workspace),
    ))
}
