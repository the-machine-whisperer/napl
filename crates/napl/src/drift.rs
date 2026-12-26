use std::path::Path;

use serde_json::{json, Value};

use crate::error::Result;

pub fn report(_workspace: &Path) -> Result<Value> {
    Ok(json!({"head": null, "findings": []}))
}
