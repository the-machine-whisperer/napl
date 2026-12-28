//! What a payload of each contract-5 record kind must hold.
//!
//! The read verifier proves an object's bytes against its name and stops
//! there. This is the second question, asked before an object is published and
//! again by an integrity pass: whether the payload is the record its kind says
//! it is. Pure, like the verifier.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

use crate::store_hash::{envelope_bytes, ObjectKind};
use crate::store_linemap::object;

/// The first contract whose snapshots name their parents.
pub const PARENTED_CONTRACT: u64 = 5;

/// The most parents a snapshot names.
pub const MAX_SNAPSHOT_PARENTS: usize = 2;

const OPS: [&str; 6] = [
    "add-sentence",
    "modify-sentence",
    "remove-sentence",
    "add-section",
    "rename-section",
    "remove-section",
];

const SUBJECTS: [&str; 6] = [
    "proposal",
    "verdict",
    "conflict",
    "question",
    "policy",
    "spec-text",
];

const OUTCOMES: [&str; 8] = [
    "approved",
    "rejected",
    "edited",
    "update-spec",
    "update-code",
    "accept-divergence",
    "resolved",
    "answered",
];

const SURFACES: [&str; 6] = [
    "tty",
    "elicitation",
    "ide",
    "pr-review",
    "auto-policy",
    "web",
];

const VERDICTS: [&str; 4] = ["consistent", "code-deviates", "spec-outdated", "unclear"];

type Check = Result<(), String>;

/// Whether a payload is a valid record of its kind, with the first reason it is
/// not. A kind with no rule here, and a snapshot from before contract 5, passes.
pub fn validate_payload(kind: ObjectKind, payload: &[u8]) -> Check {
    if kind == ObjectKind::LineMap {
        return object::decode(&envelope_bytes(kind, payload))
            .map(|_| ())
            .map_err(|error| format!("not a line map: {error:?}"));
    }
    let rule: fn(&Record) -> Check = match kind {
        ObjectKind::Proposal => proposal,
        ObjectKind::Decision => decision,
        ObjectKind::Provenance => provenance,
        ObjectKind::Verdict => verdict,
        ObjectKind::VerdictDetail => verdict_detail,
        ObjectKind::Migration => migration,
        ObjectKind::Snapshot => snapshot,
        ObjectKind::ClaimLines => claim_lines,
        _ => return Ok(()),
    };
    let value: Value =
        serde_json::from_slice(payload).map_err(|error| format!("not JSON: {error}"))?;
    let fields = value.as_object().ok_or("not a JSON object")?;
    rule(&Record { fields })
}

struct Record<'a> {
    fields: &'a Map<String, Value>,
}

impl<'a> Record<'a> {
    fn of(value: &'a Value, what: &str) -> Result<Record<'a>, String> {
        value
            .as_object()
            .map(|fields| Record { fields })
            .ok_or_else(|| format!("{what} is not an object"))
    }

    fn only(&self, members: &[&str]) -> Check {
        match self
            .fields
            .keys()
            .find(|key| !members.contains(&key.as_str()))
        {
            Some(unknown) => Err(format!("unknown member {unknown:?}")),
            None => Ok(()),
        }
    }

    fn get(&self, key: &str) -> Option<&'a Value> {
        self.fields.get(key).filter(|value| !value.is_null())
    }

    fn need(&self, key: &str, wanted: &str, holds: fn(&Value) -> bool) -> Check {
        match self.get(key) {
            Some(value) if holds(value) => Ok(()),
            _ => Err(format!("{key:?} must be {wanted}")),
        }
    }

    fn may(&self, key: &str, wanted: &str, holds: fn(&Value) -> bool) -> Check {
        match self.get(key) {
            Some(value) if !holds(value) => Err(format!("{key:?} must be {wanted}")),
            _ => Ok(()),
        }
    }

    fn number(&self, key: &str, wanted: u64) -> Check {
        match self.get(key).and_then(Value::as_u64) {
            Some(found) if found == wanted => Ok(()),
            _ => Err(format!("{key:?} must be {wanted}")),
        }
    }

    fn one_of(&self, key: &str, allowed: &[&str]) -> Check {
        match self.get(key).and_then(Value::as_str) {
            Some(found) if allowed.contains(&found) => Ok(()),
            _ => Err(format!("{key:?} must be one of {}", allowed.join(", "))),
        }
    }

    fn list(&self, key: &str) -> Result<&'a [Value], String> {
        self.get(key)
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .ok_or_else(|| format!("{key:?} must be a list"))
    }

    fn paths(&self, key: &str) -> BTreeSet<&'a String> {
        self.get(key)
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(Map::keys)
            .collect()
    }

    fn record(&self, key: &str) -> Result<Record<'a>, String> {
        Record::of(self.get(key).unwrap_or(&Value::Null), key)
    }
}

