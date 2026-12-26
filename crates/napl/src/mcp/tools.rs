use std::path::Path;

use serde_json::{json, Value};

use super::propose::napl_propose;
use super::state::napl_state;
use crate::amend::{Refusal, REFUSAL_CODES};

pub fn call_tool(workspace: Option<&Path>, name: &str, arguments: &Value) -> Option<Value> {
    match name {
        "napl_state" => Some(match napl_state(workspace, arguments) {
            Ok(state) => tool_result(state, false),
            Err(refusal) => tool_result(json!({"refusal": refusal.to_json()}), true),
        }),
        "napl_propose" => {
            if let Some(hint) = workspace.and_then(crate::requires::tool_refusal) {
                let refusal = Refusal::new("unsupported-version", "workspace", hint);
                return Some(tool_result(
                    super::propose::refused(workspace, &refusal),
                    true,
                ));
            }
            let (outcome, failed) = napl_propose(workspace, arguments);
            Some(tool_result(outcome, failed))
        }
        _ => None,
    }
}

fn tool_result(structured: Value, is_error: bool) -> Value {
    let text = String::from_utf8_lossy(&crate::canon::canonical_bytes(&structured))
        .trim_end()
        .to_string();
    json!({
        "content": [{"type": "text", "text": text}],
        "structuredContent": structured,
        "isError": is_error,
    })
}

pub fn no_workspace() -> Refusal {
    Refusal::new(
        "io-error",
        "workspace",
        "no workspace: no ancestor of the server's directory holds a .napl directory; start napl mcp inside a workspace or pass --workspace",
    )
}

fn refusal_schema() -> Value {
    json!({
        "type": "object",
        "required": ["code", "where", "hint"],
        "additionalProperties": false,
        "properties": {
            "code": {"enum": REFUSAL_CODES},
            "where": {"type": "string"},
            "hint": {"type": "string"},
        },
    })
}

fn string_list() -> Value {
    json!({"type": "array", "items": {"type": "string"}})
}

fn state_input_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "scope": {
                "type": "object",
                "additionalProperties": false,
                "properties": {"modules": string_list(), "paths": string_list()},
            },
            "depth": {"enum": ["digest", "full"]},
        },
    })
}

fn sentence_schema() -> Value {
    json!({
        "type": "object",
        "required": ["id", "ref", "text", "lines"],
        "properties": {
            "id": {"type": "string"},
            "ref": {"type": "string"},
            "text": {"type": "string"},
            "lines": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2},
        },
    })
}

fn module_schema() -> Value {
    json!({
        "type": "object",
        "required": ["name", "kind", "path", "base", "sections"],
        "properties": {
            "name": {"type": "string"},
            "kind": {"enum": ["generated", "anchored", "spec"]},
            "path": {"type": "string"},
            "base": {"type": "string"},
            "sections": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["anchor", "title", "level", "sentenceCount"],
                    "properties": {
                        "anchor": {"type": "string"},
                        "title": {"type": "string"},
                        "level": {"type": "integer"},
                        "sentenceCount": {"type": "integer"},
                        "sentences": {"type": "array", "items": sentence_schema()},
                    },
                },
            },
        },
    })
}

fn nullable_count() -> Value {
    json!({"type": ["integer", "null"]})
}

fn event_schema() -> Value {
    json!({
        "type": "object",
        "required": ["promptEventId", "preview"],
        "properties": {
            "promptEventId": {"type": "string"},
            "preview": {"type": "string"},
            "at": {"type": "string"},
            "editedPaths": string_list(),
        },
    })
}

fn gap_schema() -> Value {
    json!({
        "type": "object",
        "required": ["reason", "detail"],
        "properties": {
            "id": {"type": "string"},
            "segment": {"type": "string"},
            "reason": {"type": "string"},
            "detail": {"type": "string"},
            "at": {"type": "string"},
        },
    })
}

