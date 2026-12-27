use std::io::Write as _;
use std::path::Path;

use serde_json::Value;

use crate::amend::Refusal;
use crate::error::CompilerError;
use crate::{landing, proposals};
use napl_store::hash::content_hash;

fn refusal(err: &CompilerError) -> Refusal {
    Refusal::new(
        "io-error",
        "drafts",
        format!("the local draft area is not writable: {}", err.detail),
    )
}

pub type Landing = Result<Option<Value>, String>;

pub fn write_proposal(
    workspace: &Path,
    id: &str,
    proposal: &Value,
    base: &str,
    read: &str,
) -> Result<Landing, Refusal> {
    let path = proposal["modulePath"].as_str().unwrap_or_default();
    std::fs::read_to_string(workspace.join(path))
        .ok()
        .filter(|text| content_hash(text) == content_hash(read))
        .ok_or_else(|| {
            Refusal::new(
                "op-not-applicable",
                "module",
                format!("{path} changed while the amendment was drafted; read napl_state again and resend it"),
            )
        })?;
    proposals::save_draft(workspace, id, proposal, base).map_err(|err| refusal(&err))?;
    if proposal["beyondOps"] == true {
        return Ok(Ok(None));
    }
    Ok(landing::auto_land(workspace, id).map_err(|err| {
        let _ = writeln!(
            std::io::stderr(),
            "napl mcp: proposal {id} did not land by policy and waits: {}",
            err.detail
        );
        err.detail
    }))
}

pub fn proposal_exists(workspace: &Path, id: &str) -> bool {
    proposals::exists(workspace, id)
}
