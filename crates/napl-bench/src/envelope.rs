use crate::summary::usage_error;
use napl_store::store_blocks::segment;
use napl_store::store_hash::{
    canonical_json, envelope_bytes, object_name, verify_object, ObjectKind, VerifyError,
};
use napl_store::store_objects::{Event, EventPayload, ModuleState, MoveFields, Snapshot, StateRef};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::process::ExitCode;

const USAGE: &str = "usage: napl-bench envelope frame <snapshot|proposal|decision> < json\n       napl-bench envelope verify <name> < envelope\n       napl-bench envelope fixtures";

const EXTRA_KINDS: [&str; 2] = ["proposal", "decision"];

const MAX_SNAPSHOT_PARENTS: usize = 2;

const FIXTURE_PROMPT: &str = "# rig fixture\n\nThe rig module has one sentence.\n";

const FIXTURE_TIMESTAMP: &str = "2026-12-19T00:00:00Z";

const FIXTURE_MODULE: &str = "rig";

pub fn run(args: &[String]) -> ExitCode {
    let outcome = match args.split_first() {
        Some((verb, rest)) => match verb.as_str() {
            "frame" => frame_command(rest),
            "verify" => verify_command(rest),
            "fixtures" => fixtures_command(),
            other => return usage_error(&format!("unknown envelope verb `{other}`\n{USAGE}")),
        },
        None => return usage_error(&format!("envelope needs a verb\n{USAGE}")),
    };
    finish(outcome)
}

fn finish(outcome: Result<Vec<u8>, String>) -> ExitCode {
    match outcome {
        Ok(bytes) => match io::stdout()
            .write_all(&bytes)
            .and_then(|()| io::stdout().flush())
        {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => failure(&format!("cannot write stdout: {error}")),
        },
        Err(message) => failure(&message),
    }
}

fn failure(message: &str) -> ExitCode {
    eprintln!("napl-bench envelope: {message}");
    ExitCode::from(1)
}

fn read_stdin() -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    io::stdin()
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read stdin: {error}"))?;
    Ok(bytes)
}

fn frame_command(args: &[String]) -> Result<Vec<u8>, String> {
    let kind = args.first().ok_or_else(|| USAGE.to_string())?;
    let value: Value = serde_json::from_slice(&read_stdin()?)
        .map_err(|error| format!("stdin is not JSON: {error}"))?;
    frame(kind, value)
}

fn frame(kind: &str, value: Value) -> Result<Vec<u8>, String> {
    match kind {
        "snapshot" => frame_snapshot(value),
        token if EXTRA_KINDS.contains(&token) => frame_extra(token, &value),
        other => Err(format!("kind `{other}` is not framed by this verb")),
    }
}

