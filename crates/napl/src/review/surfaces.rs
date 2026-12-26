use std::path::Path;

use serde_json::Value;

use crate::error::{error, OutcomeCode, Result};

pub fn decide(_workspace: &Path, _proposal: &str, _approve: bool, _surface: &str) -> Result<Value> {
    Err(error(
        OutcomeCode::InvalidCandidate,
        "review-refused: no editor approval surface is built into this binary",
    ))
}
