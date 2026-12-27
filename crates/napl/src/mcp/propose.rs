use std::io::Write as _;
use std::path::Path;

use napl_store::hash::content_hash;
use serde_json::{json, Map, Value};

use super::drafts::{proposal_exists, write_proposal, Landing};
use super::existing::{self, existing, Beside};
use super::state::{discover, read_module, unknown_module};
use super::tools::no_workspace;
use super::unclaimed::{unclaimed, Drafted};
use crate::amend::{amend, derive, AmendInput, Amendment, Refusal, WorktreeInput};
use crate::canon::canonical_bytes;
use crate::digest::inline;
use crate::disk;
use crate::event_store::links::{self, EventLookup, NO_HOOK_GAP};
use crate::event_store::ulid;
use crate::landing::committed_prompt;
use crate::proposals::{
    self, Standing, APPROVED, CONFLICT, LANDED, PROPOSED, REJECTED, SUPERSEDED,
};
use crate::review::judge;
use crate::scrub::scrub;
use crate::source::SourceModule;

const DISPOSITIONS: [&str; 5] = [
    "amended",
    "no-spec-change",
    "transient",
    "deferred",
    "abandoned",
];

const PROPOSE_KEYS: [&str; 10] = [
    "promptEventIds",
    "disposition",
    "reason",
    "module",
    "ops",
    "fromWorkingTree",
    "attribution",
    "rationale",
    "resolves",
    "supersedes",
];

const AMENDMENT_ONLY: [&str; 6] = [
    "module",
    "ops",
    "attribution",
    "resolves",
    "fromWorkingTree",
    "supersedes",
];

const NAMED_EVENTS: usize = 5;
const PREVIEW_CHARS: usize = 40;

const APPROVE_HINT: &str = "the proposal waits for a person to approve it in napl review; stop here and tell the user it is waiting (no tool can approve it)";
const CLAIM_FIRST_HINT: &str = "the proposal waits for a person to approve it in napl review; first read hint about the changed lines it claims nothing for, then stop and tell the user it is waiting (no tool can approve it)";
const APPROVED_HINT: &str = "it is approved and the prose is in the module; write the code, then land both with napl add and napl commit";
const CONFLICT_HINT: &str = "it conflicts with the module as it stands; a person rejects it in napl review, or propose again naming it in resolves";
const CLOSED_HINT: &str =
    "nothing waits: the committed module already says this, or the proposal is closed";
const WAY_OUT: &str = "The module file already differs from its recorded prompt: to draft that edit as it stands, send this module with fromWorkingTree: true and no ops";
const CHECK_FIRST: &str =
    "first check existing against your new sentence and follow existingHint if one contradicts or repeats it; then ";

struct Request<'a> {
    prompt_event_ids: Vec<String>,
    disposition: String,
    map: &'a Map<String, Value>,
}

struct Change {
    base: String,
    ops: Value,
    amendment: Amendment,
    mark: Option<&'static str>,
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
        for member in ["agentsBlockRefused", "provenanceRefused", "unclaimed"] {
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
    let from_tree = match request.map.get("fromWorkingTree") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(usage("fromWorkingTree", "fromWorkingTree is a boolean")),
    };
    let module = optional_string(request.map, "module")?
        .ok_or_else(|| usage("module", "disposition amended names the module it amends"))?;
    let ops = match (from_tree, request.map.get("ops")) {
        (true, None) => None,
        (false, Some(ops)) => Some(ops),
        (true, Some(_)) => return Err(usage(
            "ops",
            "fromWorkingTree takes the ops from what the file changes; send module and fromWorkingTree without ops",
        )),
        (false, None) => return Err(usage(
            "ops",
            "disposition amended carries the ops that state the change, or fromWorkingTree: true when the module file already states it",
        )),
    };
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

fn recorded_prompt(workspace: &Path, module: &str) -> Result<Option<String>, Refusal> {
    committed_prompt(&disk::open(workspace), module).map_err(|err| {
        Refusal::new(
            "io-error",
            "module",
            format!("the recorded prompt does not read: {}", err.detail),
        )
    })
}

fn way_out(workspace: &Path, module: &str, current: &str, mut refusal: Refusal) -> Refusal {
    if !matches!(refusal.code, "op-not-applicable" | "sentence-not-found") {
        return refusal;
    }
    let unrecorded = recorded_prompt(workspace, module)
        .ok()
        .flatten()
        .filter(|recorded| recorded != current)
        .is_some_and(|recorded| {
            proposals::approved_holding(workspace, module, &recorded, current)
                .unwrap_or_default()
                .is_empty()
        });
    if unrecorded {
        refusal.hint = format!("{}. {WAY_OUT}", refusal.hint.trim_end_matches('.'));
    }
    refusal
}

fn stated(
    workspace: &Path,
    request: &Request,
    source: &SourceModule,
    current: &str,
    ops: &Value,
) -> Result<Change, Refusal> {
    let amendment = amend(&AmendInput {
        workspace,
        module_path: &source.path,
        base: current,
        ops,
        attribution: request.map.get("attribution"),
    })
    .map_err(|refusal| way_out(workspace, &source.module, current, refusal))?;
    Ok(Change {
        base: current.to_string(),
        ops: ops.clone(),
        amendment,
        mark: None,
    })
}

fn on_disk(
    workspace: &Path,
    request: &Request,
    source: &SourceModule,
    current: &str,
) -> Result<Change, Refusal> {
    let recorded = recorded_prompt(workspace, &source.module)?;
    let derived = derive(&WorktreeInput {
        workspace,
        module_path: &source.path,
        recorded: recorded.as_deref(),
        current,
        attribution: request.map.get("attribution"),
    })?;
    Ok(Change {
        base: derived.base,
        ops: derived.ops,
        amendment: derived.amendment,
        mark: Some(if derived.replayable {
            "fromWorkingTree"
        } else {
            "beyondOps"
        }),
    })
}

fn already_approved(
    workspace: &Path,
    source: &SourceModule,
    change: &Change,
) -> Result<(), Refusal> {
    let holding = proposals::approved_holding(
        workspace,
        &source.module,
        &change.base,
        &change.amendment.result,
    )
    .unwrap_or_default();
    if holding.is_empty() {
        return Ok(());
    }
    Err(Refusal::new(
        "op-not-applicable",
        "fromWorkingTree",
        format!(
            "what {} changes is the prose of the approved proposal {}, so there is nothing to draft; write the code, then land both with napl add and napl commit",
            source.path,
            holding.join(", ")
        ),
    ))
}

fn older_named(workspace: &Path, map: &Map<String, Value>) -> Result<Vec<String>, Refusal> {
    let Some(value) = map.get("supersedes") else {
        return Ok(Vec::new());
    };
    let ids = value
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .map(|item| item.as_str().map(str::to_string))
                .collect::<Option<Vec<String>>>()
        })
        .ok_or_else(|| usage("supersedes", "supersedes is an array of proposal ids"))?;
    for (index, id) in ids.iter().enumerate() {
        let at = format!("supersedes[{index}]");
        match proposals::standing(workspace, id) {
            Ok(Standing::Open | Standing::Closed) => {}
            Ok(Standing::Unknown) => return Err(Refusal::new(
                "reference-unresolvable",
                at,
                format!("no proposal has the id {id:?}; napl_state lists the open proposals"),
            )),
            Ok(Standing::Decided) => return Err(Refusal::new(
                "op-not-applicable",
                at,
                format!("proposal {id} is approved or a person has decided on it, so no new draft supersedes it; drop it from supersedes"),
            )),
            Err(err) => return Err(Refusal::new("io-error", at, err.detail)),
        }
    }
    Ok(ids)
}

