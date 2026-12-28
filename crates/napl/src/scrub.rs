use std::collections::BTreeSet;
use std::path::Path;

use napl_redact::{load_config, redact, scan, RedactConfig};
use serde_json::{json, Value};

use crate::error::{error, OutcomeCode, Result};
use crate::installers::env;

pub fn scrub(workspace: &Path, text: &str) -> Result<(String, Vec<String>)> {
    let mut config = load_config(workspace).map_err(|reason| {
        error(
            OutcomeCode::IoError,
            format!("the redaction config does not read, so nothing is stored: {reason}"),
        )
    })?;
    let home = env::read().home_dir();
    config.home = home
        .as_deref()
        .map(|home| home.to_string_lossy().into_owned());
    config.user = home.as_deref().and_then(|home| {
        home.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    });
    let redaction = redact(text, &config);
    let rules: BTreeSet<String> = redaction.hits.into_iter().map(|hit| hit.rule).collect();
    Ok((redaction.text, rules.into_iter().collect()))
}

pub const SECRET_IN_SPEC: &str = "secret-in-spec";
pub const CONFIG_UNREAD: &str = "redact-config-unreadable";
const SPEC_CLASSES: [&str; 3] = ["secret", "private-key", "deny"];
const TELLING: usize = 8;

pub struct SpecHit {
    pub line: usize,
    pub last_line: usize,
    pub rule: String,
    pub class: String,
    value: String,
}

pub fn spec_config(workspace: &Path) -> (RedactConfig, bool) {
    load_config(workspace).map_or_else(
        |_| (RedactConfig::default(), true),
        |config| (config, false),
    )
}

pub fn unix_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

pub fn spec_hits(text: &str, config: &RedactConfig) -> Vec<SpecHit> {
    scan(text, config)
        .into_iter()
        .filter(|hit| SPEC_CLASSES.contains(&hit.class.as_str()))
        .map(|hit| {
            let value = text[hit.start..hit.end].to_string();
            let line = text[..hit.start].matches('\n').count() + 1;
            SpecHit {
                line,
                last_line: line + value.trim_end().matches('\n').count(),
                rule: hit.rule,
                class: hit.class,
                value,
            }
        })
        .collect()
}

pub fn spec_finding(path: &str, hit: &SpecHit, level: &str) -> Value {
    json!({
        "code": SECRET_IN_SPEC,
        "level": level,
        "path": path,
        "line": hit.line,
        "rule": hit.rule,
        "detail": "the redaction rules match this line, and git keeps what is committed for good: remove it before you commit",
    })
}

pub fn unread_finding() -> Value {
    json!({
        "code": CONFIG_UNREAD,
        "level": "warn",
        "path": ".napl/redact.json",
        "detail": ".napl/redact.json does not read, so its deny list was not applied to the prompt text",
    })
}

fn quotes(detail: &str, value: &str) -> bool {
    let value: Vec<char> = value.to_lowercase().chars().collect();
    let width = value.len().min(TELLING);
    width > 0
        && value
            .windows(width)
            .any(|window| detail.contains(&window.iter().collect::<String>()))
}

pub fn veiled(detail: String, hits: &[SpecHit]) -> String {
    let lowered = detail.to_lowercase();
    if hits.iter().any(|hit| quotes(&lowered, &hit.value)) {
        return format!(
            "the reason is withheld because it would quote text the redaction rules match: fix {SECRET_IN_SPEC} first"
        );
    }
    detail
}

pub fn warn_spec(workspace: &Path, path: &str, record: &mut Value) {
    let Ok(bytes) = std::fs::read(workspace.join(path)) else {
        return;
    };
    let (config, unread) = spec_config(workspace);
    let mut found: Vec<Value> = spec_hits(&unix_text(&bytes), &config)
        .iter()
        .map(|hit| spec_finding(path, hit, "warn"))
        .collect();
    if unread {
        found.push(unread_finding());
    }
    if found.is_empty() {
        return;
    }
    match record["findings"].as_array_mut() {
        Some(listed) => listed.extend(found),
        None => record["findings"] = Value::Array(found),
    }
}
