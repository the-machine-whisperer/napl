use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::Path;

use serde_json::{json, Value};

use super::decisions::{
    approved_principals, decision_json, policy_decisions, proposal_subject, record_policy_decision,
    undecided_policy, Subject, ABSENT,
};
use super::policy::{failure_json, load_policy_file, policy_read, POLICY_FILE};
use super::presence::{probe, refusal};
use super::surfaces::{
    approve_proposal, change_lines, clipped, fingerprint, reject_proposal, waits, MAX_SHOWN_CHARS,
};
use super::{emit, refusal_body, REFUSED_EXIT};
use crate::amend::{amend, AmendInput};
use crate::cli::{resolve_workspace, CliResult};
use crate::disk;
use crate::error::{OutcomeCode, Result};
use crate::event_store::links::{self, EventLookup, PromptEvent};
use crate::event_store::{checkouts, clock, reader};
use crate::principal::principal;
use crate::proposals::{self, Proposal, APPROVED, CONFLICT, PROPOSED};
use crate::reconcile::{self, claims_only, Basis};
use crate::store_view::ObjectSource as _;
use crate::verdicts::{self, Standing};

const SHOWN_CODE_LINES: usize = 40;
const PAGE_ITEMS: usize = 10;
const AMENDED: &str = "amended";
const PAGE_QUESTION: &str =
    "approve (a 1 2, a all), reject (r 1), open one (its number) or leave the rest (enter)?";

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

struct Listed {
    id: String,
    face: Vec<String>,
    shown: String,
    moved: bool,
    refused: bool,
    entry: Option<Value>,
}

#[derive(Debug, PartialEq, Eq)]
enum Pick {
    Open(usize),
    Decide(BTreeMap<usize, bool>),
    Leave,
    Unclear,
}

fn pick(answer: &str, open: &[usize]) -> Pick {
    let answer = answer.to_ascii_lowercase();
    let words: Vec<&str> = answer
        .split(|ch: char| ch.is_whitespace() || ch == ',')
        .filter(|word| !word.is_empty())
        .collect();
    let numbered = |word: &str| {
        word.parse::<usize>()
            .ok()
            .and_then(|number| number.checked_sub(1))
            .filter(|at| open.contains(at))
    };
    match words.as_slice() {
        [] | ["s" | "skip"] => return Pick::Leave,
        [only] => {
            if let Some(at) = numbered(only) {
                return Pick::Open(at);
            }
        }
        _ => {}
    }
    let mut chosen = BTreeMap::new();
    let mut verb = None;
    let mut bare = false;
    for word in words {
        let approve = match word {
            "a" | "approve" | "y" | "yes" => Some(true),
            "r" | "reject" | "n" | "no" => Some(false),
            _ => None,
        };
        if approve.is_some() {
            if bare {
                return Pick::Unclear;
            }
            verb = approve;
            bare = true;
            continue;
        }
        let targets = if word == "all" {
            open.to_vec()
        } else {
            numbered(word).into_iter().collect()
        };
        let Some(approve) = verb.filter(|_| !targets.is_empty()) else {
            return Pick::Unclear;
        };
        for at in targets {
            if chosen.insert(at, approve).is_some_and(|was| was != approve) {
                return Pick::Unclear;
            }
        }
        bare = false;
    }
    if bare || chosen.is_empty() {
        Pick::Unclear
    } else {
        Pick::Decide(chosen)
    }
}

fn outcome_said(entry: &Value) -> String {
    if entry["outcome"] == "rejected" {
        return "rejected".to_string();
    }
    if entry["satisfied"] != true {
        return "approval recorded; the policy needs more".to_string();
    }
    let said = |member: &str| entry[member].as_str().map(plain);
    if let Some(reason) = said("unrealized") {
        format!("approved; nothing was written: {reason}")
    } else if let Some(reason) = said("superseded") {
        format!("approved; nothing landed: {reason}")
    } else if entry.get("landed").is_some() {
        "approved and landed".to_string()
    } else {
        "approved".to_string()
    }
}

