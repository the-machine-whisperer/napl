use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::decisions::{approved_principals, decision_json, is_decided, list_decisions, write_decision, Subject};
use super::policy::{failure_json, load_policy_file, policy_read};
use super::presence::{principal, probe, refusal};
use super::{emit, refusal_body, REFUSED_EXIT};
use crate::cli::{resolve_workspace, CliResult};
use crate::error::Result;
use crate::mcp_proto::DRAFT_DIR;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub subject: Subject,
    pub title: String,
}

fn proposal_files(workspace: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(workspace.join(DRAFT_DIR).join("proposals")) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .collect();
    paths.sort();
    paths
}

pub fn drafted_proposals(workspace: &Path) -> Vec<Value> {
    proposal_files(workspace)
        .iter()
        .filter_map(|path| std::fs::read(path).ok())
        .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|proposal| proposal["id"].is_string())
        .collect()
}

pub fn pending_items(workspace: &Path, policy_hash: Option<&str>, decisions: &[Value]) -> Vec<Item> {
    let mut items: Vec<Item> = drafted_proposals(workspace)
        .iter()
        .filter(|proposal| !is_decided(decisions, "proposal", proposal["id"].as_str().unwrap_or_default()))
        .map(|proposal| Item {
            subject: Subject {
                kind: "proposal",
                id: proposal["id"].as_str().unwrap_or_default().to_string(),
            },
            title: format!(
                "amend {}: {}",
                proposal["module"].as_str().unwrap_or("unknown module"),
                proposal["rationale"].as_str().unwrap_or("no rationale given")
            ),
        })
        .collect();
    if let Some(hash) = policy_hash.filter(|hash| !is_decided(decisions, "policy", hash)) {
        items.push(Item {
            subject: Subject {
                kind: "policy",
                id: hash.to_string(),
            },
            title: "the policy file changes who may approve and what lands without review".to_string(),
        });
    }
    items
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
        .filter(|principal| approvers.iter().any(|approver| counts_for(approver, principal)))
        .count();
    u64::try_from(counted).is_ok_and(|have| have >= needed)
}

fn verdict_of(answer: &str) -> Option<&'static str> {
    match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Some("approved"),
        "n" | "no" => Some("rejected"),
        _ => None,
    }
}

pub fn conduct(
    workspace: &Path,
    effective: &Value,
    items: &[Item],
    principal: &str,
    input: &mut dyn BufRead,
    prompts: &mut dyn Write,
) -> Result<Value> {
    let mut decided: Vec<Value> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    let mut input_ended = false;
    for (index, item) in items.iter().enumerate() {
        let subject = json!({"kind": item.subject.kind, "id": item.subject.id});
        if input_ended {
            skipped.push(subject);
            continue;
        }
        write!(
            prompts,
            "{}/{} {} {}: {}\napprove (y), reject (n) or skip (s)? ",
            index + 1,
            items.len(),
            item.subject.kind,
            item.subject.id,
            item.title
        )
        .and_then(|()| prompts.flush())
        .ok();
        let mut answer = String::new();
        if input.read_line(&mut answer).unwrap_or(0) == 0 {
            input_ended = true;
            skipped.push(subject);
            continue;
        }
        let Some(outcome) = verdict_of(&answer) else {
            skipped.push(subject);
            continue;
        };
        let decision = decision_json(&item.subject, outcome, principal, "tty");
        let id = write_decision(workspace, &decision)?;
        let all = list_decisions(workspace);
        let approved = outcome == "approved" && satisfied(effective, &all, item.subject.kind, &item.subject.id);
        let entry = json!({
            "id": id,
            "subject": subject,
            "outcome": outcome,
            "satisfied": approved,
        });
        #[cfg(feature = "proto-sas")]
        let entry = crate::commit::landing::annotate(entry, workspace, item.subject.kind, &item.subject.id, approved);
        decided.push(entry);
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
    let (effective, hash) = match load_policy_file(&workspace) {
        Ok(loaded) => loaded,
        Err(failure) => return Ok(emit(&failure_json(&failure, "working-tree"), failure.exit_code)),
    };
    let decisions = list_decisions(&workspace);
    let items = pending_items(&workspace, hash.as_deref(), &decisions);
    let stdin = std::io::stdin();
    let mut body = conduct(
        &workspace,
        &effective,
        &items,
        &principal(),
        &mut stdin.lock(),
        &mut std::io::stderr(),
    )?;
    body["policy"] = policy_read("working-tree", hash.as_deref(), &effective, None);
    Ok(emit(&body, 0))
}
