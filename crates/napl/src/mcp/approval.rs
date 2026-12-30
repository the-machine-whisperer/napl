use std::path::Path;

use serde_json::{json, Value};

use super::common::{delimit, delimited};
use crate::event_store::clock;
use crate::landing::CLAIMS_GONE;
use crate::review::surfaces::{self, Offer, ELICITATION};
use crate::review::Probe;

pub const REQUEST_KEY: &str = "approval";
const APPROVE: &str = "approve";
const REJECT: &str = "reject";
const LATER: &str = "later";

const WAITS: &str = "no decision was made in your client; it waits for a person in napl review";
const REJECTED_HINT: &str =
    "the person rejected it in your client; do not send the same amendment again";
const APPROVED_HINT: &str = "a person approved it in your client and the prose is in the module; write the code, then land both with napl add and napl commit";
const LANDED_HINT: &str = "a person approved it in your client and it landed";
const SUPERSEDED_HINT: &str = "nothing waits: the committed module already says this";
const CLAIMS_GONE_HINT: &str = "a person approved it in your client and nothing was recorded: no claim still holds, because the claimed lines were rewritten or the module no longer says their sentences; call napl_propose again with no-spec-change to see the lines as they stand";
const MORE_HINT: &str =
    "one approval is recorded and the policy needs more; the proposal still waits";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub call: Value,
    pub asked: String,
    pub proposal: String,
    pub shown: String,
    pub since: u64,
    pub answer: Value,
}

impl Waiting {
    pub fn new(call: Value, asked: String, answer: Value, offer: &Offer) -> Self {
        Waiting {
            call,
            asked,
            proposal: answer["proposalId"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            shown: offer.shown.clone(),
            since: clock::now_millis(),
            answer,
        }
    }
}

pub fn elicits(capabilities: Option<&Value>) -> bool {
    capabilities
        .and_then(|capabilities| capabilities.get("elicitation"))
        .and_then(Value::as_object)
        .is_some_and(|modes| modes.is_empty() || modes.contains_key("form"))
}

fn hint(answer: &mut Value, text: &str) {
    let before = answer["policy"]["approveHint"].as_str().unwrap_or_default();
    let joined = if before.is_empty() {
        text.to_string()
    } else {
        format!("{before}; {text}")
    };
    answer["policy"]["approveHint"] = json!(joined);
}

pub fn offered(workspace: &Path, probe: Probe, answer: &mut Value) -> Option<Offer> {
    let waits = answer["outcome"] == "proposed" && answer["policy"]["needsApproval"] == true;
    let id = answer["proposalId"].as_str().filter(|_| waits)?.to_string();
    if let Some((reason, _)) = surfaces::bars(ELICITATION, probe) {
        hint(
            answer,
            &format!("approval inside your client is refused here ({reason}): a person approves it in napl review, in their own terminal"),
        );
        return None;
    }
    match surfaces::offer(workspace, &id) {
        Ok(offer) => offer,
        Err(err) => {
            hint(
                answer,
                &format!(
                    "it cannot be offered in your client ({}); a person approves it in napl review",
                    delimited(&err.detail)
                ),
            );
            None
        }
    }
}

pub fn request(offer: &Offer) -> Value {
    json!({
        "method": "elicitation/create",
        "params": {
            "mode": "form",
            "message": offer.message,
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "decision": {"type": "string", "title": "Decision", "enum": [LATER, REJECT, APPROVE]},
                },
                "required": ["decision"],
            },
        },
    })
}

fn chosen(response: Option<&Value>) -> Option<bool> {
    let response = response?;
    if response["action"] != "accept" {
        return None;
    }
    match response["content"]["decision"].as_str()? {
        APPROVE => Some(true),
        REJECT => Some(false),
        _ => None,
    }
}

fn approved(answer: &mut Value, entry: &Value) {
    let (outcome, needs_approval, text) = if entry["satisfied"] != true {
        ("proposed", true, MORE_HINT.to_string())
    } else if entry.get("landed").is_some() {
        ("landed", false, LANDED_HINT.to_string())
    } else if entry["superseded"] == CLAIMS_GONE {
        ("proposed", false, CLAIMS_GONE_HINT.to_string())
    } else if entry.get("superseded").is_some() {
        ("proposed", false, SUPERSEDED_HINT.to_string())
    } else if let Some(reason) = entry["unrealized"].as_str() {
        (
            "proposed",
            false,
            format!(
                "it is approved and nothing was written: {}",
                delimited(reason)
            ),
        )
    } else {
        ("proposed", false, APPROVED_HINT.to_string())
    };
    answer["outcome"] = json!(outcome);
    answer["policy"]["needsApproval"] = json!(needs_approval);
    answer["policy"]["approveHint"] = json!(text);
    if outcome == "landed" || entry["superseded"] == CLAIMS_GONE {
        if let Some(members) = answer.as_object_mut() {
            for waiting in ["unclaimed", "hint", "attribution"] {
                members.remove(waiting);
            }
        }
    }
    for member in ["agentsBlockRefused", "provenanceRefused", "unclaimed"] {
        if let Some(detail) = entry.get(member) {
            answer[member] = detail.clone();
            delimit(&mut answer[member]);
        }
    }
}

pub fn settled(
    workspace: &Path,
    probe: Probe,
    waiting: Waiting,
    response: Option<&Value>,
) -> Value {
    let mut answer = waiting.answer;
    let Some(approve) = chosen(response) else {
        answer["policy"]["approveHint"] = json!(WAITS);
        return answer;
    };
    let decided = surfaces::decide_shown(
        workspace,
        &waiting.proposal,
        Some(&waiting.shown),
        approve,
        ELICITATION,
        probe,
        Some(clock::now_millis().saturating_sub(waiting.since)),
    );
    match decided {
        Ok(entry) if approve => approved(&mut answer, &entry),
        Ok(_) => {
            answer["policy"]["needsApproval"] = json!(false);
            answer["policy"]["approveHint"] = json!(REJECTED_HINT);
        }
        Err(err) => {
            answer["policy"]["approveHint"] = json!(format!(
                "the decision was not recorded: {}; it waits for a person in napl review",
                delimited(&err.detail)
            ));
        }
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_that_no_longer_hold_are_not_worded_as_already_said() {
        let mut answer = json!({"outcome": "proposed", "attribution": [], "policy": {}});

        approved(
            &mut answer,
            &json!({"satisfied": true, "superseded": CLAIMS_GONE}),
        );

        let hint = answer["policy"]["approveHint"].as_str().unwrap();
        assert!(hint.contains("nothing was recorded"), "{hint}");
        assert!(answer.get("attribution").is_none(), "{answer}");
    }
}