fn is_hash(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        text.len() == 64
            && text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn is_text(value: &Value) -> bool {
    value.is_string()
}

fn is_named(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !text.is_empty())
}

fn is_objects(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_object))
}

fn is_hashes(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(is_hash))
}

fn is_hash_map(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|entries| entries.values().all(is_hash))
}

fn is_sentence(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        text.split_once('#')
            .and_then(|(module, rest)| Some((module, rest.rsplit_once('/')?)))
            .is_some_and(|(module, (anchor, sentence))| {
                !module.is_empty() && !anchor.is_empty() && !sentence.is_empty()
            })
    })
}

fn proposal(record: &Record) -> Check {
    record.only(&[
        "v",
        "id",
        "base",
        "basePrompt",
        "resultPrompt",
        "module",
        "modulePath",
        "ops",
        "attribution",
        "claimFiles",
        "claimLines",
        "disposition",
        "promptRefs",
        "rationale",
        "resolves",
    ])?;
    record.number("v", 1)?;
    for key in ["id", "module", "modulePath"] {
        record.need(key, "a non-empty string", is_named)?;
    }
    record.may("base", "a snapshot name", is_hash)?;
    for key in ["basePrompt", "resultPrompt"] {
        record.need(key, "a blob name", is_hash)?;
    }
    for op in record.list("ops")? {
        Record::of(op, "an op")?.one_of("op", &OPS)?;
    }
    record.may("attribution", "a list of claims", is_objects)?;
    record.may("claimFiles", "content hashes by path", is_hash_map)?;
    record.may("claimLines", "claim-lines names by path", is_hash_map)?;
    if record.get("claimLines").is_some()
        && record.paths("claimLines") != record.paths("claimFiles")
    {
        return Err(
            "\"claimLines\" must name the paths of \"claimFiles\" and no others".to_string(),
        );
    }
    record.one_of("disposition", &["amended"])?;
    record.may("promptRefs", "a list of prompt references", is_objects)?;
    for key in ["rationale", "resolves"] {
        record.may(key, "a string", is_text)?;
    }
    Ok(())
}

fn decision(record: &Record) -> Check {
    record.only(&[
        "v",
        "subject",
        "outcome",
        "principal",
        "surface",
        "at",
        "durationMs",
        "note",
    ])?;
    record.number("v", 1)?;
    let subject = record.record("subject")?;
    subject.only(&["kind", "id"])?;
    subject.one_of("kind", &SUBJECTS)?;
    subject.need("id", "a non-empty string", is_named)?;
    record.one_of("outcome", &OUTCOMES)?;
    record.need("principal", "a principal", |value| {
        is_named(value) || value.is_object()
    })?;
    record.one_of("surface", &SURFACES)?;
    record.need("at", "a time", is_named)?;
    record.may("durationMs", "a whole number", Value::is_u64)?;
    record.may("note", "a string", is_text)
}

fn provenance(record: &Record) -> Check {
    record.only(&[
        "v",
        "transition",
        "principal",
        "agent",
        "promptRefs",
        "decision",
        "decisions",
        "proposals",
    ])?;
    record.number("v", 1)?;
    record.need("transition", "a transition name", is_hash)?;
    let principal = record.record("principal")?;
    principal.only(&["local", "hosted"])?;
    principal.need("local", "a non-empty string", is_named)?;
    principal.may("hosted", "a string", is_text)?;
    let agent = record.record("agent")?;
    agent.only(&["harness", "model"])?;
    agent.may("harness", "a string", is_text)?;
    agent.may("model", "a string", is_text)?;
    record.need("promptRefs", "a list of prompt references", is_objects)?;
    record.may("decision", "a decision name", is_hash)?;
    record.may("decisions", "decision names", is_hashes)?;
    record.may("proposals", "proposal names", is_hashes)
}

fn verdict(record: &Record) -> Check {
    record.only(&["v", "sentence", "verdict", "judge", "specHash", "detail"])?;
    record.number("v", 1)?;
    record.need(
        "sentence",
        "a module#anchor/sentence reference",
        is_sentence,
    )?;
    record.one_of("verdict", &VERDICTS)?;
    let judge = record.record("judge")?;
    judge.only(&["harness", "model"])?;
    judge.need("harness", "a non-empty string", is_named)?;
    judge.may("model", "a string", is_text)?;
    record.need("specHash", "a content hash", is_hash)?;
    record.need("detail", "a verdict-detail name", is_hash)
}

