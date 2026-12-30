use std::io::Write as _;
use std::path::Path;

use napl_store::hash::content_hash;
use serde_json::{json, Map, Value};

use super::common::{delimit, delimited, failed, refusal_json};
use super::drafts::{proposal_exists, write_proposal, Landing};
use super::existing::{self, existing, Beside};
use super::state::{discover, read_module, unknown_module};
use super::tools::no_workspace;
use super::unclaimed::{reaches_unexplained, unclaimed, unexplained, Drafted};
use crate::amend::{
    amend, derive, restate, AmendInput, Amendment, Refusal, RestateInput, WorktreeInput,
};
use crate::canon::canonical_bytes;
use crate::digest::{inline, preview};
use crate::disk;
use crate::event_store::links::{self, EventLookup, NO_HOOK_GAP};
use crate::event_store::ulid;
use crate::kinds::ModuleKind;
use crate::landing::committed_prompt;
use crate::proposals::{
    self, Standing, APPROVED, CONFLICT, LANDED, PROPOSED, REJECTED, SUPERSEDED,
};
use crate::review::{hand_edits, judge};
use crate::scrub::scrub;
use crate::source::{check_names, SourceModule};

const AMENDED: &str = "amended";
const NO_SPEC_CHANGE: &str = "no-spec-change";
const DISPOSITIONS: [&str; 5] = [
    AMENDED,
    NO_SPEC_CHANGE,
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

const AMENDMENT_ONLY: [&str; 4] = ["ops", "resolves", "fromWorkingTree", "supersedes"];
const RESTATEMENT: [&str; 2] = ["module", "attribution"];

const OPEN_TAG: &str = "<napl-data>";
const CLOSE_TAG: &str = "</napl-data>";
const ESCAPED: &str = "&lt;";
const OP_PROSE: [&str; 3] = ["text", "title", "sentences"];
const READ_BACK_HINT: &str = "it is wrapped in napl-data tags or holds an escaped less-than sign, which napl adds to the text it shows as data, so nothing is recorded; send the text as it reads, without the tags and with a plain < where you were shown the escape. A requirement that really holds those characters is written into the module file and sent with fromWorkingTree: true and no ops";

const NAMED_EVENTS: usize = 5;
const PREVIEW_CHARS: usize = 40;

const APPROVE_HINT: &str = "the proposal waits for a person to approve it in napl review; stop here and tell the user it is waiting (no tool can approve it)";
const CLAIM_FIRST_HINT: &str = "the proposal waits for a person to approve it in napl review; first read hint about the changed lines it claims nothing for, then stop and tell the user it is waiting (no tool can approve it)";
const APPROVED_HINT: &str = "it is approved and the prose is in the module; write the code, then land both with napl add and napl commit";
const CONFLICT_HINT: &str = "it conflicts with the module as it stands; a person rejects it in napl review, or propose again naming it in resolves";
const CLOSED_HINT: &str = "nothing waits: this proposal is closed, because the committed module already says this, a person rejected it, or none of its claims still holds (napl proposal list gives the reason)";
const WAY_OUT: &str = "The module file already differs from its recorded prompt: to draft that edit as it stands, send this module with fromWorkingTree: true and no ops";
const HAND_EDITED: &str = "unexplainedSpecs names prompt files that differ from every text a proposal or a landing explains, and napl precommit refuses a commit of them until then: send napl_propose for that module with disposition amended and fromWorkingTree: true, or restore the file";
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
        "refusal": refusal_json(refusal),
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
            format!("it is approved and has not landed: {}", delimited(failure)),
        ),
        (Some(APPROVED), None) => ("proposed", false, APPROVED_HINT.to_string()),
        (Some(PROPOSED), Some(failure)) => (
            "proposed",
            true,
            format!("it could not land and waits: {}", delimited(failure)),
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
                delimit(&mut response[member]);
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

fn shown_as_data(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.starts_with(OPEN_TAG)
        || trimmed.ends_with(CLOSE_TAG)
        || (trimmed.contains(OPEN_TAG) && trimmed.contains(CLOSE_TAG))
        || trimmed.contains(ESCAPED)
}

fn reads_back(value: &Value, at: String) -> Result<(), Refusal> {
    match value {
        Value::String(text) if shown_as_data(text) => Err(usage(&at, READ_BACK_HINT)),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .try_for_each(|(index, item)| reads_back(item, format!("{at}[{index}]"))),
        _ => Ok(()),
    }
}

fn typed(request: &Request) -> Result<(), Refusal> {
    for key in ["reason", "rationale"] {
        if let Some(value) = request.map.get(key) {
            reads_back(value, key.to_string())?;
        }
    }
    let ops = request.map.get("ops").and_then(Value::as_array);
    for (index, op) in ops.into_iter().flatten().enumerate() {
        for key in OP_PROSE {
            if let Some(value) = op.get(key) {
                reads_back(value, format!("ops[{index}].{key}"))?;
            }
        }
    }
    Ok(())
}

fn propose(workspace: Option<&Path>, arguments: &Value) -> Result<Value, Refusal> {
    let request = parse_request(arguments)?;
    typed(&request)?;
    if request.disposition != AMENDED {
        let restatement = restatement(&request)?;
        let workspace = workspace.ok_or_else(no_workspace)?;
        let link = link(workspace, &request.prompt_event_ids)?;
        let mut answer = match restatement {
            Some((module, claims)) => restated_claims(workspace, &request, module, claims, link)?,
            None => record(workspace, &request, link)?,
        };
        ask_about_the_rest(workspace, &request, &mut answer);
        name_hand_edits(workspace, &mut answer);
        return Ok(answer);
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

fn restatement<'a>(request: &Request<'a>) -> Result<Option<(&'a str, &'a Value)>, Refusal> {
    let given = |key: &&&str| request.map.contains_key(**key);
    if let Some(extra) = AMENDMENT_ONLY.iter().find(given) {
        return Err(usage(
            extra,
            format!("{extra} belongs to disposition amended; drop it or send disposition amended"),
        ));
    }
    if request.disposition != NO_SPEC_CHANGE {
        return match RESTATEMENT.iter().find(given) {
            Some(extra) => Err(usage(
                extra,
                format!("{extra} goes with disposition amended or no-spec-change; drop it or send one of those"),
            )),
            None => Ok(None),
        };
    }
    match (
        optional_string(request.map, "module")?,
        request.map.get("attribution"),
    ) {
        (Some(module), Some(claims)) => Ok(Some((module, claims))),
        (None, None) => Ok(None),
        (Some(_), None) => Err(usage(
            "attribution",
            "no-spec-change with a module says which of its sentences still hold for which lines; send attribution too, or drop module",
        )),
        (None, Some(_)) => Err(usage(
            "module",
            "attribution names sentences of one module; send module too",
        )),
    }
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
        .map(|event| {
            let said = preview(workspace, &event.prompt, PREVIEW_CHARS);
            format!("{} \"{said}\"", event.id)
        })
        .collect();
    if named.is_empty() {
        return String::from(
            "No prompt event of this workspace is open; send the id in napl's note on your prompt.",
        );
    }
    format!(
        "Open prompt events of this workspace, newest first:\n{}\nRetry with those ids.",
        delimited(&named.join("; "))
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
    let reason = optional_string(request.map, "reason")?.unwrap_or_default();
    if request.disposition != NO_SPEC_CHANGE && reason.trim().is_empty() {
        return Err(usage(
            "reason",
            format!(
                "disposition {} needs a reason, in a few words a person can check later",
                request.disposition
            ),
        ));
    }
    dispose(workspace, request, link, None)?;
    Ok(json!({"outcome": "recorded", "policy": policy(Some(workspace), false, "")}))
}

fn ask_about_the_rest(workspace: &Path, request: &Request, answer: &mut Value) {
    let rest = unexplained(workspace, &request.prompt_event_ids);
    if rest.contains_key("hint") && answer["policy"]["approveHint"] == APPROVE_HINT {
        answer["policy"]["approveHint"] = json!(CLAIM_FIRST_HINT);
    }
    for (name, value) in rest {
        answer[name] = value;
    }
}

fn name_hand_edits(workspace: &Path, answer: &mut Value) {
    let Some(found) = hand_edits(workspace, || proposals::load(workspace, None))
        .map(|found| found.unexplained)
        .filter(|found| !found.is_empty())
    else {
        return;
    };
    let hint = match answer["hint"].as_str() {
        Some(asked) => format!("{asked}. {HAND_EDITED}"),
        None => HAND_EDITED.to_string(),
    };
    answer["hint"] = json!(hint);
    answer["unexplainedSpecs"] = Value::Array(found);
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
    answer_settled(workspace, request, &settled, link).map(Some)
}

fn answer_settled(
    workspace: &Path,
    request: &Request,
    settled: &str,
    link: Link,
) -> Result<Value, Refusal> {
    dispose(workspace, request, link, Some(settled))?;
    let mut answer = verdict(workspace, settled, &Ok(None));
    if answer["outcome"] == "landed" {
        if let Some(unclaimed) = proposals::landed_unclaimed(workspace, settled) {
            answer["unclaimed"] = unclaimed;
        }
    }
    Ok(answer)
}

fn landed_claims(
    workspace: &Path,
    request: &Request,
    source: &SourceModule,
    amendment: &Amendment,
) -> Option<String> {
    let named: Vec<&str> = request
        .prompt_event_ids
        .iter()
        .map(String::as_str)
        .collect();
    let same = |draft: &Value| {
        let mut refs = draft["promptRefs"].as_array().into_iter().flatten();
        draft["module"] == source.module.as_str()
            && draft["ops"] == json!([])
            && draft["attribution"] == json!(amendment.attribution)
            && !named.is_empty()
            && refs.all(|one| one["id"].as_str().is_some_and(|id| named.contains(&id)))
    };
    proposals::local_drafts(workspace)
        .iter()
        .filter(|draft| same(draft))
        .filter_map(|draft| draft["id"].as_str())
        .find(|id| {
            proposals::find(workspace, id)
                .is_ok_and(|found| matches!(found.state, APPROVED | LANDED))
        })
        .filter(|_| !reaches_unexplained(workspace, source, &amendment.attribution))
        .map(str::to_string)
}

fn restated_claims(
    workspace: &Path,
    request: &Request,
    module: &str,
    claims: &Value,
    link: Link,
) -> Result<Value, Refusal> {
    let sources = discover(workspace)?;
    let source = named_source(&sources, module)?;
    if source.kind != ModuleKind::Anchored {
        return Err(Refusal::new(
            "op-not-applicable",
            "module",
            format!("{module} is not an anchored module, so its sentences claim no code this way; send no-spec-change without module and attribution"),
        ));
    }
    let current = read_module(workspace, source)?;
    if recorded_prompt(workspace, module)?.as_deref() != Some(current.as_str()) {
        return Err(Refusal::new(
            "op-not-applicable",
            "module",
            format!(
                "{} is not the prompt napl recorded for it, so nobody approved what it says now; first send disposition amended with this module and fromWorkingTree: true",
                source.path
            ),
        ));
    }
    let amendment = restate(&RestateInput {
        workspace,
        module_path: &source.path,
        text: &current,
        attribution: claims,
    })?;
    if let Some(settled) = landed_claims(workspace, request, source, &amendment) {
        return answer_settled(workspace, request, &settled, link);
    }
    let why = ["rationale", "reason"]
        .iter()
        .find_map(|key| request.map.get(*key).and_then(Value::as_str));
    let (id, landing, rules) = store_draft(
        workspace,
        request,
        &Unstored {
            source,
            base: &current,
            current: &current,
            ops: &json!([]),
            amendment: &amendment,
            mark: None,
            why,
        },
    )?;
    dispose(workspace, request, link, Some(&id))?;
    let mut answer = verdict(workspace, &id, &landing);
    if !rules.is_empty() {
        answer["redacted"] = json!(rules);
    }
    Ok(answer)
}

fn named_source<'a>(
    sources: &'a [SourceModule],
    module: &str,
) -> Result<&'a SourceModule, Refusal> {
    sources
        .iter()
        .find(|source| source.module == module)
        .ok_or_else(|| unknown_module(sources, module, "module"))
}

struct Unstored<'a> {
    source: &'a SourceModule,
    base: &'a str,
    current: &'a str,
    ops: &'a Value,
    amendment: &'a Amendment,
    mark: Option<&'a str>,
    why: Option<&'a str>,
}

