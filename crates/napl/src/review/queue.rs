use std::io::{BufRead, Write};
use std::path::Path;

use serde_json::{json, Value};

use super::decisions::{
    approved_principals, decision_json, policy_decisions, proposal_subject, record_policy_decision,
    undecided_policy, Subject, ABSENT,
};
use super::policy::{failure_json, load_policy_file, policy_read, POLICY_FILE};
use super::presence::{probe, refusal};
use super::surfaces::{approve_proposal, reject_proposal, waits};
use super::{emit, refusal_body, REFUSED_EXIT};
use crate::amend::{amend, AmendInput};
use crate::cli::{resolve_workspace, CliResult};
use crate::error::{OutcomeCode, Result};
use crate::event_store::clock;
use crate::principal::principal;
use crate::proposals::{self, Proposal, APPROVED, CONFLICT};
use crate::verdicts::{self, Standing};

const SHOWN_CODE_LINES: usize = 40;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Proposal(String),
    Policy(Subject),
    Verdict(String),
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
    listed(workspace, principal).map(|(items, _)| items)
}

fn listed(workspace: &Path, principal: &str) -> Result<(Vec<Item>, Option<String>)> {
    let mut items: Vec<Item> = proposals::load(workspace, None)?
        .iter()
        .filter(|proposal| waits_for(workspace, proposal, principal))
        .map(|proposal| Item::Proposal(proposal.id.clone()))
        .collect();
    let policy = undecided_policy(workspace).filter(|subject| {
        !approved_principals(&policy_decisions(workspace), "policy", &subject.id)
            .contains(principal)
    });
    items.extend(policy.map(Item::Policy));
    let unread = match verdicts::awaiting_direction(workspace) {
        Ok(waiting) => {
            items.extend(
                waiting
                    .iter()
                    .filter_map(|one| one["sentence"].as_str())
                    .map(|sentence| Item::Verdict(sentence.to_string())),
            );
            None
        }
        Err(err) => Some(err.detail),
    };
    Ok((items, unread))
}

fn waits_for(workspace: &Path, proposal: &Proposal, principal: &str) -> bool {
    proposal.state == CONFLICT || waits(workspace, proposal, principal)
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

pub(super) fn plain(text: &str) -> String {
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

    fn choose_to_add(&mut self) -> Answer {
        self.say("  it is approved already; the hosted copy may want another approver");
        match self.ask("add your approval (y) or skip (s)?") {
            Some(answer) if matches!(answer.trim(), "y" | "Y" | "yes") => Answer::Approve,
            Some(_) => Answer::Skip,
            None => Answer::Ended,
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
        if !waits_for(self.workspace, &proposal, self.principal) {
            return Ok(None);
        }
        let shown_at = clock::now_millis();
        let duration = || Some(clock::now_millis().saturating_sub(shown_at));
        loop {
            self.show(heading, &proposal);
            let answer = if proposal.state == APPROVED {
                self.choose_to_add()
            } else {
                self.choose(true)
            };
            match answer {
                Answer::Approve if proposal.state == CONFLICT => {
                    self.say("  a proposal in conflict cannot be approved; reject it, or have the agent propose again with resolves");
                }
                Answer::Approve => {
                    return approve_proposal(
                        self.workspace,
                        self.principal,
                        proposal,
                        "tty",
                        duration(),
                    )
                    .map(Some);
                }
                Answer::Reject => {
                    return reject_proposal(
                        self.workspace,
                        self.principal,
                        &proposal,
                        "tty",
                        duration(),
                    )
                    .map(Some);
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

    fn show_verdict(&mut self, heading: &str, one: &Standing) {
        self.say(&format!(
            "{heading} drift verdict {} on {}",
            plain(&one.verdict),
            plain(&one.judged.sentence)
        ));
        let judge = ["harness", "model"]
            .iter()
            .filter_map(|key| one.judge[*key].as_str())
            .collect::<Vec<&str>>()
            .join(" ");
        self.say(&format!("  judged by: {}", plain(&judge)));
        self.say(&format!("  the sentence: {}", plain(&one.judged.text)));
        self.say(&format!("  evidence: {}", plain(&one.evidence)));
        for range in &one.judged.code {
            self.say(&format!(
                "  {}:{}-{}",
                plain(&range.path),
                range.first,
                range.last
            ));
            for line in range.text.lines().take(SHOWN_CODE_LINES) {
                self.say(&format!("    {}", plain(line)));
            }
        }
    }

    fn verdict(&mut self, heading: &str, sentence: &str) -> Result<Option<Value>> {
        let Some(one) = verdicts::standing(self.workspace)?
            .into_iter()
            .find(|one| one.judged.sentence == sentence && one.is_awaiting())
        else {
            return Ok(None);
        };
        let shown_at = clock::now_millis();
        self.show_verdict(heading, &one);
        let Some(answer) = self.ask(
            "update the spec (u), update the code (c), accept the divergence (a) or skip (s)?",
        ) else {
            return Ok(None);
        };
        let outcome = match answer.trim().to_ascii_lowercase().as_str() {
            "u" | "update-spec" => "update-spec",
            "c" | "update-code" => "update-code",
            "a" | "accept-divergence" => "accept-divergence",
            _ => return Ok(None),
        };
        let subject = Subject {
            kind: "verdict",
            id: one.object.clone(),
        };
        let duration = Some(clock::now_millis().saturating_sub(shown_at));
        let decision = decision_json(&subject, outcome, self.principal, "tty", duration);
        let name = match verdicts::direct(self.workspace, sentence, &one.object, &decision) {
            Ok(name) => {
                proposals::write_local_decision(self.workspace, &decision)?;
                name
            }
            Err(err) if err.code == OutcomeCode::WriteConflict => {
                self.say(&format!("  {}; review it again", plain(&err.detail)));
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        Ok(Some(json!({
            "id": name,
            "subject": decision["subject"],
            "sentence": sentence,
            "outcome": outcome,
            "satisfied": true,
        })))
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
            let recorded = record_policy_decision(self.workspace, subject, &decision)?;
            proposals::write_local_decision(self.workspace, &decision)?;
            recorded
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

pub fn conduct(
    workspace: &Path,
    principal: &str,
    input: &mut dyn BufRead,
    screen: &mut dyn Write,
) -> Result<Value> {
    let (items, unread) = listed(workspace, principal)?;
    let mut desk = Desk {
        workspace,
        principal,
        input,
        screen,
    };
    if let Some(detail) = unread {
        desk.say(&format!(
            "drift verdicts could not be read: {}",
            plain(&detail)
        ));
    }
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
            Item::Verdict(sentence) => (
                desk.verdict(&heading, sentence)?,
                json!({"kind": "verdict", "id": sentence}),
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
