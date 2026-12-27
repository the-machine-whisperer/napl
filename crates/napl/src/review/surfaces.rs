use std::path::Path;

use napl_store::hash::content_hash;
use serde_json::{json, Value};

use super::decisions::{approved_principals, decision_json, proposal_subject};
use super::policy::load_policy_file;
use super::presence::{probe, refusal, Probe};
use super::queue::plain;
use super::REFUSED_EXIT;
use crate::error::{error_with, CompilerError, OutcomeCode, Result};
use crate::landing::annotate;
use crate::principal::principal;
use crate::proposals::{self, Proposal, APPROVED, CONFLICT, PROPOSED, REJECTED};

pub const ELICITATION: &str = "elicitation";
pub const IDE: &str = "ide";
const SURFACES: [&str; 2] = [ELICITATION, IDE];
const MAX_SHOWN_CHARS: usize = 4000;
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

fn fingerprint(proposal: &Proposal) -> String {
    content_hash(
        &json!([
            proposal.object,
            proposal.current,
            proposal.state,
            proposal.summary()
        ])
        .to_string(),
    )
}

pub fn shown_as(workspace: &Path, proposal: &Proposal) -> Option<String> {
    waits(workspace, proposal, &principal(workspace).id).then(|| fingerprint(proposal))
}

pub fn legible(text: &str) -> String {
    plain(text)
}

fn described(workspace: &Path, proposal: &Proposal) -> String {
    let mut lines = vec![
        format!(
            "napl: approve this amendment to the requirements of module {}?",
            plain(&proposal.module)
        ),
        format!("Why: {}", plain(&proposal.summary())),
    ];
    for event in proposals::linked_prompts(workspace, proposal) {
        let text: String = plain(&event.prompt).chars().take(PROMPT_CHARS).collect();
        lines.push(format!("Prompt: {text}"));
    }
    if let Some(reason) = &proposal.reason {
        lines.push(format!(
            "Note: {}; what follows is what would land now",
            plain(reason)
        ));
    }
    let diff = proposal.diff();
    lines.extend(
        diff.removed
            .iter()
            .map(|sentence| format!("- {}", plain(sentence))),
    );
    lines.extend(
        diff.added
            .iter()
            .map(|sentence| format!("+ {}", plain(sentence))),
    );
    lines.push(
        if proposal.state == APPROVED {
            "It is approved already. Choose approve to add your approval for the hosted copy, or later to leave it."
        } else {
            "Choose approve to write it, reject to close the proposal, or later to leave it waiting."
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
    let message = described(workspace, &proposal);
    if message.chars().count() > MAX_SHOWN_CHARS {
        return Err(refused(
            "too-long-to-show",
            "the amendment is too long to show whole in a prompt",
        ));
    }
    Ok(Some(Offer {
        message,
        shown: fingerprint(&proposal),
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
    if shown.is_some_and(|shown| shown != fingerprint(&proposal)) {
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
