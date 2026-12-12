use super::corpus::Tier;
use super::rules::Hit;
use serde_json::{json, Value};

pub fn request_line(id: usize, text: &str) -> String {
    json!({"id": id, "text": text}).to_string()
}

pub fn parse_request(line: &str) -> Result<(usize, String), String> {
    let value: Value =
        serde_json::from_str(line).map_err(|error| format!("request is not JSON: {error}"))?;
    let id = value
        .get("id")
        .and_then(Value::as_u64)
        .and_then(|id| usize::try_from(id).ok())
        .ok_or_else(|| "request.id must be a non-negative integer".to_string())?;
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| "request.text must be a string".to_string())?;
    Ok((id, text.to_string()))
}

pub fn response_line(id: usize, hits: &[Hit]) -> String {
    let rendered: Vec<Value> = hits
        .iter()
        .map(|hit| json!({"tier": hit.tier.label(), "rule": hit.rule, "start": hit.start, "end": hit.end}))
        .collect();
    json!({"id": id, "hits": rendered}).to_string()
}

fn parse_hit(value: &Value, text: &str) -> Result<Hit, String> {
    let tier_label = value
        .get("tier")
        .and_then(Value::as_str)
        .ok_or_else(|| "hit.tier must be a string".to_string())?;
    let tier = match Tier::parse(tier_label) {
        Some(Tier::Clean) | None => {
            return Err(format!(
                "hit.tier `{tier_label}` is not high, medium or pii"
            ))
        }
        Some(tier) => tier,
    };
    let rule = value
        .get("rule")
        .and_then(Value::as_str)
        .ok_or_else(|| "hit.rule must be a string".to_string())?;
    let offset = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|number| usize::try_from(number).ok())
            .ok_or_else(|| format!("hit.{key} must be a non-negative integer"))
    };
    let (start, end) = (offset("start")?, offset("end")?);
    if start >= end
        || end > text.len()
        || !text.is_char_boundary(start)
        || !text.is_char_boundary(end)
    {
        return Err(format!("hit span {start}..{end} is not a non-empty byte range on character boundaries of the text"));
    }
    Ok(Hit {
        tier,
        rule: rule.to_string(),
        start,
        end,
    })
}

pub fn parse_response(line: &str, texts: &[String]) -> Result<(usize, Vec<Hit>), String> {
    let value: Value =
        serde_json::from_str(line).map_err(|error| format!("response is not JSON: {error}"))?;
    let id = value
        .get("id")
        .and_then(Value::as_u64)
        .and_then(|id| usize::try_from(id).ok())
        .ok_or_else(|| "response.id must be a non-negative integer".to_string())?;
    let text = texts
        .get(id)
        .ok_or_else(|| format!("response.id {id} names no request"))?;
    let hits = value
        .get("hits")
        .and_then(Value::as_array)
        .ok_or_else(|| "response.hits must be an array".to_string())?
        .iter()
        .map(|hit| parse_hit(hit, text))
        .collect::<Result<Vec<Hit>, String>>()?;
    Ok((id, hits))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(start: usize, end: usize) -> Hit {
        Hit {
            tier: Tier::High,
            rule: "r".to_string(),
            start,
            end,
        }
    }

    #[test]
    fn a_request_round_trips_with_awkward_text() {
        let text = "line one\nline \"two\" \\ \u{e9}";
        let (id, back) = parse_request(&request_line(7, text)).unwrap();
        assert_eq!((id, back.as_str()), (7, text));
        assert!(!request_line(0, text).contains('\n'));
    }

    #[test]
    fn a_response_round_trips() {
        let texts = vec!["a".to_string(), "0123456789".to_string()];
        let line = response_line(1, &[hit(2, 6), hit(0, 3)]);
        let (id, hits) = parse_response(&line, &texts).unwrap();
        assert_eq!(id, 1);
        assert_eq!(hits, vec![hit(2, 6), hit(0, 3)]);
    }

    #[test]
    fn malformed_requests_are_rejected() {
        for bad in [
            "",
            "[]",
            "{}",
            r#"{"id": "1", "text": "x"}"#,
            r#"{"id": 1}"#,
            r#"{"id": -1, "text": "x"}"#,
        ] {
            assert!(parse_request(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn malformed_responses_are_rejected_with_a_reason() {
        let texts = vec!["abcdef".to_string(), "\u{e9}x".to_string()];
        let cases = [
            "not json",
            r#"{"hits": []}"#,
            r#"{"id": 0}"#,
            r#"{"id": 2, "hits": []}"#,
            r#"{"id": 0, "hits": [{"tier": "clean", "rule": "r", "start": 0, "end": 1}]}"#,
            r#"{"id": 0, "hits": [{"tier": "loud", "rule": "r", "start": 0, "end": 1}]}"#,
            r#"{"id": 0, "hits": [{"tier": "high", "start": 0, "end": 1}]}"#,
            r#"{"id": 0, "hits": [{"tier": "high", "rule": "r", "start": 3, "end": 3}]}"#,
            r#"{"id": 0, "hits": [{"tier": "high", "rule": "r", "start": 0, "end": 7}]}"#,
            r#"{"id": 0, "hits": [{"tier": "high", "rule": "r", "start": -1, "end": 2}]}"#,
            r#"{"id": 1, "hits": [{"tier": "high", "rule": "r", "start": 1, "end": 2}]}"#,
        ];
        for case in cases {
            assert!(parse_response(case, &texts).is_err(), "{case}");
        }
    }

    #[test]
    fn a_hit_may_end_after_a_multi_byte_character() {
        let texts = vec!["\u{e9}x".to_string()];
        assert!(parse_response(
            r#"{"id": 0, "hits": [{"tier": "pii", "rule": "r", "start": 0, "end": 2}]}"#,
            &texts
        )
        .is_ok());
    }
}
