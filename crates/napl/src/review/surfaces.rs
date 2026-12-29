use std::path::Path;

use napl_redact::PREVIEW_WINDOW;
use napl_store::hash::content_hash;
use serde_json::{json, Value};

use super::decisions::{approved_principals, decision_json, proposal_subject};
use super::policy::load_policy_file;
use super::presence::{probe, refusal, Probe};
use super::queue::{plain, unseen};
use super::REFUSED_EXIT;
use crate::error::{error_with, CompilerError, OutcomeCode, Result};
use crate::kinds::{self, Statement};
use crate::landing::{annotate, reviewed_claims};
use crate::principal::principal;
use crate::proposals::{self, Proposal, APPROVED, CONFLICT, PROPOSED, REJECTED};
use crate::reconcile::claims_only;
use crate::scrub;
use crate::workspace::covered_files;

pub const ELICITATION: &str = "elicitation";
pub const IDE: &str = "ide";
const SURFACES: [&str; 2] = [ELICITATION, IDE];
pub(super) const MAX_SHOWN_CHARS: usize = 4000;
const PROMPT_CHARS: usize = 300;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub message: String,
    pub shown: String,
}

pub fn bars(surface: &str, probe: Probe) -> Option<(&'static str, String)> {
    let mut probe = probe;
    probe.terminal = true;
    if surface != ELICITATION {
        probe.elicitation.clear();
    }
    refusal(&probe)
}

/// Whether `who` is asked about a proposal. One already approved and not yet
/// landed is offered to a person who has not approved it only where the
/// workspace has a hosted copy, whose policy may want another approver.
pub(super) fn waits(workspace: &Path, proposal: &Proposal, who: &str) -> bool {
    let decisions: Vec<Value> = proposal
        .decisions
        .iter()
        .map(|(_, decision)| decision.clone())
        .collect();
    let approved = approved_principals(&decisions, "proposal", &proposal.object).contains(who);
    match proposal.state {
        PROPOSED => proposal.is_altered() || !approved,
        APPROVED => !approved && workspace.join(crate::disk::REMOTE_FILE).is_file(),
        _ => false,
    }
}

pub(super) fn clipped(text: &str) -> String {
    let text = plain(text);
    let mut kept: String = text.chars().take(PROMPT_CHARS).collect();
    if kept.len() < text.len() {
        kept.push_str("...");
    }
    kept
}

fn visible(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().filter(|ch| !unseen(*ch))
}

pub(super) fn prompt_text(workspace: &Path, prompt: &str) -> String {
    let whole: String = visible(prompt).collect();
    plain(
        &scrub::preview_whole(workspace, &whole)
            .unwrap_or_else(|| scrub::PREVIEW_WITHHELD.to_string()),
    )
}

pub(super) fn preview_text(workspace: &Path, text: &str) -> String {
    let mut head = String::new();
    for ch in visible(text) {
        head.push(ch);
        if head.len() > PREVIEW_WINDOW {
            break;
        }
    }
    scrub::preview(workspace, &head).map_or_else(
        || scrub::PREVIEW_WITHHELD.to_string(),
        |shown| {
            let said = plain(&shown.text);
            if shown.whole {
                said
            } else {
                format!("{said}...")
            }
        },
    )
}

fn named_by<'a>(statements: &'a [Statement], named: &Value) -> Vec<&'a str> {
    let line = |at: usize| named["promptLines"][at].as_u64();
    statements
        .iter()
        .filter(|one| match (named.as_str(), line(0), line(1)) {
            (Some(id), _, _) => one.id == id,
            (None, Some(first), Some(last)) => {
                u64::from(one.lines.0) <= last && first <= u64::from(one.lines.1)
            }
            _ => false,
        })
        .map(|one| one.text.as_str())
        .collect()
}

/// One line range a proposal claims for a sentence, with the code it holds now.
pub(super) struct Claim {
    pub(super) sentence: String,
    kept: bool,
    pub(super) path: String,
    pub(super) lines: Option<(usize, usize)>,
    pub(super) code: Vec<String>,
}

