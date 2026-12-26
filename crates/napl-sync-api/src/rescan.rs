use crate::envelope::payload_of;
use crate::wire::{secret_detected, unavailable, SyncError};
use napl_redact::RedactConfig;
use serde_json::Value;
use tokio::sync::Semaphore;

const BLOCKING: [&str; 2] = ["secret", "private-key"];
const SCAN_WIDTH: usize = 4;

static SCANS: Semaphore = Semaphore::const_new(SCAN_WIDTH);

fn strings(value: &Value, into: &mut String) {
    match value {
        Value::String(text) => {
            into.push_str(text);
            into.push('\n');
        }
        Value::Array(items) => items.iter().for_each(|item| strings(item, into)),
        Value::Object(map) => map.iter().for_each(|(key, item)| {
            into.push_str(key);
            into.push('\n');
            strings(item, into);
        }),
        _ => {}
    }
}

fn rules_in(text: &str, config: &RedactConfig) -> Vec<String> {
    napl_redact::scan(text, config)
        .into_iter()
        .filter(|hit| BLOCKING.contains(&hit.class.as_str()))
        .map(|hit| hit.rule)
        .collect()
}

pub fn blocking_rules(body: &[u8]) -> Vec<String> {
    let config = RedactConfig::default();
    let mut rules = rules_in(&String::from_utf8_lossy(body), &config);
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        let mut decoded = String::new();
        strings(&value, &mut decoded);
        rules.extend(rules_in(&decoded, &config));
    }
    rules.sort();
    rules.dedup();
    rules
}

pub async fn refuse_secrets(name: &str, bytes: Vec<u8>) -> Result<Vec<u8>, SyncError> {
    let _slot = SCANS
        .acquire()
        .await
        .map_err(|error| unavailable(error.to_string()))?;
    let (bytes, rules) = tokio::task::spawn_blocking(move || {
        let rules = blocking_rules(payload_of(&bytes));
        (bytes, rules)
    })
    .await
    .map_err(|error| unavailable(format!("the secret scan failed: {error}")))?;
    if rules.is_empty() {
        Ok(bytes)
    } else {
        Err(secret_detected(name, &rules))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_hidden_by_json_escaping_is_found_and_hashes_are_not() {
        let key = "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----";
        let body = serde_json::json!({ "text": key }).to_string();
        assert!(!blocking_rules(body.as_bytes()).is_empty());
        let hashes = serde_json::json!({"base": "a1b2c3d4".repeat(8)}).to_string();
        assert!(blocking_rules(hashes.as_bytes()).is_empty());
    }
}
