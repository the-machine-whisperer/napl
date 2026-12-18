#![cfg(feature = "proto")]

use crate::hit::{blocks, Hit};
use crate::scan::{scan, RULES_VERSION};
use serde_json::{json, Value};

#[derive(Debug, PartialEq, Eq)]
pub struct Request {
    pub id: u64,
    pub text: String,
    pub rules_version: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Rescan {
    pub id: u64,
    pub hits: Vec<Hit>,
    pub blocked: bool,
}

pub fn client_request(id: u64, text: &str) -> String {
    json!({"id": id, "rules_version": RULES_VERSION, "text": text}).to_string()
}

pub fn parse_request(line: &str) -> Result<Request, String> {
    let value: Value =
        serde_json::from_str(line).map_err(|error| format!("request is not JSON: {error}"))?;
    let id = value
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| "request.id must be a non-negative integer".to_string())?;
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| "request.text must be a string".to_string())?;
    let rules_version =
        match value.get("rules_version") {
            None | Some(Value::Null) => None,
            Some(version) => Some(version.as_u64().ok_or_else(|| {
                "request.rules_version must be a non-negative integer".to_string()
            })?),
        };
    Ok(Request {
        id,
        text: text.to_string(),
        rules_version,
    })
}

pub fn response_line(id: u64, hits: &[Hit]) -> String {
    let rendered: Vec<Value> = hits
        .iter()
        .map(|hit| json!({"tier": hit.tier.label(), "rule": hit.rule, "start": hit.start, "end": hit.end}))
        .collect();
    json!({"id": id, "hits": rendered}).to_string()
}

pub fn rescan_line(line: &str) -> Result<Rescan, String> {
    let request = parse_request(line)?;
    if let Some(version) = request
        .rules_version
        .filter(|version| *version != u64::from(RULES_VERSION))
    {
        return Err(format!(
            "rules-version-mismatch: the request carries {version}, this server runs {RULES_VERSION}"
        ));
    }
    let hits = scan(&request.text);
    Ok(Rescan {
        id: request.id,
        blocked: blocks(&hits),
        hits,
    })
}

pub fn server_hits(text: &str) -> Option<Vec<Hit>> {
    rescan_line(&client_request(0, text))
        .ok()
        .map(|rescan| rescan.hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_round_trips_with_awkward_text() {
        let text = "line one\nline \"two\" \\ \u{e9} \u{1f600} \u{7}";
        let line = client_request(7, text);
        assert!(!line.contains('\n'));
        let request = parse_request(&line).unwrap();
        assert_eq!((request.id, request.text.as_str()), (7, text));
        assert_eq!(request.rules_version, Some(u64::from(RULES_VERSION)));
    }

    #[test]
    fn a_bare_request_without_a_rules_version_is_served() {
        let rescan = rescan_line(r#"{"id": 3, "text": "mail bob.smith@site.org"}"#).unwrap();
        assert_eq!(rescan.id, 3);
        assert_eq!(rescan.hits.len(), 1);
        assert!(!rescan.blocked);
    }

    #[test]
    fn a_request_from_another_rules_version_is_refused() {
        let line = r#"{"id": 1, "rules_version": 999, "text": "x"}"#;
        assert!(rescan_line(line)
            .unwrap_err()
            .starts_with("rules-version-mismatch"));
    }

    #[test]
    fn malformed_requests_are_rejected_with_a_reason() {
        for bad in [
            "",
            "[]",
            "{}",
            r#"{"id": "1", "text": "x"}"#,
            r#"{"id": 1}"#,
            r#"{"id": -1, "text": "x"}"#,
            r#"{"id": 1, "text": "x", "rules_version": "1"}"#,
        ] {
            assert!(parse_request(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_response_line_carries_the_tier_label_the_rule_and_byte_offsets() {
        let hits = scan("mail bob.smith@site.org");
        let value: Value = serde_json::from_str(&response_line(4, &hits)).unwrap();
        assert_eq!(value["id"], json!(4));
        assert_eq!(value["hits"][0]["tier"], json!("pii"));
        assert_eq!(value["hits"][0]["rule"], json!("email"));
        assert_eq!(value["hits"][0]["start"], json!(5));
        assert_eq!(value["hits"][0]["end"], json!(23));
    }
}