fn replace_older(workspace: &Path, id: &str, named: &[String], response: &mut Value) {
    match proposals::replace_older(workspace, id, named) {
        Ok(replaced) => {
            if !replaced.superseded.is_empty() {
                response["superseded"] = json!(replaced.superseded);
            }
            if !replaced.overlapping.is_empty() {
                response["overlapping"] = json!(replaced.overlapping);
            }
        }
        Err(err) => {
            let _ = writeln!(
                std::io::stderr(),
                "napl mcp: the drafts proposal {id} replaces are left as they are: {}",
                err.detail
            );
        }
    }
}

fn restated(
    workspace: &Path,
    request: &Request,
    module: &str,
    ops: &Value,
    link: Link,
) -> Result<Option<Value>, Refusal> {
    let Some(settled) =
        proposals::restated_settled(workspace, module, ops, &request.prompt_event_ids)
    else {
        return Ok(None);
    };
    dispose(workspace, request, link, Some(&settled))?;
    let mut answer = verdict(workspace, &settled, &Ok(None));
    if answer["outcome"] == "landed" {
        if let Some(unclaimed) = proposals::landed_unclaimed(workspace, &settled) {
            answer["unclaimed"] = unclaimed;
        }
    }
    Ok(Some(answer))
}

fn draft(
    workspace: &Path,
    request: &Request,
    module: &str,
    asked: Option<&Value>,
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
    let named = older_named(workspace, request.map)?;
    if let Some(ops) = asked {
        if let Some(answer) = restated(workspace, request, module, ops, link)? {
            return Ok(answer);
        }
    }
    let current = read_module(workspace, source)?;
    let change = match asked {
        Some(ops) => stated(workspace, request, source, &current, ops)?,
        None => on_disk(workspace, request, source, &current)?,
    };
    if asked.is_none() {
        if let Some(answer) = restated(workspace, request, module, &change.ops, link)? {
            return Ok(answer);
        }
        already_approved(workspace, source, &change)?;
    }
    let Change {
        base,
        ops,
        amendment,
        mark,
    } = change;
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
    if let Some(mark) = mark {
        proposal[mark] = json!(true);
    }
    let id = format!(
        "p-{}",
        &content_hash(&String::from_utf8_lossy(&canonical_bytes(&proposal)))[..16]
    );
    proposal["id"] = Value::String(id.clone());
    let landing = write_proposal(workspace, &id, &proposal, &base, &current)?;
    dispose(workspace, request, link, Some(&id))?;
    let mut response = verdict(workspace, &id, &landing);
    if !rules.is_empty() {
        response["redacted"] = json!(rules);
    }
    if response["outcome"] != "conflict" {
        replace_older(workspace, &id, &named, &mut response);
    }
    let after = read_module(workspace, source).unwrap_or_else(|_| current.clone());
    let beside = if response["outcome"] == "conflict" {
        Vec::new()
    } else {
        existing(&Beside {
            module,
            path: &source.path,
            base: &base,
            current: &after,
            ops: &ops,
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
            ops: &ops,
            attribution: &amendment.attribution,
            prompt_ids: &request.prompt_event_ids,
            proposal: &id,
            from_tree: asked.is_none(),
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