fn facts(workspace: &Path, proposal: &Proposal, clip: bool) -> (Vec<String>, bool) {
    let mut lines = vec![format!("why: {}", plain(&proposal.summary()))];
    for event in proposals::linked_prompts(workspace, proposal) {
        let prompt = if clip {
            clipped(&event.prompt)
        } else {
            plain(&event.prompt)
        };
        lines.push(format!(
            "prompt {} ({}): {prompt}",
            plain(&event.id),
            plain(&event.harness)
        ));
    }
    if let Some(reason) = &proposal.reason {
        lines.push(format!(
            "note: {}; what follows is what would land now",
            plain(reason)
        ));
    }
    for overlap in proposal.overlaps() {
        lines.push(format!("conflict on: {}", plain(&overlap.base)));
        let side = |text: &Option<String>| text.as_deref().map_or("(removed)".to_string(), plain);
        lines.push(format!("  the module now says: {}", side(&overlap.current)));
        lines.push(format!(
            "  the proposal says:   {}",
            side(&overlap.proposed)
        ));
    }
    let (change, whole) = change_lines(workspace, proposal);
    lines.extend(change);
    (lines, whole)
}

fn titled(proposal: &Proposal) -> String {
    let verb = if claims_only(proposal) {
        "claims code for"
    } else {
        "amends"
    };
    format!(
        "proposal {} {verb} {}",
        proposal.id,
        plain(&proposal.module)
    )
}

fn face(workspace: &Path, proposal: &Proposal) -> (Vec<String>, bool) {
    let (facts, whole) = facts(workspace, proposal, true);
    let mut lines = vec![titled(proposal)];
    lines.extend(facts.iter().map(|line| format!("    {line}")));
    let chars: usize = lines.iter().map(|line| line.chars().count() + 1).sum();
    (lines, whole && chars <= MAX_SHOWN_CHARS)
}

fn answered(workspace: &Path) -> Result<BTreeMap<String, (String, Option<String>)>> {
    let scan = links::history(workspace).map_err(|err| disk::io(workspace, &err))?;
    Ok(reader::latest_dispositions(&scan.records)
        .into_iter()
        .filter_map(|(event, record)| {
            let disposition = record.value["disposition"].as_str()?.to_string();
            let reason = record.value["reason"].as_str().map(str::to_string);
            (disposition != AMENDED).then_some((event, (disposition, reason)))
        })
        .collect())
}

fn known_events(workspace: &Path, mut ids: Vec<String>) -> Result<Vec<PromptEvent>> {
    loop {
        match links::lookup(workspace, &ids).map_err(|err| disk::io(workspace, &err))? {
            EventLookup::Known(events) => return Ok(events),
            EventLookup::Unknown(missing) => ids.retain(|id| !missing.contains(id)),
            EventLookup::NoStore => return Ok(Vec::new()),
        }
    }
}

fn unexplained_lines(workspace: &Path) -> Result<Vec<String>> {
    let answered = answered(workspace)?;
    if answered.is_empty() {
        return Ok(Vec::new());
    }
    let mut events = known_events(workspace, answered.keys().cloned().collect())?;
    events.retain(|event| !event.edited_paths.is_empty());
    if events.is_empty() {
        return Ok(Vec::new());
    }
    events.sort_by(|left, right| right.id.cmp(&left.id));
    let proposals = proposals::load(workspace, None)?;
    let store = disk::open(workspace);
    let basis = Basis::new(&store, store.head()?.as_deref(), &proposals)?;
    let mut lines = Vec::new();
    for change in reconcile::changes(&basis, &reconcile::working_tree(workspace)?)? {
        let Some(event) = events
            .iter()
            .find(|event| event.edited_paths.contains(&change.path))
            .filter(|_| change.proposal.is_none())
        else {
            continue;
        };
        let Some((disposition, reason)) = answered.get(&event.id) else {
            continue;
        };
        let removed = match change.deleted {
            0 => String::new(),
            count => format!(" ({count} line(s) removed here)"),
        };
        lines.push(format!(
            "  {}:{}-{}{removed}",
            plain(&change.path),
            change.lines.0,
            change.lines.1
        ));
        lines.push(format!(
            "    prompt {}: {}",
            plain(&event.id),
            clipped(&event.prompt)
        ));
        lines.push(format!(
            "    answered {}: {}",
            plain(disposition),
            reason
                .as_deref()
                .map_or("no reason given".to_string(), plain)
        ));
    }
    Ok(lines)
}

