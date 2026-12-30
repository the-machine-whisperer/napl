use std::path::Path;

use serde_json::{json, Value};

use super::check::napl_check;
use super::common::{delimit, delimited, refusal_json};
use super::state::{discover, napl_state};
use crate::amend::Refusal;
use crate::digest::{open_proposals, state_digest};
use crate::error::OutcomeCode;
use crate::event_store::links;
use crate::interop::agents_block;
use crate::proposals;

const DIGEST: &str = "napl://state/digest";
const DRIFT: &str = "napl://drift/latest";
const AGENTS: &str = "napl://agents-block";
const MODULE: &str = "napl://module/";
const PROPOSAL: &str = "napl://proposal/";
const JSON_TYPE: &str = "application/json";
const TEXT_TYPE: &str = "text/plain";
const MARKDOWN_TYPE: &str = "text/markdown";
const OP_REFERENCES: [&str; 5] = ["op", "section", "sentence", "after", "anchor"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadFailure {
    NotFound,
    Broken(String),
}

fn resource(uri: &str, name: &str, description: &str, mime: &str) -> Value {
    json!({"uri": uri, "name": name, "description": description, "mimeType": mime})
}

pub fn module_link(module: &str) -> Value {
    json!({
        "type": "resource_link",
        "uri": format!("{MODULE}{module}"),
        "name": module,
        "mimeType": JSON_TYPE,
    })
}

pub fn module_uri(module: &str) -> String {
    format!("{MODULE}{module}")
}

pub fn digest_uri() -> &'static str {
    DIGEST
}

pub fn list(workspace: Option<&Path>) -> Value {
    let mut resources = vec![
        resource(
            DIGEST,
            "state-digest",
            "The workspace's modules, open proposals and undispositioned prompts, as data.",
            TEXT_TYPE,
        ),
        resource(
            DRIFT,
            "drift",
            "Drift findings and standing verdicts.",
            JSON_TYPE,
        ),
        resource(
            AGENTS,
            "agents-block",
            "The project state block napl keeps in AGENTS.md.",
            MARKDOWN_TYPE,
        ),
    ];
    if let Some(workspace) = workspace {
        for source in discover(workspace).unwrap_or_default() {
            resources.push(resource(
                &module_uri(&source.module),
                &source.module,
                &format!("Sections and sentences of module {}.", source.module),
                JSON_TYPE,
            ));
        }
        for proposal in open_proposals(workspace).unwrap_or_default() {
            resources.push(resource(
                &format!("{PROPOSAL}{}", proposal.id),
                &proposal.id,
                &format!("Proposal for module {}.", proposal.module),
                JSON_TYPE,
            ));
        }
    }
    json!({"resources": resources})
}

pub fn templates() -> Value {
    json!({"resourceTemplates": [
        {"uriTemplate": format!("{MODULE}{{name}}"), "name": "module", "description": "Sections and sentences of one module.", "mimeType": JSON_TYPE},
        {"uriTemplate": format!("{PROPOSAL}{{id}}"), "name": "proposal", "description": "One proposal and what it would change.", "mimeType": JSON_TYPE},
    ]})
}

fn contents(uri: &str, mime: &str, text: String) -> Value {
    json!({"contents": [{"uri": uri, "mimeType": mime, "text": text}]})
}

fn json_contents(uri: &str, value: &Value) -> Value {
    contents(
        uri,
        JSON_TYPE,
        String::from_utf8_lossy(&crate::canon::canonical_bytes(value))
            .trim_end()
            .to_string(),
    )
}

fn broken(detail: impl Into<String>) -> ReadFailure {
    ReadFailure::Broken(detail.into())
}

fn refused(refusal: &Refusal) -> ReadFailure {
    broken(refusal_json(refusal)["hint"].as_str().unwrap_or_default())
}

fn module(workspace: &Path, name: &str) -> Result<Value, ReadFailure> {
    let arguments = json!({"depth": "full", "scope": {"modules": [name]}});
    let state = napl_state(Some(workspace), &arguments).map_err(|refusal| {
        if refusal.code == "reference-unresolvable" {
            ReadFailure::NotFound
        } else {
            refused(&refusal)
        }
    })?;
    state["modules"]
        .as_array()
        .and_then(|modules| modules.first())
        .cloned()
        .ok_or(ReadFailure::NotFound)
}

fn fenced(op: &mut Value) {
    let prose = op
        .as_object_mut()
        .into_iter()
        .flatten()
        .filter(|(key, _)| !OP_REFERENCES.contains(&key.as_str()));
    for (_, value) in prose {
        match value.as_array_mut() {
            Some(items) => items.iter_mut().for_each(delimit),
            None => delimit(value),
        }
    }
}

fn proposal(workspace: &Path, id: &str) -> Result<Value, ReadFailure> {
    let found = proposals::find(workspace, id).map_err(|err| {
        if err.code == OutcomeCode::ReferenceUnresolvable {
            ReadFailure::NotFound
        } else {
            broken(delimited(&err.detail))
        }
    })?;
    let mut ops = found.draft["ops"].clone();
    ops.as_array_mut().into_iter().flatten().for_each(fenced);
    let diff = found.diff();
    let spoken = |sentences: &[String]| -> Vec<String> {
        sentences.iter().map(|one| delimited(one)).collect()
    };
    Ok(json!({
        "id": found.id,
        "module": found.module,
        "status": found.state,
        "summary": delimited(&found.summary()),
        "ops": ops,
        "removed": spoken(&diff.removed),
        "added": spoken(&diff.added),
        "promptEventIds": found.prompt_event_ids(),
    }))
}

pub fn read(workspace: Option<&Path>, uri: &str) -> Result<Value, ReadFailure> {
    let workspace = workspace.ok_or_else(|| broken("no napl workspace holds the server"))?;
    match uri {
        DIGEST => {
            let open = links::undispositioned(workspace).map_err(|err| broken(err.to_string()))?;
            Ok(contents(
                uri,
                TEXT_TYPE,
                state_digest(workspace, &open, false),
            ))
        }
        DRIFT => {
            let report =
                napl_check(Some(workspace), &json!({})).map_err(|refusal| refused(&refusal))?;
            Ok(json_contents(uri, &report))
        }
        AGENTS => {
            let block = agents_block::render(workspace, "\n")
                .map_err(|err| broken(delimited(&err.detail)))?;
            Ok(contents(uri, MARKDOWN_TYPE, block))
        }
        _ => {
            if let Some(name) = uri.strip_prefix(MODULE) {
                Ok(json_contents(uri, &module(workspace, name)?))
            } else if let Some(id) = uri.strip_prefix(PROPOSAL) {
                Ok(json_contents(uri, &proposal(workspace, id)?))
            } else {
                Err(ReadFailure::NotFound)
            }
        }
    }
}