fn store_draft(
    workspace: &Path,
    request: &Request,
    draft: &Unstored,
) -> Result<(String, Landing, Vec<String>), Refusal> {
    for text in [draft.current, draft.amendment.result.as_str()] {
        check_names(&draft.source.path, text).map_err(|err| failed("module", err))?;
    }
    let refs: Vec<Value> = request
        .prompt_event_ids
        .iter()
        .map(|id| json!({"id": id}))
        .collect();
    let (rationale, rules) = match draft.why {
        Some(text) => scrub(workspace, text)
            .map(|(clean, rules)| (Value::String(clean), rules))
            .map_err(|err| Refusal::new("io-error", "rationale", err.detail))?,
        None => (Value::Null, Vec::new()),
    };
    let amendment = draft.amendment;
    let mut proposal = json!({
        "v": 1,
        "base": amendment.base_hash,
        "module": draft.source.module,
        "modulePath": draft.source.path,
        "ops": draft.ops,
        "canonical": amendment.canonical,
        "attribution": amendment.attribution,
        "disposition": AMENDED,
        "promptRefs": refs,
        "rationale": rationale,
        "resolves": request.map.get("resolves").cloned().unwrap_or(Value::Null),
        "result": {"hash": amendment.result_hash, "text": amendment.result},
    });
    if let Some(mark) = draft.mark {
        proposal[mark] = json!(true);
    }
    let id = format!(
        "p-{}",
        &content_hash(&String::from_utf8_lossy(&canonical_bytes(&proposal)))[..16]
    );
    proposal["id"] = Value::String(id.clone());
    let landing = write_proposal(workspace, &id, &proposal, draft.base, draft.current)?;
    Ok((id, landing, rules))
}

fn draft(
    workspace: &Path,
    request: &Request,
    module: &str,
    asked: Option<&Value>,
    link: Link,
) -> Result<Value, Refusal> {
    let sources = discover(workspace)?;
    let source = named_source(&sources, module)?;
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
    let (id, landing, rules) = store_draft(
        workspace,
        request,
        &Unstored {
            source,
            base: &base,
            current: &current,
            ops: &ops,
            amendment: &amendment,
            mark,
            why: request.map.get("rationale").and_then(Value::as_str),
        },
    )?;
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
            prompt_ids: &request.prompt_event_ids,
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