fn unexplained(workspace: &Path) -> Vec<String> {
    let (heading, lines) = match unexplained_lines(workspace) {
        Ok(lines) if lines.is_empty() => return lines,
        Ok(lines) => (
            "changed lines no sentence explains, from prompts answered without an amendment (nothing is asked about them):"
                .to_string(),
            lines,
        ),
        Err(err) => (
            format!(
                "the changed lines could not be compared with the requirements: {}",
                plain(&err.detail)
            ),
            Vec::new(),
        ),
    };
    let mut section = vec![String::new(), heading];
    section.extend(lines);
    section
}

fn elsewhere(workspace: &Path) -> Vec<String> {
    checkouts::others(workspace)
        .iter()
        .filter(|other| other.drafts > 0)
        .map(|other| {
            format!(
                "{} draft(s) wait in another checkout of this repository, {}: run napl review there",
                other.drafts,
                plain(&other.root)
            )
        })
        .collect()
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

    fn print(&mut self, lines: &[String]) {
        for line in lines {
            self.say(line);
        }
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
        self.say(&format!("{heading} {}", titled(proposal)));
        for line in facts(self.workspace, proposal, false).0 {
            self.say(&format!("  {line}"));
        }
    }

    fn listing(&self, id: &str) -> Result<Option<Listed>> {
        let proposal = proposals::find(self.workspace, id)?;
        if proposal.state != PROPOSED || !waits_for(self.workspace, &proposal, self.principal) {
            return Ok(None);
        }
        let (face, whole) = face(self.workspace, &proposal);
        Ok(whole.then(|| Listed {
            id: id.to_string(),
            face,
            shown: fingerprint(self.workspace, &proposal),
            moved: false,
            refused: false,
            entry: None,
        }))
    }

    fn still(&self, item: &Listed) -> Option<Proposal> {
        proposals::find(self.workspace, &item.id)
            .ok()
            .filter(|proposal| {
                proposal.state == PROPOSED
                    && waits_for(self.workspace, proposal, self.principal)
                    && face(self.workspace, proposal).0 == item.face
            })
    }

    fn mark_moved(&self, items: &mut [Listed]) {
        for item in items.iter_mut().filter(|item| item.entry.is_none()) {
            item.moved |= proposals::find(self.workspace, &item.id)
                .map_or(true, |now| fingerprint(self.workspace, &now) != item.shown);
        }
    }

    fn keep_own_moves(&self, items: &mut [Listed]) {
        for item in items
            .iter_mut()
            .filter(|item| item.entry.is_none() && !item.moved)
        {
            match self.still(item) {
                Some(now) => item.shown = fingerprint(self.workspace, &now),
                None => item.moved = true,
            }
        }
    }

    fn group(
        &mut self,
        items: &mut [Listed],
        chosen: &BTreeMap<usize, bool>,
        shown_at: u64,
    ) -> Result<()> {
        for (&at, &approve) in chosen {
            let number = at + 1;
            let still = Some(&items[at])
                .filter(|item| !item.moved)
                .and_then(|item| self.still(item));
            let Some(proposal) = still else {
                items[at].moved = true;
                items[at].refused = true;
                self.say(&format!(
                    "{number}: not decided, the proposal or its module changed since the page was printed; open {number} to see it as it is now"
                ));
                continue;
            };
            let duration = Some(clock::now_millis().saturating_sub(shown_at));
            let entry = if approve {
                approve_proposal(self.workspace, self.principal, proposal, "tty", duration)?
            } else {
                reject_proposal(self.workspace, self.principal, &proposal, "tty", duration)?
            };
            self.say(&format!("{number}: {}", outcome_said(&entry)));
            items[at].entry = Some(entry);
        }
        Ok(())
    }

    fn page(&mut self, heading: &str, items: &mut [Listed], after: &[String]) -> Result<()> {
        self.say(heading);
        for (at, item) in items.iter().enumerate() {
            self.say("");
            self.say(&format!("[{}] {}", at + 1, item.face[0]));
            self.print(&item.face[1..]);
        }
        self.print(after);
        let shown_at = clock::now_millis();
        loop {
            let open: Vec<usize> = (0..items.len())
                .filter(|at| items[*at].entry.is_none())
                .collect();
            if open.is_empty() {
                return Ok(());
            }
            self.say("");
            let Some(answer) = self.ask(PAGE_QUESTION) else {
                return Ok(());
            };
            let pick = pick(&answer, &open);
            self.mark_moved(items);
            match pick {
                Pick::Leave => return Ok(()),
                Pick::Unclear => self.say(
                    "nothing was decided: give a or r and then numbers that are still open, or all",
                ),
                Pick::Open(at) => {
                    let heading = format!("{}/{}", at + 1, items.len());
                    items[at].entry = self.proposal(&heading, &items[at].id)?;
                }
                Pick::Decide(chosen) => self.group(items, &chosen, shown_at)?,
            }
            self.keep_own_moves(items);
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
                self.choose(!claims_only(&proposal))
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
    desk.print(&elsewhere(workspace));
    let mut after = unexplained(workspace);
    let mut pageable = Vec::new();
    for item in &items {
        if let Item::Proposal(id) = item {
            if desk.listing(id)?.is_some() {
                pageable.push((item, id.as_str()));
            }
        }
    }
    if pageable.len() < 2 {
        pageable.clear();
    }
    let mut alone: Vec<&Item> = items
        .iter()
        .filter(|item| !pageable.iter().any(|(paged, _)| paged == item))
        .collect();
    let proposals_alone = alone
        .iter()
        .filter(|item| matches!(item, Item::Proposal(_)))
        .count();
    let pages = pageable.len().div_ceil(PAGE_ITEMS);
    let mut decided: Vec<Value> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    for (index, ids) in pageable.chunks(PAGE_ITEMS).enumerate() {
        let mut page = Vec::new();
        for (item, id) in ids {
            match desk.listing(id)? {
                Some(listed) => page.push(listed),
                None => {
                    let others = alone
                        .iter()
                        .position(|one| !matches!(one, Item::Proposal(_)));
                    alone.insert(others.unwrap_or(alone.len()), *item);
                }
            }
        }
        if page.is_empty() {
            continue;
        }
        let mut trailer = Vec::new();
        if index + 1 == pages {
            if proposals_alone > 0 {
                trailer.extend([
                    String::new(),
                    format!("{proposals_alone} more proposal(s) are asked about on their own next: in conflict, too long to show in full, or approved already"),
                ]);
            }
            trailer.append(&mut after);
        }
        let noun = if page.len() == 1 {
            "proposal"
        } else {
            "proposals"
        };
        let heading = format!("page {}/{pages}: {} {noun}", index + 1, page.len());
        desk.page(&heading, &mut page, &trailer)?;
        for item in page {
            match item.entry {
                Some(entry) => decided.push(entry),
                None => {
                    let mut name = json!({"kind": "proposal", "id": item.id});
                    if item.refused {
                        name["reason"] = json!("changed-since-shown");
                    }
                    skipped.push(name);
                }
            }
        }
    }
    for (index, item) in alone.iter().enumerate() {
        let heading = format!("{}/{}", pageable.len() + index + 1, items.len());
        if !matches!(item, Item::Proposal(_)) {
            desk.print(&std::mem::take(&mut after));
        }
        if pages > 0 {
            desk.say("");
        }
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
    desk.print(&after);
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
