use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use napl_store::store_hash::canonical_json;
use serde_json::{json, Value};

use crate::closure::Load;
use crate::objects::{self, frame, sha256_hex, Object};
use crate::outcome::Result;
use crate::workspace::Workspace;

pub const DRAFT_DIR: &str = "proto-mcp/proposals";
pub const DECISION_DIR: &str = "proto-review/decisions";
pub const LANDED_DIR: &str = "proto-sas/landed";
pub const POLICY_FILE: &str = "policy.json";
const HISTORY_LIMIT: usize = 100_000;

#[derive(Debug, Clone, PartialEq)]
pub struct Proposal {
    pub id: String,
    pub object: Object,
    pub decisions: Vec<Object>,
}

#[derive(Debug, Default)]
pub struct Plan {
    pub pending: Vec<Proposal>,
    pub landed: Vec<String>,
    pub skipped: Vec<(String, &'static str)>,
}

struct Rule {
    needed: u64,
    approvers: Vec<String>,
}

fn json_files(dir: &Path) -> Vec<(PathBuf, Value)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(PathBuf, Value)> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().and_then(|extension| extension.to_str()) == Some("json"))
        .filter_map(|path| {
            let value = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
            Some((path, value))
        })
        .collect();
    found.sort_by(|left, right| left.0.cmp(&right.0));
    found
}

fn rule(napl: &Path) -> Option<Rule> {
    let value: Value = match fs::read(napl.join(POLICY_FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).ok()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(_) => return None,
    };
    if !value.is_object() || value.get("v").is_some_and(|v| *v != 1) {
        return None;
    }
    let review = &value["review"];
    let needed = match review.get("minApprovals") {
        None => 1,
        Some(count) => count.as_u64().filter(|count| (1..=10).contains(count))?,
    };
    let approvers = match review.get("approvers") {
        None => vec!["author".to_string()],
        Some(list) => list
            .as_array()?
            .iter()
            .map(|entry| entry.as_str().map(str::to_string))
            .collect::<Option<Vec<String>>>()?,
    };
    Some(Rule { needed, approvers })
}

fn approving<'a>(
    rule: &Rule,
    id: &str,
    decisions: &'a [(PathBuf, Value)],
) -> Option<Vec<&'a (PathBuf, Value)>> {
    let approved: Vec<&(PathBuf, Value)> = decisions
        .iter()
        .filter(|(_, decision)| {
            decision["subject"]["kind"] == "proposal"
                && decision["subject"]["id"] == id
                && decision["outcome"] == "approved"
                && decision["surface"].as_str() != Some("auto-policy")
                && decision["principal"].as_str().is_some_and(|principal| {
                    rule.approvers.iter().any(|approver| {
                        approver == "author"
                            || approver.strip_prefix("principal:") == Some(principal)
                    })
                })
        })
        .collect();
    let principals: BTreeSet<&str> = approved
        .iter()
        .filter_map(|(_, decision)| decision["principal"].as_str())
        .collect();
    u64::try_from(principals.len())
        .is_ok_and(|have| have >= rule.needed)
        .then_some(approved)
}

fn civil(seconds: u64) -> String {
    let days = seconds / 86_400 + 719_468;
    let (era, day_of_era) = (days / 146_097, days % 146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    let clock = seconds % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        clock / 3_600,
        clock / 60 % 60,
        clock % 60
    )
}

fn recorded_at(path: &Path, decision: &Value) -> String {
    if let Some(at) = decision["at"].as_str() {
        return at.to_string();
    }
    let modified = fs::metadata(path)
        .and_then(|data| data.modified())
        .unwrap_or(UNIX_EPOCH);
    civil(SystemTime::duration_since(&modified, UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs()))
}

fn value_of(name: &str, load: &mut Load<'_>) -> Result<Option<Value>> {
    match load(name)? {
        Some(bytes) => objects::parse(name, bytes)?.value().map(Some),
        None => Ok(None),
    }
}