fn state_output_schema() -> Value {
    let state = json!({
        "type": "object",
        "required": ["head", "branch", "modules", "openProposals", "undispositioned", "drift", "captureGaps"],
        "properties": {
            "head": {"type": ["string", "null"]},
            "branch": {"type": ["string", "null"]},
            "modules": {"type": "array", "items": module_schema()},
            "openProposals": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["id", "module", "summary", "status"],
                    "properties": {
                        "id": {"type": "string"},
                        "module": {"type": "string"},
                        "summary": {"type": "string"},
                        "status": {"enum": ["proposed", "approved-unrealized", "conflict"]},
                        "promptEventIds": string_list(),
                    },
                },
            },
            "undispositioned": {"type": "array", "items": event_schema()},
            "drift": {
                "type": "object",
                "required": ["d0", "d1", "d2Open"],
                "properties": {"d0": nullable_count(), "d1": nullable_count(), "d2Open": nullable_count()},
            },
            "captureGaps": {"type": "array", "items": gap_schema()},
            "proposalsRefused": {"type": "string"},
            "omitted": {
                "type": "object",
                "properties": {"undispositioned": {"type": "integer"}, "captureGaps": {"type": "integer"}},
            },
        },
    });
    json!({"type": "object", "anyOf": [state, refused()]})
}

fn refused() -> Value {
    json!({"type": "object", "required": ["refusal"], "properties": {"refusal": refusal_schema()}})
}

fn propose_input_schema() -> Value {
    json!({
        "type": "object",
        "required": ["promptEventIds", "disposition"],
        "additionalProperties": false,
        "properties": {
            "promptEventIds": {"type": "array", "items": {"type": "string"}},
            "disposition": {"enum": ["amended", "no-spec-change", "transient", "deferred", "abandoned"]},
            "reason": {"type": "string"},
            "module": {"type": "string"},
            "ops": {"type": "array", "items": {"type": "object", "required": ["op"]}, "minItems": 1},
            "fromWorkingTree": {"type": "boolean"},
            "attribution": {
                "type": "array",
                "items": {"type": "object", "required": ["sentence", "path", "lines"]},
            },
            "rationale": {"type": "string"},
            "resolves": {"type": "string"},
        },
    })
}

fn propose_output_schema() -> Value {
    json!({
        "type": "object",
        "required": ["outcome", "policy"],
        "additionalProperties": false,
        "properties": {
            "outcome": {"enum": ["recorded", "invalid", "proposed", "landed", "conflict"]},
            "proposalId": {"type": "string"},
            "refusal": refusal_schema(),
            "agentsBlockRefused": {"type": "string"},
            "provenanceRefused": {"type": "string"},
            "redacted": string_list(),
            "unclaimed": {
                "type": "array",
                "items": {"type": "object", "required": ["path", "lines"]},
            },
            "hint": {"type": "string"},
            "attribution": {
                "type": "array",
                "items": {"type": "object", "required": ["sentence", "path", "lines"]},
            },
            "policy": {
                "type": "object",
                "required": ["mode", "needsApproval", "approveHint"],
                "additionalProperties": false,
                "properties": {
                    "mode": {"enum": ["review", "auto"]},
                    "needsApproval": {"type": "boolean"},
                    "approveHint": {"type": "string"},
                },
            },
        },
    })
}

pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "napl_state",
            "title": "Read the napl requirements state",
            "description": "List the workspace's napl modules with their sections, open proposals, undispositioned prompt events, capture gaps and drift counts. depth full adds every sentence with the id that napl_propose ops name.",
            "inputSchema": state_input_schema(),
            "outputSchema": state_output_schema(),
        },
        {
            "name": "napl_propose",
            "title": "Propose a requirements amendment or record a disposition",
            "description": "Record what a prompt meant for the requirements. promptEventIds are the captured prompt event ids, given in napl's note on each prompt and listed by napl_state; send an empty list only when no hooks are installed. disposition amended needs module and ops (add-sentence, modify-sentence, remove-sentence, add-section, rename-section, remove-section) and may carry attribution claims; napl validates them against the module as it stands and either stores a proposal, saying whether it waits for a person, or returns a refusal {code, where, hint} to repair. Other dispositions record the prompt and need no ops.",
            "inputSchema": propose_input_schema(),
            "outputSchema": propose_output_schema(),
        },
    ])
}
