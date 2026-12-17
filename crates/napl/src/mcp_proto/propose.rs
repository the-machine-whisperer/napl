use std::path::Path;

use napl_store::hash::content_hash;
use serde_json::{json, Map, Value};

use super::drafts::{append_disposition, proposal_exists, write_proposal};
use super::state::{discover, read_module, unknown_module};
use super::tools::no_workspace;
use crate::amend_proto::{amend, AmendInput, Refusal};
use crate::canon::canonical_bytes;

const DISPOSITIONS: [&str; 5] = ["amended", "no-spec-change", "transient", "deferred", "abandoned"];

const PROPOSE_KEYS: [&str; 9] = [
    "promptEventIds",
    "disposition",
    "reason",
    "module",
    "ops",
    "fromWorkingTree",
    "attribution",
    "rationale",
    "resolves",
];

const AMENDMENT_ONLY: [&str; 5] = ["module", "ops", "attribution", "resolves", "fromWorkingTree"];

const APPROVE_HINT: &str = "the proposal waits for a person to approve it in napl review; stop here and tell the user it is waiting (approval is not part of this prototype)";

struct Request<'a> {
    prompt_event_ids: Vec<String>,
    disposition: String,
    map: &'a Map<String, Value>,
}

pub fn napl_propose(workspace: Option<&Path>, arguments: &Value) -> (Value, bool) {
    match propose(workspace, arguments) {
        Ok(outcome) => (outcome, false),
        Err(refusal) => (
            json!({
                "outcome": "invalid",
                "refusal": refusal.to_json(),
                "policy": policy(false),
            }),
            true,
        ),
    }
}

fn policy(needs_approval: bool) -> Value {
    json!({
        "mode": "review",
        "needsApproval": needs_approval,
        "approveHint": if needs_approval { APPROVE_HINT } else { "" },
    })
}

fn usage(at: &str, hint: impl Into<String>) -> Refusal {
    Refusal::new("usage", at, hint)
}

fn optional_string<'a>(map: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, Refusal> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(usage(key, format!("{key} is a string"))),
    }
}

fn parse_request(arguments: &Value) -> Result<Request<'_>, Refusal> {
    let map = arguments
        .as_object()
        .ok_or_else(|| usage("arguments", "napl_propose takes an object"))?;
    if let Some(extra) = map.keys().find(|key| !PROPOSE_KEYS.contains(&key.as_str())) {
        return Err(usage(extra, format!("napl_propose takes only {}", PROPOSE_KEYS.join(", "))));
    }
    let ids = map
        .get("promptEventIds")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<String>>())
        .filter(|ids| !ids.is_empty() && ids.iter().all(|id| !id.is_empty()))
        .filter(|ids| map["promptEventIds"].as_array().is_some_and(|items| items.len() == ids.len()))
        .ok_or_else(|| usage("promptEventIds", "promptEventIds is a non-empty array of the prompt event ids this call answers"))?;
    let disposition = optional_string(map, "disposition")?
        .filter(|value| DISPOSITIONS.contains(value))
        .ok_or_else(|| usage("disposition", format!("disposition is one of {}", DISPOSITIONS.join(", "))))?;
    for key in ["reason", "module", "rationale", "resolves"] {
        optional_string(map, key)?;
    }
    Ok(Request {
        prompt_event_ids: ids,
        disposition: disposition.to_string(),
        map,
    })
}

fn propose(workspace: Option<&Path>, arguments: &Value) -> Result<Value, Refusal> {
    let request = parse_request(arguments)?;
    if request.disposition != "amended" {
        if let Some(extra) = AMENDMENT_ONLY.iter().find(|key| request.map.contains_key(**key)) {
            return Err(usage(
                extra,
                format!("{extra} belongs to disposition amended; drop it or send disposition amended"),
            ));
        }
        let workspace = workspace.ok_or_else(no_workspace)?;
        return record(workspace, &request);
    }
    if request.map.get("fromWorkingTree").and_then(Value::as_bool) == Some(true) {
        return Err(usage(
            "fromWorkingTree",
            "this prototype drafts amendments from ops only; send module and ops",
        ));
    }
    let module = optional_string(request.map, "module")?
        .ok_or_else(|| usage("module", "disposition amended names the module it amends"))?;
    let ops = request
        .map
        .get("ops")
        .ok_or_else(|| usage("ops", "disposition amended carries the ops that state the change"))?;
    let workspace = workspace.ok_or_else(no_workspace)?;
    draft(workspace, &request, module, ops)
}

fn record(workspace: &Path, request: &Request) -> Result<Value, Refusal> {
    let mut entry = json!({
        "v": 1,
        "promptEventIds": request.prompt_event_ids,
        "disposition": request.disposition,
    });
    if let Some(reason) = request.map.get("reason") {
        entry["reason"] = reason.clone();
    }
    append_disposition(workspace, &entry)?;
    Ok(json!({"outcome": "recorded", "policy": policy(false)}))
}

fn draft(workspace: &Path, request: &Request, module: &str, ops: &Value) -> Result<Value, Refusal> {
    let sources = discover(workspace)?;
    let source = sources
        .iter()
        .find(|source| source.module == module)
        .ok_or_else(|| unknown_module(&sources, module, "module"))?;
    if let Some(resolves) = request.map.get("resolves").and_then(Value::as_str) {
        if !proposal_exists(workspace, resolves) {
            return Err(Refusal::new(
                "reference-unresolvable",
                "resolves",
                format!("no draft proposal has the id {resolves:?}; napl_state lists the open proposals"),
            ));
        }
    }
    let base = read_module(workspace, source)?;
    let amendment = amend(&AmendInput {
        workspace,
        module_path: &source.path,
        base: &base,
        ops,
        attribution: request.map.get("attribution"),
    })?;
    let refs: Vec<Value> = request.prompt_event_ids.iter().map(|id| json!({"id": id})).collect();
    let mut proposal = json!({
        "v": 1,
        "base": amendment.base_hash,
        "module": module,
        "modulePath": source.path,
        "ops": ops,
        "canonical": amendment.canonical,
        "attribution": amendment.attribution,
        "disposition": "amended",
        "promptRefs": refs,
        "rationale": request.map.get("rationale").cloned().unwrap_or(Value::Null),
        "resolves": request.map.get("resolves").cloned().unwrap_or(Value::Null),
        "result": {"hash": amendment.result_hash, "text": amendment.result},
    });
    let id = format!("p-{}", &content_hash(&String::from_utf8_lossy(&canonical_bytes(&proposal)))[..16]);
    proposal["id"] = Value::String(id.clone());
    write_proposal(workspace, &id, &proposal)?;
    append_disposition(
        workspace,
        &json!({
            "v": 1,
            "promptEventIds": request.prompt_event_ids,
            "disposition": "amended",
            "proposalId": id,
        }),
    )?;
    Ok(json!({"outcome": "proposed", "proposalId": id, "policy": policy(true)}))
}