fn verdict_detail(record: &Record) -> Check {
    record.only(&["v", "bundleHash", "evidence", "codeFingerprint"])?;
    record.need("bundleHash", "a content hash", is_hash)?;
    record.need("evidence", "a string", is_text)?;
    record.need("codeFingerprint", "present", |_| true)
}

fn migration(record: &Record) -> Check {
    record.only(&["from", "to", "base", "equivalences"])?;
    record.number("from", PARENTED_CONTRACT - 1)?;
    record.number("to", PARENTED_CONTRACT)?;
    record.need("base", "a snapshot name", is_hash)?;
    for entry in record.list("equivalences")? {
        let entry = Record::of(entry, "an equivalence")?;
        entry.only(&["module", "target", "oldInputKey", "newInputKey"])?;
        for key in ["module", "target"] {
            entry.need(key, "a non-empty string", is_named)?;
        }
        for key in ["oldInputKey", "newInputKey"] {
            entry.need(key, "an inputKey", is_hash)?;
        }
    }
    Ok(())
}

fn claim_lines(record: &Record) -> Check {
    record.only(&["v", "fileHash", "salt", "runs", "repeated"])?;
    record.number("v", 1)?;
    record.need("fileHash", "a content hash", is_hash)?;
    record.need("salt", "64 hex digits", is_hash)?;
    let mut free_from = 1;
    let mut held: Vec<(u64, u64)> = Vec::new();
    for run in record.list("runs")? {
        let pair = run.as_array().map(Vec::as_slice).unwrap_or_default();
        let [first, prints] = pair else {
            return Err("a run is [first, fingerprints]".to_string());
        };
        let prints = prints
            .as_array()
            .filter(|prints| !prints.is_empty())
            .ok_or("a run holds at least one fingerprint")?;
        if !prints.iter().all(is_fingerprint) {
            return Err("a fingerprint is a 32-bit number".to_string());
        }
        let first = first
            .as_u64()
            .filter(|first| (free_from..=u64::from(u32::MAX)).contains(first))
            .ok_or("runs start at line 1 or later, ascend and neither overlap nor touch")?;
        free_from = first + prints.len() as u64 + 1;
        held.push((first, first + prints.len() as u64));
    }
    let mut above = 0;
    for line in record.list("repeated")? {
        above = line
            .as_u64()
            .filter(|line| *line > above)
            .filter(|line| held.iter().any(|(from, to)| (from..to).contains(&line)))
            .ok_or("repeated lines ascend and lie in the runs")?;
    }
    Ok(())
}

fn is_fingerprint(value: &Value) -> bool {
    value
        .as_u64()
        .is_some_and(|print| u32::try_from(print).is_ok())
}

