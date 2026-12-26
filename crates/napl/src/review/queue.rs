use std::io::{BufRead, Write};
use std::path::Path;

use serde_json::{json, Value};

use super::decisions::{
    approved_principals, decision_json, policy_decisions, proposal_subject, record_policy_decision,
    undecided_policy, Subject, ABSENT,
};
use super::policy::{failure_json, load_policy_file, policy_read, POLICY_FILE};
use super::presence::{probe, refusal};
use super::{emit, refusal_body, REFUSED_EXIT};
use crate::amend::{amend, AmendInput};
use crate::cli::{resolve_workspace, CliResult};
use crate::error::Result;
use crate::event_store::clock;
use crate::landing::annotate;
use crate::principal::principal;
use crate::proposals::{self, Proposal, APPROVED, CONFLICT, PROPOSED, REJECTED};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Proposal(String),
    Policy(Subject),
}

enum Answer {
    Approve,
    Reject,
    Edit,
    Skip,
    Ended,
}

struct Desk<'a> {
    workspace: &'a Path,
    principal: &'a str,
    input: &'a mut dyn BufRead,
    screen: &'a mut dyn Write,
}

pub fn pending_items(workspace: &Path, principal: &str) -> Result<Vec<Item>> {
    let mut items: Vec<Item> = proposals::load(workspace, None)?
        .iter()
        .filter(|proposal| waits_for(proposal, principal))
        .map(|proposal| Item::Proposal(proposal.id.clone()))
        .collect();
    let policy = undecided_policy(workspace).filter(|subject| {
        !approved_principals(&policy_decisions(workspace), "policy", &subject.id)
            .contains(principal)
    });
    items.extend(policy.map(Item::Policy));
    Ok(items)
}

fn waits_for(proposal: &Proposal, principal: &str) -> bool {
    match proposal.state {
        CONFLICT => true,
        PROPOSED => {
            let decisions: Vec<Value> = proposal
                .decisions
                .iter()
                .map(|(_, decision)| decision.clone())
                .collect();
            proposal.is_altered()
                || !approved_principals(&decisions, "proposal", &proposal.object)
                    .contains(principal)
        }
        _ => false,
    }
}

fn counts_for(approver: &str, principal: &str) -> bool {
    approver == "author" || approver.strip_prefix("principal:") == Some(principal)
}

