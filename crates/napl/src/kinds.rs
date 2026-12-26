use std::path::Path;

use serde_json::Value;

use crate::error::{error, OutcomeCode, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleKind {
    Generated,
    Anchored,
    Spec,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landing {
    pub transition: String,
    pub head: String,
}

pub fn kind_of(_prompt_text: &str) -> Result<ModuleKind> {
    Ok(ModuleKind::Generated)
}

pub fn covers_of(_prompt_text: &str) -> Result<Vec<String>> {
    Ok(Vec::new())
}

pub fn land(
    _workspace: &Path,
    module: &str,
    _prompt_text: &str,
    _claims: &[Value],
) -> Result<Landing> {
    Err(error(
        OutcomeCode::InvalidCandidate,
        format!("this build lands no anchored or spec module, so {module:?} stays approved and unlanded"),
    ))
}
