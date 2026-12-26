use std::path::Path;

use crate::error::Result;

pub fn refresh(_workspace: &Path) -> Result<bool> {
    Ok(false)
}
