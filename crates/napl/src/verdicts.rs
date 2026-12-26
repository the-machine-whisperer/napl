use std::path::Path;

use serde_json::Value;

use crate::error::Result;

pub fn awaiting_direction(_workspace: &Path) -> Result<Vec<Value>> {
    Ok(Vec::new())
}
