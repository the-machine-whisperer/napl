use std::io::Read as _;
use std::path::Path;

use napl_store::hash::content_hash;
use serde_json::{json, Value};

use super::decisions::{approved_principals, is_decided, list_decisions};
use super::policy::{failure_json, parse_policy, policy_read, POLICY_FILE};
use super::review::drafted_proposals;
use super::{emit, refusal_body, FINDINGS_EXIT};
use crate::cli::{flag, has_switch, resolve_workspace, CliResult};
use crate::error::{error, OutcomeCode, Result};

const NOT_EVALUATED: [&str; 2] = ["transition-undecided", "fsck-failed"];

fn read_base(cwd: &Path, location: &str) -> Result<Vec<u8>> {
    let mut bytes: Vec<u8> = Vec::new();
    if location == "-" {
        std::io::stdin()
            .read_to_end(&mut bytes)
            .map_err(|err| error(OutcomeCode::IoError, format!("the base policy on standard input is unreadable: {err}")))?;
    } else {
        bytes = std::fs::read(cwd.join(location))
            .map_err(|err| error(OutcomeCode::IoError, format!("{location} is unreadable: {err}")))?;
    }
    Ok(bytes)
}

fn head_decided(workspace: &Path, head: &[u8]) -> bool {
    std::str::from_utf8(head).is_ok_and(|text| {
        !approved_principals(&list_decisions(workspace), "policy", &content_hash(text)).is_empty()
    })
}

fn level_of(effective: &Value, state: &str) -> String {
    effective["ci"]["pendingProposals"][state].as_str().unwrap_or("fail").to_string()
}

fn pending_findings(workspace: &Path, effective: &Value) -> Vec<Value> {
    let decisions = list_decisions(workspace);
    let ids: Vec<String> = drafted_proposals(workspace)
        .iter()
        .filter_map(|proposal| proposal["id"].as_str().map(str::to_string))
        .collect();
    let undecided = ids.iter().filter(|id| !is_decided(&decisions, "proposal", id)).count();
    let approved = ids
        .iter()
        .filter(|id| !approved_principals(&decisions, "proposal", id).is_empty())
        .count();
    [("proposed", undecided), ("approvedUnrealized", approved)]
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(state, count)| {
            json!({
                "code": "pending-proposals",
                "state": state,
                "count": count,
                "level": level_of(effective, state),
            })
        })
        .collect()
}

pub fn run_spec_sync(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let location = flag(args, "--base-policy")?;
    let absent = has_switch(args, "--base-policy-absent");
    if location.is_some() == absent {
        return Ok(emit(
            &refusal_body(
                "policy-input-absent",
                "base-policy-input",
                "give exactly one of --base-policy <file|-> and --base-policy-absent",
                2,
            ),
            2,
        ));
    }
    let workspace = resolve_workspace(cwd, args)?;
    let (source, base_bytes) = match &location {
        Some(path) => ("base-commit", Some(read_base(cwd, path)?)),
        None => ("base-absent", None),
    };
    let (effective, base_hash) = match &base_bytes {
        Some(bytes) => match parse_policy(bytes) {
            Ok(effective) => (
                effective,
                std::str::from_utf8(bytes).ok().map(content_hash),
            ),
            Err(failure) => return Ok(emit(&failure_json(&failure, source), failure.exit_code)),
        },
        None => match parse_policy(br#"{"v":1}"#) {
            Ok(effective) => (effective, None),
            Err(failure) => return Ok(emit(&failure_json(&failure, source), failure.exit_code)),
        },
    };
    let head = std::fs::read(workspace.join(POLICY_FILE)).ok();
    let head_changed = head.as_deref() != base_bytes.as_deref();
    let mut findings: Vec<Value> = Vec::new();
    if let Some(bytes) = head.as_deref().filter(|_| head_changed) {
        if !head_decided(&workspace, bytes) {
            findings.push(json!({
                "code": "policy-changed-undecided",
                "level": "fail",
                "path": POLICY_FILE,
            }));
        }
    }
    findings.extend(pending_findings(&workspace, &effective));
    let failing = findings.iter().any(|finding| finding["level"] == "fail");
    let body = json!({
        "v": 1,
        "outcome": if failing { "findings" } else { "success" },
        "policy": policy_read(source, base_hash.as_deref(), &effective, Some(head_changed)),
        "findings": findings,
        "notEvaluated": NOT_EVALUATED,
    });
    Ok(emit(&body, if failing { FINDINGS_EXIT } else { 0 }))
}
