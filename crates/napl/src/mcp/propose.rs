use std::path::Path;

use napl_store::hash::content_hash;
use serde_json::{json, Map, Value};

use super::drafts::{append_disposition, proposal_exists, write_proposal};
use super::state::{discover, read_module, unknown_module};
use super::tools::no_workspace;
use crate::amend::{amend, AmendInput, Refusal};
use crate::canon::canonical_bytes;
use crate::digest::inline;
use crate::event_store::links::{self, EventLookup};

const DISPOSITIONS: [&str; 5] = [
    "amended",
    "no-spec-change",
    "transient",
    "deferred",
    "abandoned",
];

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

const AMENDMENT_ONLY: [&str; 5] = [
    "module",
    "ops",
    "attribution",
    "resolves",
    "fromWorkingTree",
];

const NO_HOOK_GAP: &str = "no-hook-events";
const NAMED_EVENTS: usize = 5;
const PREVIEW_CHARS: usize = 40;

const APPROVE_HINT: &str = "the proposal waits for a person to approve it in napl review; stop here and tell the user it is waiting (no tool can approve it)";

struct Request<'a> {
    prompt_event_ids: Vec<String>,
    disposition: String,
    map: &'a Map<String, Value>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Link {
    Captured,
    Hookless,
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
        return Err(usage(
            extra,
            format!("napl_propose takes only {}", PROPOSE_KEYS.join(", ")),
        ));
    }
    let ids = map
        .get("promptEventIds")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .map(|item| {
                    item.as_str()
                        .filter(|id| !id.is_empty())
                        .map(str::to_string)
                })
                .collect::<Option<Vec<String>>>()
        })
        .ok_or_else(|| {
            usage(
                "promptEventIds",
                "promptEventIds is an array of the prompt event ids this call answers",
            )
        })?;
    let disposition = optional_string(map, "disposition")?
        .filter(|value| DISPOSITIONS.contains(value))
        .ok_or_else(|| {
            usage(
                "disposition",
                format!("disposition is one of {}", DISPOSITIONS.join(", ")),
            )
        })?;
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
        if let Some(extra) = AMENDMENT_ONLY
            .iter()
            .find(|key| request.map.contains_key(**key))
        {
            return Err(usage(
                extra,
                format!(
                    "{extra} belongs to disposition amended; drop it or send disposition amended"
                ),
            ));
        }
        let workspace = workspace.ok_or_else(no_workspace)?;
        let link = link(workspace, &request.prompt_event_ids)?;
        return record(workspace, &request, link);
    }
    if request.map.get("fromWorkingTree").and_then(Value::as_bool) == Some(true) {
        return Err(usage(
            "fromWorkingTree",
            "napl drafts amendments from ops only; send module and ops",
        ));
    }
    let module = optional_string(request.map, "module")?
        .ok_or_else(|| usage("module", "disposition amended names the module it amends"))?;
    let ops = request.map.get("ops").ok_or_else(|| {
        usage(
            "ops",
            "disposition amended carries the ops that state the change",
        )
    })?;
    let workspace = workspace.ok_or_else(no_workspace)?;
    let link = link(workspace, &request.prompt_event_ids)?;
    draft(workspace, &request, module, ops, link)
}

fn unresolvable(hint: impl Into<String>) -> Refusal {
    Refusal::new("reference-unresolvable", "promptEventIds", hint)
}

fn store_refusal(err: &std::io::Error) -> Refusal {
    Refusal::new(
        "io-error",
        "promptEventIds",
        format!("the local event store is not usable: {err}"),
    )
}

fn open_events(workspace: &Path) -> String {
    let named: Vec<String> = links::undispositioned(workspace)
        .unwrap_or_default()
        .iter()
        .rev()
        .take(NAMED_EVENTS)
        .map(|event| format!("{} \"{}\"", event.id, inline(&event.prompt, PREVIEW_CHARS)))
        .collect();
    if named.is_empty() {
        return String::from(
            "No prompt event of this workspace is open; send the id in napl's note on your prompt.",
        );
    }
    format!(
        "Open prompt events of this workspace, newest first: {}. Retry with those ids.",
        named.join("; ")
    )
}

fn link(workspace: &Path, ids: &[String]) -> Result<Link, Refusal> {
    match links::lookup(workspace, ids).map_err(|err| store_refusal(&err))? {
        EventLookup::NoStore if ids.is_empty() => Ok(Link::Hookless),
        EventLookup::NoStore => Err(unresolvable(
            "no prompt event has been captured for this workspace, so no id resolves; hooks are not installed (napl init --agent <harness>). Send an empty promptEventIds.",
        )),
        EventLookup::Known(_) if !ids.is_empty() => Ok(Link::Captured),
        EventLookup::Known(_) => Err(unresolvable(format!("name the prompt events this call answers. {}", open_events(workspace)))),
        EventLookup::Unknown(missing) => {
            let quoted: Vec<String> = missing.iter().map(|id| format!("{:?}", inline(id, PREVIEW_CHARS))).collect();
            Err(unresolvable(format!("no captured prompt event has the id {}. {}", quoted.join(", "), open_events(workspace))))
        }
    }
}

fn dispose(
    workspace: &Path,
    request: &Request,
    link: Link,
    proposal: Option<&str>,
) -> Result<(), Refusal> {
    let reason = request.map.get("reason").and_then(Value::as_str);
    links::dispose(
        workspace,
        &request.prompt_event_ids,
        &request.disposition,
        proposal,
        reason,
    )
    .map_err(|err| store_refusal(&err))?;
    if link == Link::Hookless {
        let named = proposal.map_or(String::new(), |id| format!(" for proposal {id}"));
        let detail = format!("napl_propose recorded {}{named} with no prompt event: none has been captured for this workspace", request.disposition);
        links::record_gap(workspace, NO_HOOK_GAP, &detail).map_err(|err| store_refusal(&err))?;
    }
    Ok(())
}

fn record(workspace: &Path, request: &Request, link: Link) -> Result<Value, Refusal> {
    let mut entry = json!({
        "v": 1,
        "promptEventIds": request.prompt_event_ids,
        "disposition": request.disposition,
    });
    if let Some(reason) = request.map.get("reason") {
        entry["reason"] = reason.clone();
    }
    append_disposition(workspace, &entry)?;
    dispose(workspace, request, link, None)?;
    Ok(json!({"outcome": "recorded", "policy": policy(false)}))
}

fn draft(
    workspace: &Path,
    request: &Request,
    module: &str,
    ops: &Value,
    link: Link,
) -> Result<Value, Refusal> {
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
    let refs: Vec<Value> = request
        .prompt_event_ids
        .iter()
        .map(|id| json!({"id": id}))
        .collect();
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
    let id = format!(
        "p-{}",
        &content_hash(&String::from_utf8_lossy(&canonical_bytes(&proposal)))[..16]
    );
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
    dispose(workspace, request, link, Some(&id))?;
    Ok(json!({"outcome": "proposed", "proposalId": id, "policy": policy(true)}))
}