pub(super) struct Claims {
    pub(super) claims: Vec<Claim>,
    lost: usize,
    cut: u32,
}

impl Claims {
    pub(super) fn dropped(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if self.lost > 0 {
            lines.push(format!(
                "{} claimed range(s) changed or repeat since and will not be claimed",
                self.lost
            ));
        }
        if self.cut > 0 {
            lines.push(format!(
                "{} more claimed line(s) changed or repeat since and will not be claimed",
                self.cut
            ));
        }
        lines
    }
}

pub(super) fn claims_of(workspace: &Path, proposal: &Proposal) -> Result<Claims> {
    let statements = kinds::statements(&proposal.module_path, &proposal.base)?;
    let now = proposal.current.as_deref().unwrap_or(&proposal.base);
    let now = kinds::statements(&proposal.module_path, now)?;
    let files = covered_files(workspace, &kinds::covers_of(&proposal.result)?)?;
    let (standing, lost, cut) = reviewed_claims(proposal, &files)?;
    let claims = standing
        .iter()
        .map(|claim| {
            let held = named_by(&statements, &claim["sentence"]);
            let kept = !held.is_empty()
                && held
                    .iter()
                    .all(|text| now.iter().any(|one| plain(&one.text) == plain(text)));
            let sentence = if held.is_empty() {
                plain(&claim["sentence"].to_string())
            } else {
                plain(&held.join(" "))
            };
            let path = claim["path"].as_str().unwrap_or_default();
            let code = files
                .get(path)
                .map(|bytes| String::from_utf8_lossy(bytes))
                .unwrap_or_default();
            let end = |at: usize| claim["lines"][at].as_u64().map(|line| line as usize);
            let lines = (!code.is_empty()).then(|| {
                (
                    end(0).unwrap_or(1),
                    end(1).unwrap_or_else(|| code.lines().count()),
                )
            });
            let code = lines.map_or_else(Vec::new, |(first, last)| {
                code.lines()
                    .enumerate()
                    .take(last)
                    .skip(first.saturating_sub(1))
                    .map(|(at, line)| {
                        format!("    {} | {}", at + 1, plain(&line.replace('\t', "    ")))
                    })
                    .collect()
            });
            Claim {
                sentence,
                kept,
                path: plain(path),
                lines,
                code,
            }
        })
        .collect();
    Ok(Claims { claims, lost, cut })
}

/// Each sentence quoted above the ranges that follow it, so claims that share a
/// sentence have to stand together to share its quote.
pub(super) fn claim_lines<'a>(claims: impl IntoIterator<Item = &'a Claim>) -> Vec<String> {
    let mut lines = Vec::new();
    let mut quoted = None;
    for claim in claims {
        if quoted != Some(&claim.sentence) {
            lines.push(format!("\"{}\"", claim.sentence));
            if !claim.kept {
                lines.push("the module no longer says this, so it will claim nothing".to_string());
            }
            quoted = Some(&claim.sentence);
        }
        match claim.lines {
            Some((first, last)) => lines.push(format!("  {}:{first}-{last}", claim.path)),
            None => lines.push(format!("  {}: deleted or empty", claim.path)),
        }
        lines.extend(claim.code.iter().cloned());
    }
    lines
}

fn claimed(workspace: &Path, proposal: &Proposal) -> Result<Vec<String>> {
    let found = claims_of(workspace, proposal)?;
    let mut lines = vec!["claims only: the requirement text does not change".to_string()];
    lines.extend(claim_lines(&found.claims));
    lines.extend(found.dropped());
    Ok(lines)
}