fn prompt_of(snapshot: &Value, module: &str, load: &mut Load<'_>) -> Result<Option<String>> {
    let states: Vec<&str> = match snapshot["states"].as_array() {
        Some(states) => states
            .iter()
            .filter(|state| state["module"] == module)
            .filter_map(|state| state["state"].as_str())
            .collect(),
        None => snapshot["root"][module]["moduleState"]
            .as_str()
            .into_iter()
            .collect(),
    };
    for name in states {
        let Some(state) = value_of(name, load)? else {
            continue;
        };
        let blob = state["prompt"]
            .as_str()
            .or_else(|| state["promptBlob"].as_str());
        let Some(blob) = blob else { continue };
        let Some(bytes) = load(blob)? else { continue };
        return Ok(Some(sha256_hex(objects::parse(blob, bytes)?.payload())));
    }
    Ok(None)
}

fn base_snapshot(
    head: &str,
    module: &str,
    prompt_hash: &str,
    load: &mut Load<'_>,
) -> Result<Option<String>> {
    let mut queue = VecDeque::from([head.to_string()]);
    let mut seen = BTreeSet::new();
    let mut oldest = None;
    while let Some(name) = queue.pop_front() {
        if seen.len() >= HISTORY_LIMIT || !seen.insert(name.clone()) {
            continue;
        }
        let Some(snapshot) = value_of(&name, load)? else {
            continue;
        };
        if prompt_of(&snapshot, module, load)?.as_deref() == Some(prompt_hash) {
            oldest = Some(name);
        }
        let parents = snapshot["parents"].as_array().into_iter().flatten();
        queue.extend(parents.filter_map(|parent| parent.as_str().map(str::to_string)));
    }
    Ok(oldest)
}

fn decision_object(path: &Path, decision: &Value, proposal: &str) -> Object {
    let body = json!({
        "v": 1,
        "subject": {"kind": "proposal", "id": proposal},
        "outcome": "approved",
        "principal": decision["principal"],
        "surface": decision["surface"],
        "at": recorded_at(path, decision),
    });
    frame("decision", &canonical_json(&body))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn plan(workspace: &Workspace, head: &str, load: &mut Load<'_>) -> Result<Plan> {
    let napl = workspace.napl();
    let landed: BTreeSet<String> = json_files(&napl.join(LANDED_DIR))
        .iter()
        .filter_map(|(path, _)| path.file_stem()?.to_str().map(str::to_string))
        .collect();
    let mut plan = Plan {
        landed: landed.iter().filter(|id| valid_id(id)).cloned().collect(),
        ..Plan::default()
    };
    let drafts = json_files(&napl.join(DRAFT_DIR));
    if drafts.is_empty() {
        return Ok(plan);
    }
    let decisions = json_files(&napl.join(DECISION_DIR));
    let rule = rule(&napl);
    for (_, draft) in drafts {
        let Some(id) = draft["id"].as_str().filter(|id| valid_id(id)) else {
            continue;
        };
        if landed.contains(id) {
            continue;
        }
        let Some(rule) = &rule else {
            plan.skipped.push((id.to_string(), "policy-invalid"));
            continue;
        };
        let Some(approved) = approving(rule, id, &decisions) else {
            continue;
        };
        let (Some(module), Some(prompt_hash)) = (draft["module"].as_str(), draft["base"].as_str())
        else {
            plan.skipped.push((id.to_string(), "draft-malformed"));
            continue;
        };
        let Some(base) = base_snapshot(head, module, prompt_hash, load)? else {
            plan.skipped.push((id.to_string(), "base-not-committed"));
            continue;
        };
        let mut body = draft.clone();
        body["base"] = json!(base);
        body["promptHash"] = json!(prompt_hash);
        let object = frame("proposal", &canonical_json(&body));
        let decisions = approved
            .iter()
            .map(|(path, decision)| decision_object(path, decision, &object.name))
            .collect();
        plan.pending.push(Proposal {
            id: id.to_string(),
            object,
            decisions,
        });
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::civil;

    #[test]
    fn seconds_since_the_epoch_print_as_rfc_3339() {
        assert_eq!(civil(0), "1970-01-01T00:00:00Z");
        assert_eq!(civil(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(civil(1_798_243_199), "2026-12-25T23:59:59Z");
    }
}
