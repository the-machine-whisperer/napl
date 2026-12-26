use serde_json::Value;

pub type Filter = dyn Fn(&str) -> Vec<String>;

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

pub fn scan(filter: &Filter, body: &[u8]) -> Vec<String> {
    let mut rules = filter(&String::from_utf8_lossy(body));
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        let mut decoded = String::new();
        strings(&value, &mut decoded);
        rules.extend(filter(&decoded));
    }
    rules.sort();
    rules.dedup();
    rules
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_match_split_by_json_escaping_is_still_found() {
        let filter: &Filter = &|text: &str| {
            if text.contains("key = \"s3cret\"") {
                vec!["assignment".to_string()]
            } else {
                Vec::new()
            }
        };
        let body = serde_json::json!({"text": "key = \"s3cret\""}).to_string();
        assert_eq!(
            scan(filter, body.as_bytes()),
            vec!["assignment".to_string()]
        );
    }
}