fn is_hash(candidate: &str) -> bool {
    candidate.len() == 64
        && candidate
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn frame_snapshot(value: Value) -> Result<Vec<u8>, String> {
    let snapshot: Snapshot =
        serde_json::from_value(value).map_err(|error| format!("not a snapshot body: {error}"))?;
    if snapshot.parents.len() > MAX_SNAPSHOT_PARENTS {
        return Err("a snapshot has 0 to 2 parents".to_string());
    }
    let mut hashes = snapshot.parents.iter().chain(
        snapshot
            .root
            .values()
            .flat_map(|entry| [&entry.module_state, &entry.event_head]),
    );
    if hashes.any(|name| !is_hash(name)) {
        return Err("a snapshot names an object by something other than a hash".to_string());
    }
    let value = serde_json::to_value(&snapshot).map_err(|error| error.to_string())?;
    Ok(envelope_bytes(
        ObjectKind::Snapshot,
        &canonical_json(&value),
    ))
}

fn frame_extra(kind: &str, value: &Value) -> Result<Vec<u8>, String> {
    if !value.is_object() {
        return Err(format!("a {kind} body is a JSON object"));
    }
    let framed = envelope_bytes(ObjectKind::Blob, &canonical_json(value));
    let stand_in = ObjectKind::Blob.as_wire();
    let split = framed
        .iter()
        .position(|byte| *byte == b' ')
        .ok_or_else(|| "napl-store framed a header with no kind".to_string())?;
    let mut out = framed[..split].to_vec();
    out.push(b' ');
    out.extend_from_slice(kind.as_bytes());
    out.extend_from_slice(&framed[split + 1 + stand_in.len()..]);
    Ok(out)
}

fn verify_command(args: &[String]) -> Result<Vec<u8>, String> {
    let name = args.first().ok_or_else(|| USAGE.to_string())?;
    let (kind, payload) = verify(name, &read_stdin()?)?;
    let mut line = json!({"kind": kind, "payload": payload})
        .to_string()
        .into_bytes();
    line.push(b'\n');
    Ok(line)
}

fn verify(name: &str, bytes: &[u8]) -> Result<(String, Value), String> {
    match verify_object(name, bytes) {
        Ok(verified) => {
            let payload = if verified.kind == ObjectKind::Blob {
                Value::Null
            } else {
                serde_json::from_slice(&verified.payload).map_err(|error| error.to_string())?
            };
            Ok((verified.kind.as_wire().to_string(), payload))
        }
        Err(VerifyError::UnknownKind) => verify_extra(name, bytes),
        Err(other) => Err(other.to_string()),
    }
}

fn digest_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn verify_extra(name: &str, bytes: &[u8]) -> Result<(String, Value), String> {
    let newline = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or_else(|| "malformed object envelope".to_string())?;
    let header = std::str::from_utf8(&bytes[..newline])
        .map_err(|_| "malformed object envelope".to_string())?;
    let mut fields: Vec<&str> = header.split(' ').collect();
    let kind = fields
        .get(1)
        .copied()
        .filter(|token| EXTRA_KINDS.contains(token))
        .ok_or_else(|| "unknown object kind".to_string())?;
    let payload = &bytes[newline + 1..];
    fields[1] = ObjectKind::Blob.as_wire();
    let blob_form = [fields.join(" ").as_bytes(), b"\n", payload].concat();
    verify_object(&digest_hex(&blob_form), &blob_form).map_err(|error| error.to_string())?;
    if digest_hex(bytes) != name {
        return Err(VerifyError::HashMismatch.to_string());
    }
    let value: Value =
        serde_json::from_slice(payload).map_err(|_| VerifyError::NonCanonicalJson.to_string())?;
    if canonical_json(&value) != payload {
        return Err(VerifyError::NonCanonicalJson.to_string());
    }
    Ok((kind.to_string(), value))
}

fn fixtures_command() -> Result<Vec<u8>, String> {
    let texts = fixtures()?
        .into_iter()
        .map(|bytes| String::from_utf8(bytes).map_err(|error| error.to_string()))
        .collect::<Result<Vec<String>, String>>()?;
    Ok(json!(texts).to_string().into_bytes())
}

fn payload_of(value: Result<Value, serde_json::Error>) -> Result<Vec<u8>, String> {
    value
        .map(|json| canonical_json(&json))
        .map_err(|error| error.to_string())
}

fn fixtures() -> Result<Vec<Vec<u8>>, String> {
    let prompt = FIXTURE_PROMPT.as_bytes();
    let prompt_name = object_name(ObjectKind::Blob, prompt);
    let index = payload_of(serde_json::to_value(segment(FIXTURE_PROMPT, 1)))?;
    let index_name = object_name(ObjectKind::BlockIndex, &index);
    let state = ModuleState {
        prompt_blob: prompt_name,
        block_index: index_name,
        mapl: None,
        ir: None,
        targets: BTreeMap::new(),
    };
    let state_payload = payload_of(serde_json::to_value(&state))?;
    let state_name = object_name(ObjectKind::ModuleState, &state_payload);
    let event = Event {
        parents: Vec::new(),
        module: FIXTURE_MODULE.to_string(),
        target: None,
        ordinal: 1,
        timestamp: FIXTURE_TIMESTAMP.to_string(),
        engine: String::new(),
        state_before: None,
        state_after: Some(StateRef::State(state_name)),
        payload: EventPayload::Move(MoveFields {
            context: "rig fixture".to_string(),
        }),
        attempt_id: None,
    };
    let event_payload = payload_of(serde_json::to_value(&event))?;
    Ok(vec![
        envelope_bytes(ObjectKind::Blob, prompt),
        envelope_bytes(ObjectKind::BlockIndex, &index),
        envelope_bytes(ObjectKind::ModuleState, &state_payload),
        envelope_bytes(ObjectKind::Event, &event_payload),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name_of(bytes: &[u8]) -> String {
        digest_hex(bytes)
    }

    fn snapshot_body(parents: &[&str]) -> Value {
        json!({"parents": parents, "seq": 1, "root": {}})
    }

    #[test]
    fn a_snapshot_round_trips_through_napl_stores_verifier() {
        let framed = frame("snapshot", snapshot_body(&[])).expect("frames");
        let (kind, payload) = verify(&name_of(&framed), &framed).expect("verifies");
        assert_eq!(kind, "snapshot");
        assert_eq!(payload["seq"], 1);
        assert!(framed.starts_with(b"napl-store snapshot v1 "));
    }

    #[test]
    fn the_header_length_is_the_payload_length() {
        let framed = frame("snapshot", snapshot_body(&[])).expect("frames");
        let newline = framed.iter().position(|b| *b == b'\n').expect("header");
        let header = std::str::from_utf8(&framed[..newline]).expect("utf8");
        let declared: usize = header
            .rsplit(' ')
            .next()
            .expect("len")
            .parse()
            .expect("number");
        assert_eq!(declared, framed.len() - newline - 1);
    }

    #[test]
    fn a_snapshot_with_three_parents_is_refused() {
        let parent = "a".repeat(64);
        let parents = [parent.as_str(), parent.as_str(), parent.as_str()];
        assert!(frame("snapshot", snapshot_body(&parents)).is_err());
    }

    #[test]
    fn a_snapshot_body_with_an_unknown_field_is_refused() {
        let body = json!({"parents": [], "seq": 1, "root": {}, "tx": "c0"});
        assert!(frame("snapshot", body).is_err());
    }

    #[test]
    fn a_parent_that_is_not_a_hash_is_refused() {
        assert!(frame("snapshot", snapshot_body(&["abc"])).is_err());
    }

    #[test]
    fn proposals_and_decisions_use_the_code_grammar() {
        for kind in EXTRA_KINDS {
            let framed = frame(kind, json!({"v": 1, "b": 2, "a": 1})).expect("frames");
            let expected = format!("napl-store {kind} v1 ");
            assert!(framed.starts_with(expected.as_bytes()));
            assert!(framed.ends_with(b"{\"a\":1,\"b\":2,\"v\":1}\n"));
            let (found, payload) = verify(&name_of(&framed), &framed).expect("verifies");
            assert_eq!(found, kind);
            assert_eq!(payload["v"], 1);
        }
    }

    #[test]
    fn a_flipped_byte_fails_verification() {
        let framed = frame("decision", json!({"v": 1})).expect("frames");
        let name = name_of(&framed);
        let mut flipped = framed.clone();
        let last = flipped.len() - 2;
        flipped[last] ^= 1;
        assert!(verify(&name, &flipped).is_err());
        assert!(verify(&"0".repeat(64), &framed).is_err());
    }

    #[test]
    fn a_wrong_length_fails_verification() {
        let framed = frame("snapshot", snapshot_body(&[])).expect("frames");
        let text = String::from_utf8(framed).expect("utf8");
        let broken = text.replacen(" v1 ", " v1 9", 1).into_bytes();
        assert!(verify(&name_of(&broken), &broken).is_err());
    }

    #[test]
    fn a_non_canonical_payload_fails_verification() {
        let payload = b"{\"b\":1,\"a\":2}\n";
        let mut bytes = format!("napl-store decision v1 {}\n", payload.len()).into_bytes();
        bytes.extend_from_slice(payload);
        assert!(verify(&name_of(&bytes), &bytes).is_err());
    }

    #[test]
    fn an_unknown_kind_is_refused() {
        let payload = b"{}\n";
        let mut bytes = format!("napl-store verdictish v1 {}\n", payload.len()).into_bytes();
        bytes.extend_from_slice(payload);
        assert!(verify(&name_of(&bytes), &bytes).is_err());
    }

    #[test]
    fn the_fixtures_verify_and_name_each_other() {
        let all = fixtures().expect("fixtures");
        let kinds: Vec<String> = all
            .iter()
            .map(|bytes| verify(&name_of(bytes), bytes).expect("verifies").0)
            .collect();
        assert_eq!(kinds, ["blob", "block-index", "module-state", "event"]);
        let (_, state) = verify(&name_of(&all[2]), &all[2]).expect("state");
        assert_eq!(state["promptBlob"], name_of(&all[0]));
        assert_eq!(state["blockIndex"], name_of(&all[1]));
    }
}
