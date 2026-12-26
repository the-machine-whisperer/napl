use std::io::Write as _;
use std::path::Path;

use napl_store::hash::content_hash;
use serde_json::{json, Map, Value};

use super::drafts::{proposal_exists, write_proposal, Landing};
use super::existing::{self, existing, Beside};
use super::state::{discover, read_module, unknown_module};
use super::tools::no_workspace;
use super::unclaimed::{unclaimed, Drafted};
use crate::amend::{amend, AmendInput, Refusal};
use crate::canon::canonical_bytes;
use crate::digest::inline;
use crate::event_store::links::{self, EventLookup, NO_HOOK_GAP};
use crate::event_store::ulid;
use crate::proposals::{self, APPROVED, CONFLICT, LANDED, PROPOSED, REJECTED, SUPERSEDED};
use crate::review::judge;
use crate::scrub::scrub;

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

const NAMED_EVENTS: usize = 5;
const PREVIEW_CHARS: usize = 40;

const APPROVE_HINT: &str = "the proposal waits for a person to approve it in napl review; stop here and tell the user it is waiting (no tool can approve it)";
const CLAIM_FIRST_HINT: &str = "the proposal waits for a person to approve it in napl review; first read hint about the changed lines it claims nothing for, then stop and tell the user it is waiting (no tool can approve it)";
const APPROVED_HINT: &str = "it is approved and the prose is in the module; write the code, then land both with napl add and napl commit";
const CONFLICT_HINT: &str = "it conflicts with the module as it stands; a person rejects it in napl review, or propose again naming it in resolves";
const CLOSED_HINT: &str =
    "nothing waits: the committed module already says this, or the proposal is closed";
const CHECK_FIRST: &str =
    "first check existing against your new sentence and follow existingHint if one contradicts or repeats it; then ";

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
    let (answer, failed) = match propose(workspace, arguments) {
        Ok(outcome) => (outcome, false),
        Err(refusal) => (refused(workspace, &refusal), true),
    };
    if let Some(workspace) = workspace {
        count_attempt(workspace, arguments, &answer);
    }
    (answer, failed)
}

fn count_attempt(workspace: &Path, arguments: &Value, answer: &Value) {
    let Some(outcome) = answer["outcome"].as_str() else {
        return;
    };
    if arguments["disposition"].as_str() != Some("amended") {
        return;
    }
    let events: Vec<String> = arguments["promptEventIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|id| ulid::is_valid(id))
        .map(str::to_string)
        .collect();
    let counted = links::record_attempt(
        workspace,
        &events,
        arguments["module"].as_str(),
        outcome,
        answer["proposalId"].as_str(),
    );
    if let Err(err) = counted {
        let _ = writeln!(
            std::io::stderr(),
            "napl mcp: the proposal attempt is not counted: {err}"
        );
    }
}

pub fn refused(workspace: Option<&Path>, refusal: &Refusal) -> Value {
    json!({
        "outcome": "invalid",
        "refusal": refusal.to_json(),
        "policy": policy(workspace, false, ""),
    })
}

fn policy(workspace: Option<&Path>, needs_approval: bool, hint: &str) -> Value {
    let auto = workspace.is_some_and(|workspace| judge(workspace).is_ok_and(|judge| judge.auto));
    json!({
        "mode": if auto { "auto" } else { "review" },
        "needsApproval": needs_approval,
        "approveHint": hint,
    })
}

fn verdict(workspace: &Path, id: &str, landing: &Landing) -> Value {
    let failure = landing.as_ref().err();
    let state = proposals::list(workspace)
        .ok()
        .and_then(|views| views.into_iter().find(|view| view.id == id))
        .map(|view| view.state);
    let (outcome, needs_approval, hint) = match (state, failure) {
        (Some(LANDED), _) => ("landed", false, String::new()),
        (Some(APPROVED), Some(failure)) => (
            "proposed",
            false,
            format!("it is approved and has not landed: {failure}"),
        ),
        (Some(APPROVED), None) => ("proposed", false, APPROVED_HINT.to_string()),
        (Some(PROPOSED), Some(failure)) => (
            "proposed",
            true,
            format!("it could not land and waits: {failure}"),
        ),
        (Some(CONFLICT), _) => ("conflict", true, CONFLICT_HINT.to_string()),
        (Some(SUPERSEDED | REJECTED), _) => ("proposed", false, CLOSED_HINT.to_string()),
        _ => ("proposed", true, APPROVE_HINT.to_string()),
    };
    let mut response = json!({
        "outcome": outcome,
        "proposalId": id,
        "policy": policy(Some(workspace), needs_approval, &hint),
    });
    if let Ok(Some(done)) = landing {
        for member in ["agentsBlockRefused", "provenanceRefused"] {
            if let Some(detail) = done.get(member) {
                response[member] = detail.clone();
            }
        }
    }
    response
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
    dispose(workspace, request, link, None)?;
    Ok(json!({"outcome": "recorded", "policy": policy(Some(workspace), false, "")}))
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
    if let Some(settled) =
        proposals::restated_settled(workspace, module, ops, &request.prompt_event_ids)
    {
        dispose(workspace, request, link, Some(&settled))?;
        return Ok(verdict(workspace, &settled, &Ok(None)));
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
    let (rationale, rules) = match request.map.get("rationale").and_then(Value::as_str) {
        Some(text) => scrub(workspace, text)
            .map(|(clean, rules)| (Value::String(clean), rules))
            .map_err(|err| Refusal::new("io-error", "rationale", err.detail))?,
        None => (Value::Null, Vec::new()),
    };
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
        "rationale": rationale,
        "resolves": request.map.get("resolves").cloned().unwrap_or(Value::Null),
        "result": {"hash": amendment.result_hash, "text": amendment.result},
    });
    let id = format!(
        "p-{}",
        &content_hash(&String::from_utf8_lossy(&canonical_bytes(&proposal)))[..16]
    );
    proposal["id"] = Value::String(id.clone());
    let landing = write_proposal(workspace, &id, &proposal)?;
    dispose(workspace, request, link, Some(&id))?;
    let mut response = verdict(workspace, &id, &landing);
    if !rules.is_empty() {
        response["redacted"] = json!(rules);
    }
    let current = read_module(workspace, source).unwrap_or_else(|_| base.clone());
    let beside = if response["outcome"] == "conflict" {
        Vec::new()
    } else {
        existing(&Beside {
            module,
            path: &source.path,
            base: &base,
            current: &current,
            ops,
        })
    };
    if !beside.is_empty() {
        response["existing"] = json!(beside);
        response["existingHint"] = json!(existing::HINT);
    }
    if response["outcome"] == "proposed" && response["policy"]["needsApproval"] == true {
        let drafted = Drafted {
            workspace,
            source,
            base: &base,
            result: &amendment.result,
            ops,
            attribution: &amendment.attribution,
            prompt_ids: &request.prompt_event_ids,
            proposal: &id,
        };
        if let Some(Value::Object(members)) = unclaimed(&drafted) {
            for (name, value) in members {
                response[name] = value;
            }
            if response["policy"]["approveHint"] == APPROVE_HINT {
                response["policy"]["approveHint"] = json!(CLAIM_FIRST_HINT);
            }
        }
    }
    if response["policy"]["needsApproval"] == true && response.get("existing").is_some() {
        let hint = response["policy"]["approveHint"]
            .as_str()
            .unwrap_or_default();
        response["policy"]["approveHint"] = json!(format!("{CHECK_FIRST}{hint}"));
    }
    Ok(response)
}