pub fn satisfied(effective: &Value, decisions: &[Value], kind: &str, id: &str) -> bool {
    let needed = effective["review"]["minApprovals"].as_u64().unwrap_or(1);
    let approvers: Vec<&str> = effective["review"]["approvers"]
        .as_array()
        .map(|list| list.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let counted = approved_principals(decisions, kind, id)
        .into_iter()
        .filter(|principal| {
            approvers
                .iter()
                .any(|approver| counts_for(approver, principal))
        })
        .count();
    u64::try_from(counted).is_ok_and(|have| have >= needed)
}

fn plain(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .filter(|ch| !matches!(ch, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}'))
        .collect()
}

impl Desk<'_> {
    fn say(&mut self, line: &str) {
        let _ = writeln!(self.screen, "{line}");
    }

    fn ask(&mut self, question: &str) -> Option<String> {
        let _ = write!(self.screen, "{question} ").and_then(|()| self.screen.flush());
        let mut answer = String::new();
        match self.input.read_line(&mut answer) {
            Ok(read) if read > 0 => Some(answer.trim_end_matches(['\r', '\n']).to_string()),
            _ => None,
        }
    }

    fn choose(&mut self, editable: bool) -> Answer {
        let question = if editable {
            "approve (y), reject (n), edit (e) or skip (s)?"
        } else {
            "approve (y), reject (n) or skip (s)?"
        };
        let Some(answer) = self.ask(question) else {
            return Answer::Ended;
        };
        match answer.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => Answer::Approve,
            "n" | "no" => Answer::Reject,
            "e" | "edit" if editable => Answer::Edit,
            _ => Answer::Skip,
        }
    }

    fn show(&mut self, heading: &str, proposal: &Proposal) {
        self.say(&format!(
            "{heading} proposal {} amends {}",
            proposal.id,
            plain(&proposal.module)
        ));
        self.say(&format!("  why: {}", plain(&proposal.summary())));
        for event in proposals::linked_prompts(self.workspace, proposal) {
            self.say(&format!(
                "  prompt {} ({}): {}",
                plain(&event.id),
                plain(&event.harness),
                plain(&event.prompt)
            ));
        }
        if let Some(reason) = &proposal.reason {
            self.say(&format!(
                "  note: {reason}; what follows is what would land now"
            ));
        }
        for overlap in proposal.overlaps() {
            self.say(&format!("  conflict on: {}", plain(&overlap.base)));
            let side =
                |text: &Option<String>| text.as_deref().map_or("(removed)".to_string(), plain);
            self.say(&format!(
                "    the module now says: {}",
                side(&overlap.current)
            ));
            self.say(&format!(
                "    the proposal says:   {}",
                side(&overlap.proposed)
            ));
        }
        let diff = proposal.diff();
        for sentence in &diff.removed {
            self.say(&format!("  - {}", plain(sentence)));
        }
        for sentence in &diff.added {
            self.say(&format!("  + {}", plain(sentence)));
        }
    }

    fn replaced(&mut self, text: &Value) -> Value {
        let Some(current) = text.as_str() else {
            return text.clone();
        };
        self.say(&format!("  now: {}", plain(current)));
        match self.ask("  new text (empty keeps it):") {
            Some(typed) if !typed.trim().is_empty() => json!(typed.trim()),
            _ => text.clone(),
        }
    }

    fn edited(&mut self, proposal: &Proposal) -> Result<Option<Proposal>> {
        let mut ops = proposal.draft["ops"].clone();
        for op in ops.as_array_mut().into_iter().flatten() {
            if let Some(text) = op.get_mut("text") {
                *text = self.replaced(text);
            }
            for sentence in op
                .get_mut("sentences")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                *sentence = self.replaced(sentence);
            }
        }
        if ops == proposal.draft["ops"] {
            self.say("  nothing changed");
            return Ok(None);
        }
        let amended = amend(&AmendInput {
            workspace: self.workspace,
            module_path: &proposal.module_path,
            base: &proposal.base,
            ops: &ops,
            attribution: Some(&proposal.draft["attribution"]).filter(|claims| claims.is_array()),
        });
        let amended = match amended {
            Ok(amended) => amended,
            Err(refused) => {
                self.say(&format!("  that edit is refused: {}", plain(&refused.hint)));
                return Ok(None);
            }
        };
        let changes = json!({
            "ops": ops,
            "canonical": amended.canonical,
            "attribution": amended.attribution,
            "result": {"hash": amended.result_hash, "text": amended.result},
        });
        proposals::revise(self.workspace, proposal, changes, &proposal.base).map(Some)
    }

    fn proposal(&mut self, heading: &str, id: &str) -> Result<Option<Value>> {
        let mut proposal = proposals::find(self.workspace, id)?;
        if !waits_for(&proposal, self.principal) {
            return Ok(None);
        }
        let shown_at = clock::now_millis();
        let duration = || Some(clock::now_millis().saturating_sub(shown_at));
        loop {
            self.show(heading, &proposal);
            let answer = self.choose(true);
            match answer {
                Answer::Approve if proposal.state == CONFLICT => {
                    self.say("  a proposal in conflict cannot be approved; reject it, or have the agent propose again with resolves");
                }
                Answer::Approve => {
                    if proposal.is_altered() {
                        proposal = adopted(self.workspace, &proposal)?;
                    }
                    let decision = self.decision(&proposal, "approved", duration());
                    let name = proposals::record(self.workspace, &proposal, Some(&decision))?;
                    let approved = proposals::find(self.workspace, id)?.state == APPROVED;
                    let entry = entry_for(&proposal, name, &decision, approved);
                    return Ok(Some(if approved {
                        annotate(entry, self.workspace, id)
                    } else {
                        entry
                    }));
                }
                Answer::Reject => {
                    let decision = self.decision(&proposal, "rejected", duration());
                    let name = proposals::write_local_decision(self.workspace, &decision)?;
                    proposals::settle(
                        self.workspace,
                        &proposal,
                        REJECTED,
                        None,
                        json!({"decision": decision}),
                    )?;
                    return Ok(Some(entry_for(&proposal, Some(name), &decision, false)));
                }
                Answer::Edit => {
                    let decision = self.decision(&proposal, "edited", duration());
                    if let Some(revised) = self.edited(&proposal)? {
                        proposals::write_local_decision(self.workspace, &decision)?;
                        proposal = revised;
                    }
                }
                Answer::Skip | Answer::Ended => return Ok(None),
            }
        }
    }

    fn decision(&self, proposal: &Proposal, outcome: &str, duration: Option<u64>) -> Value {
        decision_json(
            &proposal_subject(proposal),
            outcome,
            self.principal,
            "tty",
            duration,
        )
    }

    fn policy(&mut self, heading: &str, subject: &Subject) -> Result<Option<Value>> {
        let shown_at = clock::now_millis();
        if subject.id == ABSENT {
            self.say(&format!(
                "{heading} policy: {POLICY_FILE} was deleted, so every gate falls back to its default"
            ));
        } else {
            self.say(&format!(
                "{heading} policy {}: {POLICY_FILE} changes who may approve and what lands without review",
                subject.id
            ));
            let text =
                std::fs::read_to_string(self.workspace.join(POLICY_FILE)).unwrap_or_default();
            for line in text.lines() {
                self.say(&format!("  {}", plain(line)));
            }
        }
        let outcome = match self.choose(false) {
            Answer::Approve => "approved",
            Answer::Reject => "rejected",
            _ => return Ok(None),
        };
        let duration = Some(clock::now_millis().saturating_sub(shown_at));
        let decision = decision_json(subject, outcome, self.principal, "tty", duration);
        let (name, satisfied) = if outcome == "approved" {
            record_policy_decision(self.workspace, subject, &decision)?
        } else {
            (
                proposals::write_local_decision(self.workspace, &decision)?,
                false,
            )
        };
        Ok(Some(json!({
            "id": name,
            "subject": decision["subject"],
            "outcome": outcome,
            "satisfied": satisfied,
        })))
    }
}

