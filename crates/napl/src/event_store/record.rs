use serde_json::{json, Value};

use super::crc::crc32;

pub const SEPARATOR: u8 = b'\t';
pub const CHECKSUM_DIGITS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineFault {
    NoChecksum,
    BadChecksum,
    NotJson,
}

pub fn frame(value: &Value) -> Vec<u8> {
    let mut line = serde_json::to_vec(value).unwrap_or_default();
    let checksum = crc32(&line);
    line.push(SEPARATOR);
    line.extend_from_slice(format!("{checksum:08x}").as_bytes());
    line.push(b'\n');
    line
}

pub fn parse_line(line: &[u8]) -> Result<Value, LineFault> {
    let split = line
        .iter()
        .rposition(|byte| *byte == SEPARATOR)
        .ok_or(LineFault::NoChecksum)?;
    let (body, tail) = line.split_at(split);
    let digits = &tail[1..];
    if digits.len() != CHECKSUM_DIGITS || !digits.iter().all(u8::is_ascii_hexdigit) {
        return Err(LineFault::NoChecksum);
    }
    let claimed = std::str::from_utf8(digits)
        .ok()
        .and_then(|text| u32::from_str_radix(text, 16).ok())
        .ok_or(LineFault::NoChecksum)?;
    if claimed != crc32(body) {
        return Err(LineFault::BadChecksum);
    }
    serde_json::from_slice(body).map_err(|_| LineFault::NotJson)
}

pub fn started(id: &str, harness: &str, event: &str, at: &str, writer: &str) -> Value {
    json!({"v": 1, "kind": "started", "id": id, "harness": harness, "event": event, "at": at, "writer": writer})
}

pub fn event(id: &str, normalized: Value) -> Value {
    json!({"v": 1, "kind": "event", "id": id, "event": normalized})
}

pub fn gap(id: &str, reason: &str, detail: &str, at: &str) -> Value {
    json!({"v": 1, "kind": "gap", "id": id, "reason": reason, "detail": detail, "at": at})
}

pub fn disposition(
    id: &str,
    event_id: &str,
    outcome: &str,
    proposal: Option<&str>,
    at: &str,
) -> Value {
    json!({
        "v": 1,
        "kind": "disposition",
        "id": id,
        "event": event_id,
        "disposition": outcome,
        "proposal": proposal,
        "at": at,
    })
}

pub fn reminder(id: &str, session: &str, turn: Option<&str>, events: &[String], at: &str) -> Value {
    json!({
        "v": 1,
        "kind": "reminder",
        "id": id,
        "session": session,
        "turn": turn,
        "events": events,
        "at": at,
    })
}

pub fn attempt(
    id: &str,
    events: &[String],
    module: Option<&str>,
    outcome: &str,
    proposal: Option<&str>,
) -> Value {
    json!({
        "v": 1,
        "kind": "attempt",
        "id": id,
        "events": events,
        "module": module,
        "outcome": outcome,
        "proposal": proposal,
    })
}

pub fn changes(id: &str, event_id: &str, paths: &[String], at: &str) -> Value {
    json!({"v": 1, "kind": "changes", "id": id, "event": event_id, "paths": paths, "at": at})
}

pub fn mcp_session(id: &str, revision: &str) -> Value {
    json!({"v": 1, "kind": "mcp-session", "id": id, "revision": revision})
}

pub fn kind_of(value: &Value) -> Option<&str> {
    value.get("kind").and_then(Value::as_str)
}

pub fn id_of(value: &Value) -> Option<&str> {
    value.get("id").and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_framed_record_round_trips_and_ends_in_a_newline() {
        let record = started(
            "01J2KBENCH0000000000000000",
            "codex",
            "prompt",
            "2026-12-13T00:00:00.000Z",
            "42",
        );
        let line = frame(&record);
        assert_eq!(line.last(), Some(&b'\n'));
        assert_eq!(parse_line(&line[..line.len() - 1]), Ok(record));
    }

    #[test]
    fn a_single_changed_byte_fails_the_checksum() {
        let mut line = frame(&gap(
            "01J2KBENCH0000000000000000",
            "malformed-payload",
            "x",
            "t",
        ));
        line[12] ^= 0x01;
        assert_eq!(
            parse_line(&line[..line.len() - 1]),
            Err(LineFault::BadChecksum)
        );
    }

    #[test]
    fn a_line_without_a_checksum_is_refused() {
        assert_eq!(
            parse_line(b"{\"kind\":\"started\"}"),
            Err(LineFault::NoChecksum)
        );
        assert_eq!(
            parse_line(b"{\"kind\":\"started\"}\t12"),
            Err(LineFault::NoChecksum)
        );
        assert_eq!(
            parse_line(b"{\"kind\":\"started\"}\tZZZZZZZZ"),
            Err(LineFault::NoChecksum)
        );
    }

    #[test]
    fn a_matching_checksum_over_non_json_is_refused() {
        let body = b"not json";
        let mut line = body.to_vec();
        line.push(SEPARATOR);
        line.extend_from_slice(format!("{:08x}", crc32(body)).as_bytes());
        assert_eq!(parse_line(&line), Err(LineFault::NotJson));
    }

    #[test]
    fn a_prompt_with_tabs_and_newlines_stays_one_line() {
        let record = event(
            "01J2KBENCH0000000000000000",
            json!({"prompt": "a\tb\nc\r\nd"}),
        );
        let line = frame(&record);
        assert_eq!(line.iter().filter(|byte| **byte == b'\n').count(), 1);
        assert_eq!(parse_line(&line[..line.len() - 1]), Ok(record));
    }

    #[test]
    fn the_accessors_read_kind_and_id() {
        let record = disposition(
            "01J2KBENCH0000000000000001",
            "01J2KBENCH0000000000000000",
            "accepted",
            None,
            "t",
        );
        assert_eq!(kind_of(&record), Some("disposition"));
        assert_eq!(id_of(&record), Some("01J2KBENCH0000000000000001"));
    }
}
