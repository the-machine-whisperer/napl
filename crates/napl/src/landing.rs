use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use napl_store::hash::content_hash;
use napl_store::store_linemap::align::Alignment;
use napl_store::store_linemap::fingerprint::{LineMap, Syntax};
use serde_json::{json, Map, Value};

use crate::amend::{outline, rebase, Rebase, Sentence};
use crate::claim_lines::{self, claimed_lines, Placed, Span};
use crate::disk::{self, Store};
use crate::error::{error, error_with, CompilerError, OutcomeCode, Result};
use crate::event_store::links;
use crate::interop::agents_block;
use crate::kinds::{self, lines_json, ModuleKind, Statement};
use crate::objects::{read_module_state, snapshot_states};
use crate::principal::principal;
use crate::proposals::{self, Proposal, APPROVED, CONFLICT, LANDED, PROPOSED, SUPERSEDED};
use crate::reanchor::{file_hash_hex, follow, Tracked};
use crate::receipt::Receipt;
use crate::reconcile::claims_only;
use crate::review::{auto_refusal, decision_json, judge, proposal_subject};
use crate::store_view::{get_blob, ObjectSource};
use crate::workspace::{covered_files, covers_path};

pub const MISMATCH: &str = "proposal-mismatch";
const CLAIM_REFUSAL: &str = "claim-unanchored";
pub const DROPPED_CLAIMS: &str = "droppedClaims";
pub const CLAIMS_GONE: &str = "claims-gone";

pub fn committed_prompt(store: &Store, module: &str) -> Result<Option<String>> {
    let Some(head) = store.head()? else {
        return Ok(None);
    };
    for ((_, name), state) in snapshot_states(store, &head)? {
        if name != module {
            continue;
        }
        if let Some(prompt) = read_module_state(store, &state)?.prompt {
            return Ok(String::from_utf8(get_blob(store, &prompt)?).ok());
        }
    }
    Ok(None)
}

fn in_landing_order<'a>(set: &[&'a Proposal]) -> Vec<&'a Proposal> {
    let mut keyed: Vec<(usize, &Proposal)> = set
        .iter()
        .map(|one| {
            let below = set
                .iter()
                .filter(|other| other.id != one.id && other.held_by(&one.base))
                .count();
            (below, *one)
        })
        .collect();
    keyed.sort_by(|left, right| (left.0, &left.1.id).cmp(&(right.0, &right.1.id)));
    keyed.into_iter().map(|(_, proposal)| proposal).collect()
}

pub(crate) fn fold(start: &str, set: &[&Proposal]) -> Option<String> {
    let mut text = start.to_string();
    for proposal in in_landing_order(set) {
        match rebase(
            &proposal.module_path,
            &proposal.base,
            &text,
            &proposal.result,
        ) {
            Rebase::Clean {
                text: next,
                altered: false,
            } => text = next,
            _ => return None,
        }
    }
    set.iter()
        .all(|proposal| proposal.held_by(&text))
        .then_some(text)
}

fn origin(committed: Option<&str>, set: &[&Proposal], text: &str) -> Option<String> {
    committed
        .into_iter()
        .chain(set.iter().map(|proposal| proposal.base.as_str()))
        .find(|start| fold(start, set).as_deref() == Some(text))
        .map(str::to_string)
}

pub fn link(
    store: &Store,
    workspace: &Path,
    module: &str,
    staged: Option<&[u8]>,
) -> Result<Vec<Proposal>> {
    let Some(staged) = staged else {
        return Ok(Vec::new());
    };
    let approved: Vec<Proposal> = proposals::load(workspace, Some(module))?
        .into_iter()
        .filter(|proposal| proposal.approved && !claims_only(proposal))
        .collect();
    if approved.is_empty() {
        return Ok(Vec::new());
    }
    let text = String::from_utf8_lossy(staged).into_owned();
    let committed = committed_prompt(store, module)?;
    let held: Vec<&Proposal> = approved
        .iter()
        .filter(|proposal| proposal.held_by(&text))
        .collect();
    if !held.is_empty() && origin(committed.as_deref(), &held, &text).is_some() {
        return Ok(held.into_iter().cloned().collect());
    }
    let only_conflicts = approved.iter().all(|proposal| proposal.state == CONFLICT);
    if held.is_empty() && only_conflicts && committed.as_deref() == Some(text.as_str()) {
        return Ok(Vec::new());
    }
    Err(mismatch(module, &approved, &text))
}