fn adopted(workspace: &Path, proposal: &Proposal) -> Result<Proposal> {
    let (Some(current), crate::amend::Rebase::Clean { text, .. }) =
        (&proposal.current, &proposal.rebase)
    else {
        return Ok(proposal.clone());
    };
    let changes = json!({
        "attribution": crate::landing::claims_on(proposal, text),
        "result": {"hash": napl_store::hash::content_hash(text), "text": text},
    });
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

pub fn conduct(
    workspace: &Path,
    principal: &str,
    input: &mut dyn BufRead,
    screen: &mut dyn Write,
) -> Result<Value> {
    let items = pending_items(workspace, principal)?;
    let mut desk = Desk {
        workspace,
        principal,
        input,
        screen,
    };
    let mut decided: Vec<Value> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let heading = format!("{}/{}", index + 1, items.len());
        let (entry, name) = match item {
            Item::Proposal(id) => (
                desk.proposal(&heading, id)?,
                json!({"kind": "proposal", "id": id}),
            ),
            Item::Policy(subject) => (
                desk.policy(&heading, subject)?,
                json!({"kind": subject.kind, "id": subject.id}),
            ),
        };
        match entry {
            Some(entry) => decided.push(entry),
            None => skipped.push(name),
        }
    }
    Ok(json!({
        "v": 1,
        "outcome": if items.is_empty() { "nothing-to-review" } else { "reviewed" },
        "pending": items.len(),
        "decisions": decided,
        "skipped": skipped,
    }))
}

pub fn run_review(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    if let Some((reason, detail)) = refusal(&probe(&workspace)) {
        return Ok(emit(
            &refusal_body("review-refused", reason, &detail, REFUSED_EXIT),
            REFUSED_EXIT,
        ));
    }
    if let Err(failure) = load_policy_file(&workspace) {
        return Ok(emit(
            &failure_json(&failure, "working-tree"),
            failure.exit_code,
        ));
    }
    let mut body = conduct(
        &workspace,
        &principal(&workspace).id,
        &mut std::io::stdin().lock(),
        &mut std::io::stderr(),
    )?;
    if let Ok((effective, hash)) = load_policy_file(&workspace) {
        body["policy"] = policy_read("working-tree", hash.as_deref(), &effective, None);
    }
    Ok(emit(&body, 0))
}
