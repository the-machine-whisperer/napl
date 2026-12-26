use std::path::Path;

use serde_json::Value;

use crate::workspace::find_workspace;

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

const BLOCKING: [&str; 3] = ["secret", "private-key", "deny"];

/// The filter the shipped binary uses, reading the deny list of the workspace
/// the invocation names.
pub fn for_invocation(argv: &[String], cwd: &Path) -> Box<Filter> {
    let explicit = argv
        .iter()
        .rposition(|word| word == "--workspace")
        .and_then(|at| argv.get(at + 1))
        .map(String::as_str);
    let root = find_workspace(cwd, explicit).map_or_else(|_| cwd.to_path_buf(), |found| found.root);
    match napl_redact::load_config(&root) {
        Ok(config) => Box::new(move |text| {
            napl_redact::scan(text, &config)
                .into_iter()
                .filter(|hit| BLOCKING.contains(&hit.class.as_str()))
                .map(|hit| hit.rule)
                .collect()
        }),
        Err(_) => Box::new(|_| vec!["redact-config-invalid".to_string()]),
    }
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

    fn argv(root: &Path) -> Vec<String> {
        ["push", "--workspace", &root.to_string_lossy()]
            .map(str::to_string)
            .to_vec()
    }

    #[test]
    fn secrets_and_denied_words_block_and_a_broken_config_blocks_everything() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".napl")).unwrap();
        let config = root.path().join(".napl/redact.json");
        std::fs::write(&config, r#"{"v":1,"deny":["bluebird"]}"#).unwrap();
        let filter = for_invocation(&argv(root.path()), Path::new("/"));
        assert!(filter("an ordinary sentence").is_empty());
        assert!(!filter("the codename is Bluebird today").is_empty());
        assert!(!filter("-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----").is_empty());
        std::fs::write(&config, "{").unwrap();
        let broken = for_invocation(&argv(root.path()), Path::new("/"));
        assert_eq!(
            broken("an ordinary sentence"),
            vec!["redact-config-invalid"]
        );
    }
}