fn mismatch(module: &str, approved: &[Proposal], staged: &str) -> CompilerError {
    error_with(
        OutcomeCode::InvalidCandidate,
        format!(
            "the staged prompt for module {module:?} is not the approved result of any approved-unrealized proposal on it, nor of several landed together; prose beyond the approval lands through its own proposal"
        ),
        json!({
            "refusal": MISMATCH,
            "module": module,
            "approvedProposals": approved.iter().map(|proposal| proposal.id.clone()).collect::<Vec<String>>(),
            "approvedResultHashes": approved.iter().map(|proposal| content_hash(&proposal.result)).collect::<Vec<String>>(),
            "stagedPromptHash": content_hash(staged),
        }),
    )
}

pub fn name_refusal(mut payload: Value) -> Value {
    if payload["refusal"].as_str() == Some(MISMATCH) {
        payload["outcome"] = json!(MISMATCH);
    }
    payload
}

pub fn attach(mut receipt: Receipt, linked: &[Proposal]) -> Receipt {
    if let (false, Some(reported)) = (linked.is_empty(), receipt.reported.as_object_mut()) {
        reported.insert(
            "proposals".to_string(),
            linked.iter().map(Proposal::naming).collect(),
        );
    }
    receipt
}

fn provenance_of(workspace: &Path, linked: &[Proposal], transition: &str) -> Value {
    let mut refs: Vec<Value> = Vec::new();
    for proposal in linked {
        for reference in proposal.draft["promptRefs"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if !refs.contains(reference) {
                refs.push(reference.clone());
            }
        }
    }
    let harnesses: BTreeSet<&str> = refs
        .iter()
        .filter_map(|one| one["harness"].as_str())
        .collect();
    let harness = match harnesses.iter().collect::<Vec<_>>().as_slice() {
        [only] => json!(only),
        _ => Value::Null,
    };
    let decisions: BTreeSet<String> = linked.iter().flat_map(Proposal::decision_names).collect();
    let objects: BTreeSet<&String> = linked.iter().map(|proposal| &proposal.object).collect();
    json!({
        "v": 1,
        "transition": transition,
        "principal": {"local": principal(workspace).id},
        "agent": {"harness": harness},
        "promptRefs": refs,
        "proposals": objects,
        "decisions": decisions,
    })
}

fn finish(
    store: &Store,
    workspace: &Path,
    linked: &[Proposal],
    transition: &str,
    unclaimed: Option<&Value>,
) -> Result<String> {
    let provenance = proposals::write_provenance(
        store,
        transition,
        &provenance_of(workspace, linked, transition),
    )?;
    let mut ending = json!({"transition": transition, "provenance": provenance});
    if let Some(listed) = unclaimed {
        ending["unclaimed"] = listed.clone();
    }
    for proposal in linked {
        proposals::settle(workspace, proposal, LANDED, None, ending.clone())?;
    }
    Ok(provenance)
}

pub fn land(store: &Store, workspace: &Path, linked: &[Proposal], payload: &mut Value) {
    record_linked(store, workspace, linked, payload);
    agents_block::refresh_after_landing(workspace, payload);
}

