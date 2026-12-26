use std::collections::BTreeSet;
use std::path::Path;

use napl_redact::{load_config, redact};

use crate::error::{error, OutcomeCode, Result};
use crate::installers::env;

pub fn scrub(workspace: &Path, text: &str) -> Result<(String, Vec<String>)> {
    let mut config = load_config(workspace).map_err(|reason| {
        error(
            OutcomeCode::IoError,
            format!("the redaction config does not read, so nothing is stored: {reason}"),
        )
    })?;
    let home = env::read().home_dir();
    config.home = home
        .as_deref()
        .map(|home| home.to_string_lossy().into_owned());
    config.user = home.as_deref().and_then(|home| {
        home.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    });
    let redaction = redact(text, &config);
    let rules: BTreeSet<String> = redaction.hits.into_iter().map(|hit| hit.rule).collect();
    Ok((redaction.text, rules.into_iter().collect()))
}
