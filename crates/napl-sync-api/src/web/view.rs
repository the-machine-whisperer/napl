use crate::auth::Caller;
use crate::query;
use crate::server::{object_get, refs_list, App};
use crate::wire::{unavailable, SyncError};
use napl::proposals::{APPROVED, LANDED};
use napl_store::store_hash::verify_object;
use serde_json::{json, Value};
use std::collections::BTreeSet;

const DEFAULT_BRANCHES: [&str; 2] = ["branches/main", "branches/master"];
pub const MAX_LISTED: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ref {
    pub name: String,
    pub value: String,
    pub version: i64,
}

#[derive(Debug, Clone, Default)]
pub struct Refs {
    pub branches: Vec<Ref>,
    pub proposals: Vec<Ref>,
    pub conflicts: Vec<Ref>,
}

impl Refs {
    pub fn default_branch(&self) -> Option<&str> {
        DEFAULT_BRANCHES
            .iter()
            .find_map(|name| self.branches.iter().find(|branch| branch.name == *name))
            .or_else(|| self.branches.first())
            .map(|branch| branch.name.as_str())
    }

    pub fn has_branch(&self, name: &str) -> bool {
        self.branches.iter().any(|branch| branch.name == name)
    }
}

pub struct Reader<'a> {
    pub app: &'a App,
    pub who: Caller,
    pub project: &'a str,
}

impl Reader<'_> {
    pub async fn refs(&self) -> Result<Refs, SyncError> {
        let (_, listed) = refs_list(self.app, &self.who, self.project).await?;
        let mut refs = Refs::default();
        for entry in listed["refs"].as_array().into_iter().flatten() {
            let (Some(name), Some(value)) = (entry["ref"].as_str(), entry["value"].as_str()) else {
                continue;
            };
            let found = Ref {
                name: name.to_string(),
                value: value.to_string(),
                version: entry["version"].as_i64().unwrap_or(0),
            };
            match name.split_once('/').map(|(area, _)| area) {
                Some("branches") => refs.branches.push(found),
                Some("proposals") => refs.proposals.push(found),
                Some("conflicts") => refs.conflicts.push(found),
                _ => {}
            }
        }
        Ok(refs)
    }

    async fn payload(&self, name: &str) -> Result<Vec<u8>, SyncError> {
        let bytes = object_get(self.app, &self.who, self.project, name).await?;
        verify_object(name, &bytes)
            .map(|verified| verified.payload)
            .map_err(|error| unavailable(error.to_string()))
    }

    pub async fn json(&self, name: &str) -> Result<Value, SyncError> {
        serde_json::from_slice(&self.payload(name).await?)
            .map_err(|error| unavailable(error.to_string()))
    }

    pub async fn prompt(&self, name: &str) -> Result<Option<String>, SyncError> {
        match self.payload(name).await {
            Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
            Err(error) if error.outcome == "object-absent" => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub async fn branch(&self, name: &str, base: Option<&str>) -> Result<Value, SyncError> {
        query::view(self.app, &self.who, self.project, name, base).await
    }
}

fn listed<'a>(view: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    view["document"]["state"][key]
        .as_array()
        .into_iter()
        .flatten()
}

fn state_of(proposal: &Value) -> Option<&str> {
    proposal["state"].as_str()
}

/// The proposal objects this branch judges as anything but waiting to land.
pub fn not_waiting(view: &Value) -> BTreeSet<String> {
    listed(view, "proposals")
        .filter(|proposal| state_of(proposal) != Some(APPROVED))
        .filter_map(|proposal| proposal["object"].as_str().map(str::to_string))
        .collect()
}

/// Keep the proposals a page may show, the approved and the landed, and drop
/// the note of every decision about a proposal that is not among them, so no
/// draft text reaches a page.
pub fn publish(view: &mut Value) {
    let Some(state) = view["document"]["state"].as_object_mut() else {
        return;
    };
    let mut visible = BTreeSet::new();
    if let Some(Value::Array(proposals)) = state.get_mut("proposals") {
        proposals.retain(|proposal| matches!(state_of(proposal), Some(APPROVED) | Some(LANDED)));
        visible.extend(
            proposals
                .iter()
                .filter_map(|proposal| proposal["object"].as_str().map(str::to_string)),
        );
    }
    for decision in state
        .get_mut("decisions")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        let subject = &decision["subject"];
        let hidden = subject["kind"] == json!("proposal")
            && !subject["id"]
                .as_str()
                .is_some_and(|id| visible.contains(id));
        if hidden {
            if let Some(members) = decision.as_object_mut() {
                members.remove("note");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_draft_and_what_was_said_about_it_stay_off_every_page() {
        let mut view = json!({"document": {"state": {
            "proposals": [
                {"object": "a", "state": "approved-unrealized"},
                {"object": "b", "state": "proposed", "summary": "DRAFT"},
                {"object": "c", "state": "landed"},
                {"object": "d", "state": "rejected", "summary": "DRAFT"},
            ],
            "decisions": [
                {"subject": {"kind": "proposal", "id": "b"}, "note": "DRAFT", "outcome": "rejected"},
                {"subject": {"kind": "proposal", "id": "a"}, "note": "fine"},
                {"subject": {"kind": "question", "id": "q"}, "note": "asked"},
            ],
        }}});
        assert_eq!(
            not_waiting(&view).into_iter().collect::<Vec<_>>(),
            ["b", "c", "d"]
        );
        publish(&mut view);
        assert!(!view.to_string().contains("DRAFT"), "{view}");
        assert_eq!(
            view["document"]["state"]["proposals"]
                .as_array()
                .map(Vec::len),
            Some(2)
        );
        assert_eq!(view["document"]["state"]["decisions"][1]["note"], "fine");
        assert_eq!(view["document"]["state"]["decisions"][2]["note"], "asked");
    }
}
