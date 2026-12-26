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

pub fn write_proposal(workspace: &Path, id: &str, proposal: &Value) -> Result<(), Refusal> {
    let path = proposal["modulePath"].as_str().unwrap_or_default();
    let base = std::fs::read_to_string(workspace.join(path))
        .ok()
        .filter(|text| proposal["base"].as_str() == Some(content_hash(text).as_str()))
        .ok_or_else(|| {
            Refusal::new(
                "op-not-applicable",
                "module",
                format!("{path} changed while the amendment was drafted; read napl_state again and resend it"),
            )
        })?;
    proposals::save_draft(workspace, id, proposal, &base).map_err(|err| refusal(&err))?;
    if let Err(err) = landing::auto_land(workspace, id) {
        let _ = writeln!(
            std::io::stderr(),
            "napl mcp: proposal {id} did not land by policy and waits: {}",
            err.detail
        );
    }
    Ok(())
}

pub fn append_disposition(workspace: &Path, record: &Value) -> Result<(), Refusal> {
    proposals::append_disposition(workspace, record).map_err(|err| {
        Refusal::new(
            "io-error",
            "drafts",
            format!("the local draft area is not writable: {err}"),
        )
    })
}

pub fn proposal_exists(workspace: &Path, id: &str) -> bool {
    proposals::exists(workspace, id)
}

pub fn list_proposals(workspace: &Path) -> Vec<Value> {
    let settled: Vec<String> = proposals::load(workspace, None)
        .unwrap_or_default()
        .into_iter()
        .filter(|proposal| !proposal.is_open())
        .map(|proposal| proposal.id)
        .collect();
    proposals::local_drafts(workspace)
        .into_iter()
        .filter(|draft| !settled.iter().any(|id| draft["id"].as_str() == Some(id)))
        .collect()
}