fn record_linked(store: &Store, workspace: &Path, linked: &[Proposal], payload: &mut Value) {
    if linked.is_empty() {
        return;
    }
    let transition = payload["transition"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let finished = finish(store, workspace, linked, &transition, None);
    let state = if finished.is_ok() { LANDED } else { APPROVED };
    payload["proposals"] = linked
        .iter()
        .map(|proposal| {
            let mut entry = proposal.naming();
            entry["state"] = json!(state);
            entry["transition"] = json!(transition);
            entry
        })
        .collect();
    match finished {
        Ok(provenance) => payload["provenance"] = json!(provenance),
        Err(err) => payload["provenanceRefused"] = json!(err.detail),
    }
}

fn refuse(detail: String) -> CompilerError {
    error(OutcomeCode::InvalidReceipt, detail)
}

fn realized_text(
    store: &Store,
    workspace: &Path,
    proposal: &Proposal,
    current: &str,
) -> Result<String> {
    if proposal.held_by(current) {
        return Ok(current.to_string());
    }
    let siblings = proposals::load(workspace, Some(&proposal.module))?;
    let held: Vec<&Proposal> = siblings
        .iter()
        .filter(|other| other.id != proposal.id && other.approved && other.held_by(current))
        .collect();
    let committed = committed_prompt(store, &proposal.module)?;
    let start = if held.is_empty() {
        committed.filter(|text| text == current)
    } else {
        origin(committed.as_deref(), &held, current)
    };
    let mut set = held;
    set.push(proposal);
    if let Some(text) = start.and_then(|start| fold(&start, &set)) {
        return Ok(text);
    }
    match rebase(&proposal.module_path, &proposal.base, current, &proposal.result) {
        Rebase::Clean { text, .. } => Ok(text),
        Rebase::Conflict(_) => Err(refuse(format!(
            "{} changed the same text after proposal {:?} was drafted; napl proposal show {} names the sentences",
            proposal.module_path, proposal.id, proposal.id
        ))),
    }
}

fn required(workspace: &Path, id: &str) -> Result<(Proposal, String)> {
    let proposal = proposals::find(workspace, id)?;
    if proposal.state != APPROVED {
        return Err(refuse(format!(
            "proposal {id:?} is {}, and only an approved-unrealized proposal writes its prose",
            proposal.state
        )));
    }
    let current = proposal
        .current
        .clone()
        .ok_or_else(|| refuse(format!("{} is unreadable", proposal.module_path)))?;
    Ok((proposal, current))
}

pub fn realize(workspace: &Path, id: &str) -> Result<String> {
    let (proposal, current) = required(workspace, id)?;
    let text = realized_text(&disk::open(workspace), workspace, &proposal, &current)?;
    if text != current {
        let path = workspace.join(&proposal.module_path);
        let staging = path.with_extension("napl.sas-tmp");
        std::fs::write(&staging, text.as_bytes())
            .and_then(|()| std::fs::rename(&staging, &path))
            .map_err(|err| refuse(format!("{} is not writable: {err}", proposal.module_path)))?;
    }
    Ok(proposal.module_path)
}

fn moved_lines(from: &str, to: &str, first: u64, last: u64) -> Option<(u32, u32)> {
    let covered = |sentence: &&Sentence| {
        u64::from(sentence.line_end) >= first && u64::from(sentence.line_start) <= last
    };
    let (before, after) = (outline(from), outline(to));
    let hits: Vec<&Sentence> = before
        .sentences
        .iter()
        .filter(covered)
        .filter_map(|sentence| {
            after
                .sentences
                .iter()
                .find(|other| other.text == sentence.text)
        })
        .collect();
    let start = hits.iter().map(|sentence| sentence.line_start).min()?;
    let end = hits.iter().map(|sentence| sentence.line_end).max()?;
    Some((start, end))
}

fn named_lines(proposal: &Proposal, text: &str, id: &str) -> Option<(u32, u32)> {
    let replaced = proposal.draft["ops"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|op| op["op"] == "modify-sentence" && op["sentence"].as_str() == Some(id))
        .and_then(|op| op["text"].as_str())
        .map(|text| text.split_whitespace().collect::<Vec<&str>>().join(" "));
    let wanted = replaced.or_else(|| {
        outline(&proposal.base)
            .sentences
            .into_iter()
            .find(|sentence| sentence.id == id)
            .map(|sentence| sentence.text)
    })?;
    outline(text)
        .sentences
        .iter()
        .find(|sentence| sentence.text == wanted)
        .map(|sentence| (sentence.line_start, sentence.line_end))
}

fn drafted_claims(proposal: &Proposal) -> impl Iterator<Item = &Value> {
    proposal.draft["attribution"]
        .as_array()
        .into_iter()
        .flatten()
}

fn dropped_claims(proposal: &Proposal) -> Vec<Value> {
    proposal.draft[DROPPED_CLAIMS]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn not_claimed(claim: &Value, lines: Value) -> Value {
    json!({"sentence": claim["sentence"], "path": claim["path"], "lines": lines})
}

fn claim_on(proposal: &Proposal, text: &str, claim: &Value) -> Option<Value> {
    let lines = match (
        &claim["sentence"],
        claim["sentence"]["promptLines"].as_array(),
    ) {
        (Value::String(id), _) => named_lines(proposal, text, id),
        (_, Some(pair)) => moved_lines(
            &proposal.result,
            text,
            pair.first()?.as_u64()?,
            pair.get(1)?.as_u64()?,
        ),
        _ => None,
    }?;
    let mut moved = claim.clone();
    moved["sentence"] = json!({"promptLines": [lines.0, lines.1]});
    Some(moved)
}

pub fn claims_on(proposal: &Proposal, text: &str) -> (Vec<Value>, Vec<Value>) {
    let mut carried = Vec::new();
    let mut gone = dropped_claims(proposal);
    for claim in drafted_claims(proposal) {
        match claim_on(proposal, text, claim) {
            Some(moved) => carried.push(moved),
            None => gone.push(not_claimed(claim, claim["lines"].clone())),
        }
    }
    (carried, gone)
}

fn covering(statements: &[Statement], first: u32, last: u32) -> impl Iterator<Item = &Statement> {
    statements
        .iter()
        .filter(move |one| one.lines.0 <= last && first <= one.lines.1)
}

fn anchor_of(statement: &Statement) -> &str {
    statement.reference.split('/').next().unwrap_or_default()
}

fn named_sentences<'a>(
    proposal: &Proposal,
    base: &'a [Statement],
    result: &'a [Statement],
    named: &Value,
) -> Vec<(&'a str, String)> {
    let spoken = |one: &'a Statement| (anchor_of(one), one.text.clone());
    if let Some(pair) = named["promptLines"].as_array() {
        let line = |at: usize| pair.get(at).and_then(Value::as_u64).unwrap_or(0) as u32;
        return covering(result, line(0), line(1)).map(spoken).collect();
    }
    let Some(id) = named.as_str() else {
        return Vec::new();
    };
    let Some(before) = base.iter().find(|one| one.id == id) else {
        return Vec::new();
    };
    let replaced = proposal.draft["ops"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|op| op["op"] == "modify-sentence" && op["sentence"].as_str() == Some(id))
        .and_then(|op| op["text"].as_str())
        .map(|text| text.split_whitespace().collect::<Vec<&str>>().join(" "));
    vec![(
        anchor_of(before),
        replaced.unwrap_or_else(|| before.text.clone()),
    )]
}

type Named = (Value, Vec<Value>);

fn landed_claims(proposal: &Proposal, text: &str) -> Result<Vec<Named>> {
    let base = kinds::statements(&proposal.module_path, &proposal.base)?;
    let result = kinds::statements(&proposal.module_path, &proposal.result)?;
    let landed = kinds::statements(&proposal.module_path, text)?;
    let restated = |claim: &Value| -> Vec<Value> {
        named_sentences(proposal, &base, &result, &claim["sentence"])
            .into_iter()
            .filter_map(|(anchor, words)| {
                let statement = landed
                    .iter()
                    .find(|one| one.text == words && anchor_of(one) == anchor)
                    .or_else(|| landed.iter().find(|one| one.text == words))?;
                let mut one = claim.clone();
                one["sentence"] = json!(statement.id);
                Some(one)
            })
            .collect()
    };
    Ok(drafted_claims(proposal)
        .map(|claim| (claim.clone(), restated(claim)))
        .collect())
}

pub fn anchor_claims(workspace: &Path, draft: &mut Value) {
    let anchored = draft["result"]["text"]
        .as_str()
        .is_some_and(|text| matches!(kinds::kind_of(text), Ok(ModuleKind::Anchored)));
    if !anchored {
        return;
    }
    let mut anchors = Map::new();
    let mut files = Map::new();
    let mut salts = Map::new();
    let key = links::workspace_secret(workspace).ok();
    let id = draft["id"].as_str().map(str::to_string);
    let covered = draft["result"]["text"]
        .as_str()
        .and_then(|text| kinds::covers_of(text).ok())
        .and_then(|covers| covered_files(workspace, &covers).ok());
    for claim in draft["attribution"].as_array().into_iter().flatten() {
        let Some(path) = claim["path"].as_str() else {
            continue;
        };
        let absent = claim["lines"] == "file"
            && covered
                .as_ref()
                .is_some_and(|files| !files.contains_key(path));
        let (hash, prints) = if absent {
            (absent_file(), Vec::new())
        } else {
            let Ok(bytes) = std::fs::read(workspace.join(path)) else {
                continue;
            };
            let map = LineMap::from_bytes(&bytes, Syntax::of_path(path));
            (file_hash_hex(&bytes), map.prints)
        };
        if claim["lines"].is_array() || absent {
            files.insert(path.to_string(), json!(hash));
            if let (Some(key), Some(id)) = (&key, &id) {
                salts.insert(path.to_string(), json!(claim_lines::salt(key, id, path)));
            }
        }
        anchors.insert(
            path.to_string(),
            json!({"fileHash": hash, "prints": prints}),
        );
    }
    if !anchors.is_empty() {
        draft["anchors"] = Value::Object(anchors);
    }
    if !files.is_empty() {
        draft["claimFiles"] = Value::Object(files);
    }
    if !salts.is_empty() {
        draft["claimSalts"] = Value::Object(salts);
    }
}

/// The content hash a draft records for a claimed path that held no covered file
/// when it was drafted: a covered file never holds a NUL byte, so no file has it.
fn absent_file() -> String {
    file_hash_hex(b"\0")
}

/// Where a `"file"` claim drafted on a path that held no covered file stands: it
/// accounts for the removal, so it holds only while there is still nothing there.
/// `None` for every other claim.
fn placed_absent(
    draft: &Value,
    claim: &Value,
    current: &BTreeMap<String, Vec<u8>>,
) -> Option<Placed> {
    let path = claim["path"].as_str()?;
    let drafted = draft["anchors"][path]["fileHash"] == absent_file().as_str()
        || draft["claimFiles"][path] == absent_file().as_str();
    (drafted && claim["lines"] == "file").then(|| Placed {
        moved: current
            .get(path)
            .is_none_or(Vec::is_empty)
            .then(|| claim.clone())
            .into_iter()
            .collect(),
        cut: Vec::new(),
    })
}

fn unanchored(claim: &Value, why: &str) -> CompilerError {
    let lines = claimed_lines(claim).map_or_else(
        || "the whole file".to_string(),
        |(first, last)| format!("lines {first}-{last}"),
    );
    let path = claim["path"].as_str().unwrap_or_default();
    error_with(
        OutcomeCode::ReferenceUnresolvable,
        format!(
            "the claim of {lines} of {path} on sentence {} cannot be anchored: {why}; read napl_state and propose the change again",
            claim["sentence"]
        ),
        json!({"refusal": CLAIM_REFUSAL, "claim": claim}),
    )
}

fn drafted_map(proposal: &Proposal, path: &str) -> Option<LineMap> {
    let prints = serde_json::from_value(proposal.draft["anchors"][path]["prints"].clone()).ok()?;
    Some(LineMap::from_prints(Syntax::of_path(path), prints))
}

fn placed_claims(
    proposal: &Proposal,
    current: &BTreeMap<String, Vec<u8>>,
    claims: &[Value],
) -> Result<Vec<Placed>> {
    let hashes: BTreeMap<String, String> = proposal.draft["anchors"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(path, anchor)| Some((path.clone(), anchor["fileHash"].as_str()?.to_string())))
        .filter(|(_, hash)| *hash != absent_file())
        .collect();
    let load = |path: &str| {
        drafted_map(proposal, path).ok_or_else(|| {
            error(
                OutcomeCode::StoreIntegrity,
                format!("the draft holds no line fingerprints for {path}"),
            )
        })
    };
    let tracked: Vec<Tracked> = claims
        .iter()
        .map(|claim| Tracked {
            path: claim["path"].as_str().unwrap_or_default().to_string(),
            lines: claimed_lines(claim),
        })
        .collect();
    let placed = follow(&hashes, &load, current, &tracked)?.placed;
    Ok(claims
        .iter()
        .zip(tracked)
        .zip(placed)
        .map(|((claim, was), place)| {
            if let Some(placed) = placed_absent(&proposal.draft, claim, current) {
                return placed;
            }
            if !hashes.contains_key(&was.path) {
                return claim_lines::place(&proposal.draft, claim, current);
            }
            let moved = place.map(|place| {
                let mut moved = claim.clone();
                moved["path"] = json!(place.path);
                moved["lines"] = lines_json(place.lines);
                moved
            });
            Placed {
                moved: moved.into_iter().collect(),
                cut: Vec::new(),
            }
        })
        .collect())
}

pub(crate) fn placed_lines(
    proposal: &Proposal,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<Vec<(String, Option<Span>)>> {
    Ok(standing_claims(proposal, files)?
        .iter()
        .filter_map(|claim| Some((claim["path"].as_str()?.to_string(), claimed_lines(claim))))
        .collect())
}

pub(crate) fn standing_claims(
    proposal: &Proposal,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<Vec<Value>> {
    let drafted: Vec<Value> = drafted_claims(proposal).cloned().collect();
    if drafted.is_empty() {
        return Ok(drafted);
    }
    Ok(placed_claims(proposal, files, &drafted)?
        .into_iter()
        .flat_map(|one| one.moved)
        .collect())
}

/// The claims that stand, how many drafted ones are lost whole, and how many
/// lines of the others no stretch of the file holds.
pub(crate) fn reviewed_claims(
    proposal: &Proposal,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<(Vec<Value>, usize, u32)> {
    let drafted: Vec<Value> = drafted_claims(proposal).cloned().collect();
    let placed = placed_claims(proposal, files, &drafted)?;
    let lost = placed.iter().filter(|one| one.moved.is_empty()).count();
    let cut = placed
        .iter()
        .flat_map(|one| &one.cut)
        .map(|(first, last)| last - first + 1)
        .sum();
    let standing = placed.into_iter().flat_map(|one| one.moved).collect();
    Ok((standing, lost, cut))
}

fn ranged(proposal: &Proposal, claim: &Value) -> bool {
    match &claim["lines"] {
        Value::String(whole) => whole == "file",
        Value::Array(pair) => {
            pair.len() == 2
                && claimed_lines(claim).is_some_and(|(first, last)| {
                    let drafted = claim["path"]
                        .as_str()
                        .and_then(|path| drafted_map(proposal, path));
                    first >= 1
                        && first <= last
                        && drafted.is_none_or(|drafted| last as usize <= drafted.len())
                })
        }
        _ => false,
    }
}

fn single_lines(proposal: &Proposal, claim: &Value) -> Vec<Value> {
    let fingerprinted = claim["path"]
        .as_str()
        .is_some_and(|path| drafted_map(proposal, path).is_some());
    match claimed_lines(claim) {
        Some((first, last)) if fingerprinted && ranged(proposal, claim) => (first..=last)
            .map(|line| {
                let mut one = claim.clone();
                one["lines"] = lines_json(Some((line, line)));
                one
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn cut_off((first, last): Span, stands: &[bool]) -> Vec<Span> {
    let below = stands.iter().take_while(|held| !**held).count() as u32;
    let above = stands.iter().rev().take_while(|held| !**held).count() as u32;
    [
        (below > 0).then(|| (first, first + below - 1)),
        (above > 0).then(|| (last + 1 - above, last)),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn placed_in_part(
    proposal: &Proposal,
    current: &BTreeMap<String, Vec<u8>>,
    claims: &[Value],
) -> Result<Vec<Placed>> {
    let lines: Vec<Vec<Value>> = claims
        .iter()
        .map(|claim| single_lines(proposal, claim))
        .collect();
    let asked: Vec<Value> = claims
        .iter()
        .chain(lines.iter().flatten())
        .cloned()
        .collect();
    let mut answers = placed_claims(proposal, current, &asked)?.into_iter();
    let whole: Vec<Placed> = answers.by_ref().take(claims.len()).collect();
    Ok(claims
        .iter()
        .zip(lines)
        .zip(whole)
        .map(|((claim, lines), mut placed)| {
            let stands: Vec<bool> = answers
                .by_ref()
                .take(lines.len())
                .map(|one| !one.moved.is_empty())
                .collect();
            let span = claimed_lines(claim).filter(|_| !stands.is_empty());
            if let (false, Some(span)) = (placed.moved.is_empty(), span) {
                placed.cut = cut_off(span, &stands);
            }
            placed
        })
        .collect())
}

fn replacing_run(
    proposal: &Proposal,
    current: &BTreeMap<String, Vec<u8>>,
    claim: &Value,
) -> Option<(Span, Span)> {
    let path = claim["path"].as_str()?;
    let (first, last) = claimed_lines(claim)?;
    let (first, last) = (
        (first as usize).checked_sub(1)?,
        (last as usize).checked_sub(1)?,
    );
    let now = LineMap::from_bytes(current.get(path)?, Syntax::of_path(path));
    let change = Alignment::between(&drafted_map(proposal, path)?, &now)
        .changes
        .into_iter()
        .find(|change| change.old <= first && last < change.old + change.old_len)?;
    let top = change.new_len.checked_sub(1)?;
    let stood = |line: usize| (change.new + (line - change.old).min(top) + 1) as u32;
    Some((
        (change.new as u32 + 1, (change.new + change.new_len) as u32),
        (stood(first), stood(last)),
    ))
}

fn latest_prompt(proposal: &Proposal) -> Option<String> {
    proposal.prompt_event_ids().into_iter().max()
}

fn newer_claims(
    workspace: &Path,
    proposal: &Proposal,
    current: &BTreeMap<String, Vec<u8>>,
) -> Result<Vec<Value>> {
    let Some(since) = latest_prompt(proposal) else {
        return Ok(Vec::new());
    };
    Ok(proposals::load(workspace, Some(&proposal.module))?
        .iter()
        .filter(|other| {
            (other.is_open() || other.state == LANDED)
                && latest_prompt(other).is_some_and(|at| at > since)
        })
        .filter_map(|other| {
            let drafted = other.draft["attribution"].as_array()?;
            placed_claims(other, current, drafted).ok()
        })
        .flatten()
        .flat_map(|one| one.moved)
        .collect())
}

fn followed(claim: &Value, run: Span, stood: Span, newer: &[Value]) -> Option<Value> {
    let parts: BTreeSet<Span> = newer
        .iter()
        .filter(|other| other["path"] == claim["path"])
        .filter_map(claimed_lines)
        .filter(|(first, last)| *first <= stood.1 && stood.0 <= *last)
        .map(|(first, last)| (first.max(run.0), last.min(run.1)))
        .collect();
    let mut parts = parts.into_iter();
    let (Some(only), None) = (parts.next(), parts.next()) else {
        return None;
    };
    let mut moved = claim.clone();
    moved["lines"] = lines_json(Some(only));
    Some(moved)
}

fn surviving_claims(
    workspace: &Path,
    proposal: &Proposal,
    text: &str,
) -> Result<(Vec<Value>, Vec<Value>)> {
    let (spoken, silent): (Vec<Named>, Vec<Named>) = landed_claims(proposal, text)?
        .into_iter()
        .partition(|(_, restated)| !restated.is_empty());
    let mut unclaimed = dropped_claims(proposal);
    unclaimed.extend(
        silent
            .iter()
            .map(|(claim, _)| not_claimed(claim, claim["lines"].clone())),
    );
    let mut kept = Vec::new();
    if spoken.is_empty() {
        return Ok((kept, unclaimed));
    }
    let covers = kinds::covers_of(text)?;
    let current = covered_files(workspace, &covers)?;
    let claims: Vec<Value> = spoken.iter().map(|(claim, _)| claim.clone()).collect();
    let placed = placed_in_part(proposal, &current, &claims)?;
    let newer = if claims_only(proposal) || placed.iter().all(|one| !one.moved.is_empty()) {
        Vec::new()
    } else {
        newer_claims(workspace, proposal, &current)?
    };
    for ((claim, restated), place) in spoken.into_iter().zip(placed) {
        let covered = !place.moved.is_empty()
            || claim["path"]
                .as_str()
                .is_some_and(|path| covers_path(workspace, &covers, path));
        if !covered || !ranged(proposal, &claim) {
            return Err(unanchored(
                &restated[0],
                "it is not a line range of a file the module covers",
            ));
        }
        let mut moved = place.moved;
        if moved.is_empty() {
            moved.extend(
                replacing_run(proposal, &current, &claim)
                    .and_then(|(run, stood)| followed(&claim, run, stood, &newer)),
            );
        }
        if moved.is_empty() {
            unclaimed.push(not_claimed(&claim, claim["lines"].clone()));
            continue;
        }
        unclaimed.extend(
            place
                .cut
                .iter()
                .map(|span| not_claimed(&claim, lines_json(Some(*span)))),
        );
        for stands in &moved {
            kept.extend(restated.iter().map(|one| {
                let mut one = one.clone();
                one["path"] = stands["path"].clone();
                one["lines"] = stands["lines"].clone();
                one
            }));
        }
    }
    Ok((kept, unclaimed))
}

fn is_claim_refusal(err: &CompilerError) -> bool {
    err.data.as_ref().is_some_and(|data| {
        data.get("claimContract").is_some() || data["refusal"].as_str() == Some(CLAIM_REFUSAL)
    })
}

fn recorded_text(store: &Store, proposal: &Proposal, current: &str) -> Result<String> {
    if committed_prompt(store, &proposal.module)?.as_deref() == Some(current) {
        return Ok(current.to_string());
    }
    Err(error_with(
        OutcomeCode::InvalidCandidate,
        format!(
            "{} is not the prompt napl recorded for it, and claims alone land no text; propose what the file changes with fromWorkingTree first",
            proposal.module_path
        ),
        json!({"refusal": CLAIM_REFUSAL}),
    ))
}

struct Planned {
    text: String,
    claims: Vec<Value>,
    unclaimed: Vec<Value>,
}

fn planned(
    workspace: &Path,
    store: &Store,
    proposal: &Proposal,
    current: &str,
) -> Result<Option<Planned>> {
    let restates = claims_only(proposal);
    let text = if restates {
        recorded_text(store, proposal, current)?
    } else {
        realized_text(store, workspace, proposal, current)?
    };
    let (claims, unclaimed) = surviving_claims(workspace, proposal, &text)?;
    if restates && claims.is_empty() {
        return Ok(None);
    }
    Ok(Some(Planned {
        text,
        claims,
        unclaimed,
    }))
}

fn land_without_code(
    workspace: &Path,
    store: &Store,
    proposal: &Proposal,
    current: &str,
) -> Result<Value> {
    let waits = |err: CompilerError| {
        if !is_claim_refusal(&err) {
            return err;
        }
        match proposals::settle(workspace, proposal, PROPOSED, Some(&err.detail), json!({})) {
            Ok(()) => err,
            Err(settling) => settling,
        }
    };
    let Some(planned) = planned(workspace, store, proposal, current).map_err(waits)? else {
        proposals::settle(
            workspace,
            proposal,
            SUPERSEDED,
            Some(CLAIMS_GONE),
            json!({}),
        )?;
        return Ok(json!({"superseded": CLAIMS_GONE}));
    };
    let land = if claims_only(proposal) {
        kinds::land_adding
    } else {
        kinds::land
    };
    let landed =
        land(workspace, &proposal.module, &planned.text, &planned.claims).map_err(waits)?;
    let mut done = json!({"landed": landed.transition, "head": landed.head});
    let unclaimed = (!planned.unclaimed.is_empty()).then_some(Value::Array(planned.unclaimed));
    if let Some(listed) = &unclaimed {
        done["unclaimed"] = listed.clone();
    }
    match finish(
        store,
        workspace,
        std::slice::from_ref(proposal),
        &landed.transition,
        unclaimed.as_ref(),
    ) {
        Ok(provenance) => done["provenance"] = json!(provenance),
        Err(err) => done["provenanceRefused"] = json!(err.detail),
    }
    crate::porcelain::repack_if_loose(store)?;
    Ok(done)
}

pub fn enact(workspace: &Path, id: &str) -> Result<Value> {
    let (proposal, current) = required(workspace, id)?;
    let store = disk::init(workspace)?;
    let already = !claims_only(&proposal)
        && committed_prompt(&store, &proposal.module)?
            .is_some_and(|committed| committed == current && proposal.held_by(&committed));
    let mut done = if already {
        proposals::settle(
            workspace,
            &proposal,
            SUPERSEDED,
            Some("already-committed"),
            json!({}),
        )?;
        json!({"superseded": "already-committed"})
    } else if kinds::kind_of(&proposal.result)? == ModuleKind::Generated {
        json!({"realized": realize(workspace, id)?})
    } else {
        land_without_code(workspace, &store, &proposal, &current)?
    };
    if let Some(resolved) = proposal.draft["resolves"].as_str() {
        supersede(workspace, resolved, id)?;
    }
    agents_block::refresh_after_landing(workspace, &mut done);
    Ok(done)
}

fn supersede(workspace: &Path, resolved: &str, by: &str) -> Result<()> {
    let open = proposals::load(workspace, None)?
        .into_iter()
        .find(|proposal| proposal.id == resolved && proposal.is_open());
    match open {
        Some(proposal) => proposals::settle(
            workspace,
            &proposal,
            SUPERSEDED,
            Some(&format!("resolved by {by}")),
            json!({}),
        ),
        None => Ok(()),
    }
}

pub fn annotate(mut entry: Value, workspace: &Path, id: &str) -> Value {
    match enact(workspace, id) {
        Ok(done) => {
            if let (Some(into), Some(from)) = (entry.as_object_mut(), done.as_object()) {
                into.extend(from.clone());
            }
        }
        Err(refusal) => entry["unrealized"] = json!(refusal.detail),
    }
    entry
}

pub fn auto_land(workspace: &Path, id: &str) -> Result<Option<Value>> {
    let Ok(judge) = judge(workspace) else {
        return Ok(None);
    };
    if !judge.auto {
        return Ok(None);
    }
    let proposal = proposals::find(workspace, id)?;
    let waits = proposal.state != proposals::PROPOSED
        || proposal.is_altered()
        || auto_refusal(&judge.effective, &proposal.draft).is_some();
    if waits {
        return Ok(None);
    }
    let decision = decision_json(
        &proposal_subject(&proposal),
        "approved",
        &principal(workspace).id,
        "auto-policy",
        None,
    );
    proposals::record(workspace, &proposal, Some(&decision))?;
    enact(workspace, id).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_follow_their_sentences_into_the_rebased_prompt() {
        let base = "---\nmodule: m\nkind: anchored\n---\n# M\n\nOne stays.\n\nTwo stays.\n";
        let result = base.replace("Two stays.", "Two moves.");
        let landed = result.replace("# M\n", "# M\n\nA new first line.\n");
        let two = outline(base)
            .sentences
            .into_iter()
            .find(|sentence| sentence.text == "Two stays.")
            .unwrap()
            .id;
        let proposal = Proposal {
            id: "p".to_string(),
            module: "m".to_string(),
            module_path: "m.napl".to_string(),
            draft: json!({
                "ops": [{"op": "modify-sentence", "sentence": two, "text": "Two moves."}],
                "attribution": [
                    {"sentence": two, "path": "a.py", "lines": "file"},
                    {"sentence": {"promptLines": [7, 7]}, "path": "a.py", "lines": [1, 2]},
                ],
            }),
            base: base.to_string(),
            result,
            object: String::new(),
            shared: false,
            approved: true,
            decisions: Vec::new(),
            state: APPROVED,
            reason: None,
            current: None,
            rebase: Rebase::Conflict(Vec::new()),
        };
        let statements = kinds::statements(&proposal.module_path, &landed).unwrap();
        let id_of =
            |words: &str| json!(statements.iter().find(|one| one.text == words).unwrap().id);
        let restated: Vec<Value> = landed_claims(&proposal, &landed)
            .unwrap()
            .into_iter()
            .flat_map(|(_, claims)| claims)
            .collect();
        assert_eq!(restated[0]["sentence"], id_of("Two moves."));
        assert_eq!(restated[1]["sentence"], id_of("One stays."));
        assert_eq!(restated.len(), 2);
        let (claims, gone) = claims_on(&proposal, &landed);
        assert!(gone.is_empty(), "{gone:?}");
        assert_eq!(claims[0]["sentence"], json!({"promptLines": [11, 11]}));
        assert_eq!(claims[1]["sentence"], json!({"promptLines": [9, 9]}));
        assert_eq!(claims[1]["lines"], json!([1, 2]));
    }
}
