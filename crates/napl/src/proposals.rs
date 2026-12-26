use std::path::Path;

use crate::error::Result;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposalView {
    pub id: String,
    pub module: String,
    pub state: &'static str,
    pub summary: String,
    pub prompt_event_ids: Vec<String>,
}

pub fn list(_workspace: &Path) -> Result<Vec<ProposalView>> {
    Ok(Vec::new())
}
