use std::path::Path;

use crate::error::Result;

pub fn scrub(_workspace: &Path, text: &str) -> Result<(String, Vec<String>)> {
    Ok((text.to_string(), Vec::new()))
}
