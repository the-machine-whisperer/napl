use std::io::Read as _;
use std::path::Path;

use serde_json::json;

use super::decisions::{approved_principals, list_decisions};
use super::policy::{failure_json, load_policy_file, POLICY_FILE};
use super::{emit, refusal_body, FINDINGS_EXIT};
use crate::cli::{resolve_workspace, CliResult};
use crate::error::{error, OutcomeCode, Result};

fn staged_paths() -> Result<Vec<String>> {
    let mut raw = String::new();
    std::io::stdin()
        .read_to_string(&mut raw)
        .map_err(|err| error(OutcomeCode::IoError, format!("the staged path list is unreadable: {err}")))?;
    Ok(raw
        .lines()
        .map(|line| line.trim().trim_start_matches("./").to_string())
        .filter(|line| !line.is_empty())
        .collect())
}

pub fn run_precommit(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let paths = staged_paths()?;
    let unchanged = json!({"v": 1, "outcome": "success", "checked": paths.len()});
    if !paths.iter().any(|path| path == POLICY_FILE) {
        return Ok(emit(&unchanged, 0));
    }
    let hash = match load_policy_file(&workspace) {
        Ok((_, hash)) => hash,
        Err(failure) => return Ok(emit(&failure_json(&failure, "working-tree"), failure.exit_code)),
    };
    let Some(hash) = hash else {
        return Ok(emit(&unchanged, 0));
    };
    if approved_principals(&list_decisions(&workspace), "policy", &hash).is_empty() {
        return Ok(emit(
            &refusal_body(
                "policy-changed-undecided",
                "policy-decision-absent",
                "the policy file changed and no person has approved it in napl review; run napl review, then commit again",
                FINDINGS_EXIT,
            ),
            FINDINGS_EXIT,
        ));
    }
    Ok(emit(&unchanged, 0))
}