/// What a proposal would change, one line each, and whether all of it could be
/// read.
pub(super) fn change_lines(workspace: &Path, proposal: &Proposal) -> (Vec<String>, bool) {
    if claims_only(proposal) {
        return match claimed(workspace, proposal) {
            Ok(lines) => (lines, true),
            Err(err) => (
                vec![format!(
                    "claims only, and the claimed lines could not be read: {}",
                    plain(&err.detail)
                )],
                false,
            ),
        };
    }
    let diff = proposal.diff();
    let removed = diff.removed.iter().map(|one| format!("- {}", plain(one)));
    let added = diff.added.iter().map(|one| format!("+ {}", plain(one)));
    (removed.chain(added).collect(), true)
}

/// The note an approval command carries. A proposal of claims alone adds and
/// removes no sentence, so what it claims is said here.
pub fn lens_note(workspace: &Path, proposal: &Proposal) -> Option<String> {
    let reason = proposal.reason.as_deref().map(plain);
    if !claims_only(proposal) {
        return reason;
    }
    let mut lines: Vec<String> = reason.into_iter().collect();
    lines.extend(change_lines(workspace, proposal).0);
    lines.push("approving records these claims".to_string());
    Some(lines.join("\n"))
}

pub(super) fn fingerprint(workspace: &Path, proposal: &Proposal) -> String {
    content_hash(
        &json!([
            proposal.object,
            proposal.current,
            proposal.state,
            proposal.summary(),
            change_lines(workspace, proposal).0
        ])
        .to_string(),
    )
}

pub fn shown_as(workspace: &Path, proposal: &Proposal) -> Option<String> {
    waits(workspace, proposal, &principal(workspace).id).then(|| fingerprint(workspace, proposal))
}

pub fn legible(text: &str) -> String {
    plain(text)
}

fn described(workspace: &Path, proposal: &Proposal, change: Vec<String>) -> String {
    let module = plain(&proposal.module);
    let restates = claims_only(proposal);
    let mut lines = vec![
        if restates {
            format!("napl: record that these lines are what sentences of module {module} describe?")
        } else {
            format!("napl: approve this amendment to the requirements of module {module}?")
        },
        format!("Why: {}", plain(&proposal.summary())),
    ];
    for event in proposals::linked_prompts(workspace, proposal) {
        let said = preview_text(workspace, &event.prompt);
        lines.push(format!("Prompt: {}", clipped(&said)));
    }
    if let Some(reason) = &proposal.reason {
        lines.push(format!(
            "Note: {}; what follows is what would land now",
            plain(reason)
        ));
    }
    lines.extend(change);
    lines.push(
        match (proposal.state == APPROVED, restates) {
            (true, _) => "It is approved already. Choose approve to add your approval for the hosted copy, or later to leave it.",
            (false, true) => "Choose approve to record the claims, reject to close the proposal, or later to leave it waiting.",
            (false, false) => "Choose approve to write it, reject to close the proposal, or later to leave it waiting.",
        }
        .to_string(),
    );
    lines.join("\n")
}

pub fn offer(workspace: &Path, id: &str) -> Result<Option<Offer>> {
    let proposal = proposals::find(workspace, id)?;
    if !waits(workspace, &proposal, &principal(workspace).id) {
        return Ok(None);
    }
    let (change, whole) = change_lines(workspace, &proposal);
    let message = described(workspace, &proposal, change);
    if !whole || message.chars().count() > MAX_SHOWN_CHARS {
        return Err(refused(
            "too-long-to-show",
            "the amendment is too long to show whole in a prompt",
        ));
    }
    Ok(Some(Offer {
        message,
        shown: fingerprint(workspace, &proposal),
    }))
}

fn refused(reason: &str, detail: &str) -> CompilerError {
    error_with(
        OutcomeCode::InvalidReceipt,
        format!("review-refused ({reason}): {detail}"),
        json!({"refused": "review-refused", "reason": reason, "exitCode": REFUSED_EXIT}),
    )
}

