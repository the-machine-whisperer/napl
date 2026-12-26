use std::path::Path;

use napl_store::hash::content_hash;
use serde_json::{json, Value};

use super::common::{answered_or_refused, failed, members, root, text, usage};
use crate::amend::Refusal;
use crate::canon::canonical_bytes;
use crate::event_store::links::{self, EventLookup};
use crate::principal::principal;
use crate::review::{decision_json, Subject};
use crate::scrub::scrub;
use crate::verdicts;

const MAX_TEXT_CHARS: usize = 2_000;
const ID_HEX: usize = 16;

pub fn napl_note_decision(workspace: Option<&Path>, arguments: &Value) -> Result<Value, Refusal> {
    let map = members(
        arguments,
        "napl_note_decision",
        &["kind", "question", "answerPromptEventId", "summary"],
    )?;
    if map.get("kind").and_then(Value::as_str) != Some("question") {
        return Err(usage(
            "kind",
            "kind is question: this tool records an answered question only; approvals and drift directions are made by a person in napl review",
        ));
    }
    let question = text(map, "question", MAX_TEXT_CHARS)?;
    let event = text(map, "answerPromptEventId", MAX_TEXT_CHARS)?;
    let summary = text(map, "summary", MAX_TEXT_CHARS)?;
    let workspace = root(workspace)?;
    let ids = [event.to_string()];
    let known = links::lookup(workspace, &ids).map_err(|err| {
        Refusal::new(
            "io-error",
            "answerPromptEventId",
            format!("the local event store is not usable: {err}"),
        )
    })?;
    if !matches!(known, EventLookup::Known(_)) {
        return Err(Refusal::new(
            "reference-unresolvable",
            "answerPromptEventId",
            "no captured prompt event has that id; use the id in napl's note on the prompt that answered",
        ));
    }
    let (question, _) = scrub(workspace, question).map_err(|err| failed("question", err))?;
    let (summary, _) = scrub(workspace, summary).map_err(|err| failed("summary", err))?;
    let asked = json!({"question": question, "answerPromptEventId": event});
    let id = format!(
        "q-{}",
        &content_hash(&String::from_utf8_lossy(&canonical_bytes(&asked)))[..ID_HEX]
    );
    if let Some(name) = verdicts::answer(workspace, &id) {
        return Ok(json!({"decisionId": name}));
    }
    let subject = Subject {
        kind: "question",
        id: id.clone(),
    };
    let mut decision = decision_json(&subject, "answered", &principal(workspace).id, "tty", None);
    decision["note"] = json!(format!(
        "question: {question}\nanswer (prompt {event}): {summary}"
    ));
    let name = verdicts::record_answer(workspace, &id, &decision)
        .map_err(|err| failed("workspace", err))?;
    Ok(json!({"decisionId": name}))
}

pub fn definition() -> Value {
    json!({
        "name": "napl_note_decision",
        "title": "Record an answered question",
        "description": "Record that a person answered a question you asked, naming the prompt event that holds the answer. It records nothing else: it cannot approve a proposal or choose a drift direction.",
        "inputSchema": {
            "type": "object",
            "required": ["kind", "question", "answerPromptEventId", "summary"],
            "additionalProperties": false,
            "properties": {
                "kind": {"enum": ["question"]},
                "question": {"type": "string", "maxLength": MAX_TEXT_CHARS},
                "answerPromptEventId": {"type": "string"},
                "summary": {"type": "string", "maxLength": MAX_TEXT_CHARS},
            },
        },
        "outputSchema": answered_or_refused(json!({
            "type": "object",
            "required": ["decisionId"],
            "properties": {"decisionId": {"type": "string"}},
        })),
    })
}