fn snapshot(record: &Record) -> Check {
    let contract = record.get("contractVersion").and_then(Value::as_u64);
    if contract.is_none_or(|contract| contract < PARENTED_CONTRACT) {
        return Ok(());
    }
    record.need("event", "an event name", is_hash)?;
    record.need("states", "a list of states", is_objects)?;
    record.need("parents", "snapshot names", is_hashes)?;
    if record.list("parents")?.len() > MAX_SNAPSHOT_PARENTS {
        return Err(format!(
            "a snapshot has 0 to {MAX_SNAPSHOT_PARENTS} parents"
        ));
    }
    record.may("migrations", "migration names", is_hashes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hash(digit: char) -> String {
        digit.to_string().repeat(64)
    }

    fn check(kind: ObjectKind, value: &Value) -> Check {
        validate_payload(kind, &crate::store_hash::canonical_json(value))
    }

    fn records() -> Vec<(ObjectKind, Value)> {
        vec![
            (
                ObjectKind::Proposal,
                json!({"v": 1, "id": "p-1", "base": null, "basePrompt": hash('1'), "resultPrompt": hash('2'), "module": "m", "modulePath": "m.napl", "ops": [{"op": "add-sentence"}], "attribution": null, "claimFiles": {"a.py": hash('3')}, "claimLines": {"a.py": hash('4')}, "disposition": "amended", "promptRefs": [], "rationale": null, "resolves": null}),
            ),
            (
                ObjectKind::Decision,
                json!({"v": 1, "subject": {"kind": "proposal", "id": "p-1"}, "outcome": "approved", "principal": "dev", "surface": "tty", "at": "2026-12-26T00:00:00Z"}),
            ),
            (
                ObjectKind::Provenance,
                json!({"v": 1, "transition": hash('1'), "principal": {"local": "dev"}, "agent": {"harness": null}, "promptRefs": [], "proposals": [hash('2')], "decisions": []}),
            ),
            (
                ObjectKind::Verdict,
                json!({"v": 1, "sentence": "m#intro/0011223344556677", "verdict": "unclear", "judge": {"harness": "codex"}, "specHash": hash('1'), "detail": hash('2')}),
            ),
            (
                ObjectKind::VerdictDetail,
                json!({"bundleHash": hash('1'), "evidence": "", "codeFingerprint": hash('2')}),
            ),
            (
                ObjectKind::Migration,
                json!({"from": 4, "to": 5, "base": hash('1'), "equivalences": [{"module": "m", "target": "rust", "oldInputKey": hash('2'), "newInputKey": hash('3')}]}),
            ),
            (
                ObjectKind::Snapshot,
                json!({"contractVersion": 5, "event": hash('1'), "states": [], "parents": [hash('2'), hash('3')]}),
            ),
            (
                ObjectKind::ClaimLines,
                json!({"v": 1, "fileHash": hash('1'), "salt": hash('2'), "runs": [[1, [5, 6]], [4, [7]]], "repeated": [2, 4]}),
            ),
        ]
    }

    #[test]
    fn each_record_kind_accepts_its_own_shape_and_refuses_a_missing_or_unknown_member() {
        for (kind, value) in records() {
            assert_eq!(check(kind, &value), Ok(()), "{}", kind.as_wire());
            let last = value
                .as_object()
                .and_then(|fields| fields.iter().rfind(|(_, value)| !value.is_null()))
                .map(|(key, _)| key.clone())
                .unwrap();
            let mut short = value.clone();
            short.as_object_mut().unwrap().remove(&last);
            assert!(
                check(kind, &short).is_err(),
                "{} without {last}",
                kind.as_wire()
            );
            if kind != ObjectKind::Snapshot {
                let mut long = value.clone();
                long["surprise"] = json!(1);
                assert!(check(kind, &long).is_err(), "{}", kind.as_wire());
            }
        }
    }

    #[test]
    fn claim_lines_are_named_for_exactly_the_paths_of_the_claimed_files() {
        let (kind, mut proposal) = records().swap_remove(0);
        proposal.as_object_mut().unwrap().remove("claimLines");
        assert_eq!(
            check(kind, &proposal),
            Ok(()),
            "an older proposal stays valid"
        );
        for named in [
            json!({}),
            json!({"b.py": hash('4')}),
            json!({"a.py": "not a name"}),
        ] {
            proposal["claimLines"] = named.clone();
            assert!(check(kind, &proposal).is_err(), "{named}");
        }
        proposal.as_object_mut().unwrap().remove("claimLines");
        proposal["claimMaps"] = json!({"a.py": hash('4')});
        assert!(check(kind, &proposal)
            .unwrap_err()
            .contains("unknown member"));
    }

    #[test]
    fn the_runs_of_a_claim_lines_record_ascend_apart_and_hold_something() {
        let shaped = |runs: Value, repeated: Value| {
            let value = json!({"v": 1, "fileHash": hash('1'), "salt": hash('2'), "runs": runs, "repeated": repeated});
            check(ObjectKind::ClaimLines, &value)
        };
        let record = |runs: Value| shaped(runs, json!([]));
        for repeated in [
            json!([3]),
            json!([2, 1]),
            json!([1, 1]),
            json!([0]),
            json!(null),
        ] {
            let runs = json!([[1, [5, 6]], [4, [7]]]);
            assert!(shaped(runs, repeated.clone()).is_err(), "{repeated}");
        }
        assert_eq!(record(json!([])), Ok(()));
        for runs in [
            json!([[0, [1]]]),
            json!([[1, []]]),
            json!([[1, [1, 2]], [3, [1]]]),
            json!([[5, [1]], [2, [1]]]),
            json!([[1, [1]], [1, [1]]]),
            json!([[1, [4294967296u64]]]),
            json!([[1, [-1]]]),
            json!([[1]]),
        ] {
            assert!(record(runs.clone()).is_err(), "{runs}");
        }
    }

    #[test]
    fn a_contract_5_snapshot_has_at_most_two_parents_and_an_older_one_is_left_alone() {
        let three = json!({"contractVersion": 5, "event": hash('1'), "states": [], "parents": [hash('2'), hash('3'), hash('4')]});
        assert!(check(ObjectKind::Snapshot, &three).is_err());
        let old = json!({"contractVersion": 4, "event": hash('1'), "states": []});
        assert_eq!(check(ObjectKind::Snapshot, &old), Ok(()));
    }

    #[test]
    fn a_line_map_is_checked_by_its_own_decoder() {
        assert!(validate_payload(ObjectKind::LineMap, &[1, 2, 3]).is_err());
        assert_eq!(validate_payload(ObjectKind::Blob, &[1, 2, 3]), Ok(()));
    }
}