pub fn decide_shown(
    workspace: &Path,
    id: &str,
    shown: Option<&str>,
    approve: bool,
    surface: &str,
    probe: Probe,
    duration_ms: Option<u64>,
) -> Result<Value> {
    if !SURFACES.contains(&surface) {
        return Err(refused(
            "unknown-surface",
            &format!("{surface:?} is not a surface; use elicitation or ide"),
        ));
    }
    if let Some((reason, detail)) = bars(surface, probe) {
        return Err(refused(reason, &detail));
    }
    load_policy_file(workspace).map_err(|failure| refused("policy-invalid", &failure.detail))?;
    let who = principal(workspace).id;
    let proposal = proposals::find(workspace, id)?;
    let rejectable = !approve && proposal.state == CONFLICT;
    let asked = waits(workspace, &proposal, &who) && (approve || proposal.state != APPROVED);
    if !asked && !rejectable {
        return Err(refused(
            "nothing-to-decide",
            &format!(
                "proposal {id:?} is {} and waits for no decision from {who}",
                proposal.state
            ),
        ));
    }
    if shown.is_some_and(|shown| shown != fingerprint(workspace, &proposal)) {
        return Err(refused(
            "proposal-changed",
            "the proposal or its module changed since it was shown; ask again",
        ));
    }
    if approve {
        approve_proposal(workspace, &who, proposal, surface, duration_ms)
    } else {
        reject_proposal(workspace, &who, &proposal, surface, duration_ms)
    }
}

pub fn decide(workspace: &Path, proposal: &str, approve: bool, surface: &str) -> Result<Value> {
    decide_shown(
        workspace,
        proposal,
        None,
        approve,
        surface,
        probe(workspace),
        None,
    )
}

fn adopted(workspace: &Path, proposal: &Proposal) -> Result<Proposal> {
    let (Some(current), crate::amend::Rebase::Clean { text, .. }) =
        (&proposal.current, &proposal.rebase)
    else {
        return Ok(proposal.clone());
    };
    let (claims, gone) = crate::landing::claims_on(proposal, text);
    let mut changes = json!({
        "attribution": claims,
        "result": {"hash": content_hash(text), "text": text},
    });
    if !gone.is_empty() {
        changes[crate::landing::DROPPED_CLAIMS] = Value::Array(gone);
    }
    proposals::revise(workspace, proposal, changes, current)
}

fn entry_for(proposal: &Proposal, name: Option<String>, decision: &Value, approved: bool) -> Value {
    json!({
        "id": name,
        "proposal": proposal.id,
        "subject": decision["subject"],
        "outcome": decision["outcome"],
        "satisfied": approved,
    })
}

/// Record a person's approval: in the store, and as a decision made on this
/// machine, which is what lets `napl-sync` attest it. Only a first approval
/// writes anything further.
pub(super) fn approve_proposal(
    workspace: &Path,
    who: &str,
    mut proposal: Proposal,
    surface: &str,
    duration_ms: Option<u64>,
) -> Result<Value> {
    let approved_before = proposal.state == APPROVED;
    if proposal.is_altered() {
        proposal = adopted(workspace, &proposal)?;
    }
    let decision = decision_json(
        &proposal_subject(&proposal),
        "approved",
        who,
        surface,
        duration_ms,
    );
    let name = proposals::record(workspace, &proposal, Some(&decision))?;
    proposals::write_local_decision(workspace, &decision)?;
    let approved = proposals::find(workspace, &proposal.id)?.state == APPROVED;
    let entry = entry_for(&proposal, name, &decision, approved);
    Ok(if approved && !approved_before {
        annotate(entry, workspace, &proposal.id)
    } else {
        entry
    })
}

pub(super) fn reject_proposal(
    workspace: &Path,
    who: &str,
    proposal: &Proposal,
    surface: &str,
    duration_ms: Option<u64>,
) -> Result<Value> {
    let decision = decision_json(
        &proposal_subject(proposal),
        "rejected",
        who,
        surface,
        duration_ms,
    );
    let name = proposals::write_local_decision(workspace, &decision)?;
    proposals::settle(
        workspace,
        proposal,
        REJECTED,
        None,
        json!({"decision": decision}),
    )?;
    Ok(entry_for(proposal, Some(name), &decision, false))
}
