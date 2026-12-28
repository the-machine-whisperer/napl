use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use napl_redact::{
    deny_matches, load_config, redact, redact_head, scan, Head, RedactConfig, RuleHit,
};
use napl_store::hash::content_hash;
use serde_json::{json, Value};

use crate::error::{error, CompilerError, OutcomeCode, Result};
use crate::installers::env;
use crate::source::SourceModule;
use crate::workspace::{discover_sources_by, read_listed};

pub const PREVIEW_WITHHELD: &str = "prompt text withheld: .napl/redact.json does not read";

static PREVIEW_CONFIGS: Mutex<BTreeMap<PathBuf, Option<RedactConfig>>> =
    Mutex::new(BTreeMap::new());

fn personal_config(workspace: &Path) -> std::result::Result<RedactConfig, String> {
    let mut config = load_config(workspace)?;
    let home = env::read().home_dir();
    config.home = home
        .as_deref()
        .map(|home| home.to_string_lossy().into_owned());
    config.user = home.as_deref().and_then(|home| {
        home.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    });
    Ok(config)
}

pub fn scrub(workspace: &Path, text: &str) -> Result<(String, Vec<String>)> {
    let config = personal_config(workspace).map_err(|reason| {
        error(
            OutcomeCode::IoError,
            format!("the redaction config does not read, so nothing is stored: {reason}"),
        )
    })?;
    let redaction = redact(text, &config);
    let rules: BTreeSet<String> = redaction.hits.into_iter().map(|hit| hit.rule).collect();
    Ok((redaction.text, rules.into_iter().collect()))
}

fn as_previewed<T>(workspace: &Path, read: impl FnOnce(&RedactConfig) -> T) -> Option<T> {
    let mut configs = PREVIEW_CONFIGS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    configs
        .entry(workspace.to_path_buf())
        .or_insert_with(|| personal_config(workspace).ok())
        .as_ref()
        .map(read)
}

pub fn preview(workspace: &Path, text: &str) -> Option<Head> {
    as_previewed(workspace, |config| redact_head(text, config))
}

pub fn preview_whole(workspace: &Path, text: &str) -> Option<String> {
    as_previewed(workspace, |config| redact(text, config).text)
}

pub const SECRET_IN_SPEC: &str = "secret-in-spec";
pub const CONFIG_UNREAD: &str = "redact-config-unreadable";
const SPEC_CLASSES: [&str; 3] = ["secret", "private-key", "deny"];
const ALLOWABLE: [&str; 2] = ["secret", "private-key"];
const TELLING: usize = 8;

pub struct SpecHit {
    pub line: usize,
    pub last_line: usize,
    pub rule: String,
    pub class: String,
    start: usize,
    end: usize,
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

fn spec_hit(text: &str, hit: RuleHit) -> SpecHit {
    let value = text[hit.start..hit.end].to_string();
    let line = text[..hit.start].matches('\n').count() + 1;
    SpecHit {
        line,
        last_line: line + value.trim_end().matches('\n').count(),
        rule: hit.rule,
        class: hit.class,
        start: hit.start,
        end: hit.end,
        value,
    }
}

pub fn spec_hits(text: &str, config: &RedactConfig) -> Vec<SpecHit> {
    scan(text, config)
        .into_iter()
        .filter(|hit| SPEC_CLASSES.contains(&hit.class.as_str()))
        .map(|hit| spec_hit(text, hit))
        .collect()
}

pub fn allowance(path: &str, hit: &SpecHit) -> Option<Value> {
    ALLOWABLE
        .contains(&hit.class.as_str())
        .then(|| json!({"path": path, "rule": hit.rule, "sha256": content_hash(&hit.value)}))
}

fn allowed(path: &str, hit: &SpecHit, config: &RedactConfig) -> bool {
    ALLOWABLE.contains(&hit.class.as_str())
        && config.allow_in_spec.iter().any(|entry| {
            entry.path == path && entry.rule == hit.rule && entry.sha256 == content_hash(&hit.value)
        })
}

pub fn unallowed_hits(path: &str, text: &str, config: &RedactConfig) -> Vec<SpecHit> {
    let denied = deny_matches(text, config);
    spec_hits(text, config)
        .into_iter()
        .flat_map(|hit| {
            if !allowed(path, &hit, config) {
                return vec![hit];
            }
            denied
                .iter()
                .filter(|word| word.start < hit.end && word.end > hit.start)
                .map(|word| spec_hit(text, word.clone()))
                .collect()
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
        return "the reason is withheld because it would quote text the redaction rules match: take that text out of the prompt to read it".to_string();
    }
    detail
}

fn veiled_error(workspace: &Path, path: &str, mut failure: CompilerError) -> CompilerError {
    let Ok(bytes) = std::fs::read(workspace.join(path)) else {
        return failure;
    };
    let (config, _) = spec_config(workspace);
    let hits = spec_hits(&unix_text(&bytes), &config);
    let shown = veiled(failure.detail.clone(), &hits);
    if shown != failure.detail {
        failure.detail = format!("{path}: {shown}");
    }
    failure
}

pub fn sources(workspace: &Path) -> Result<Vec<SourceModule>> {
    let mut reading = String::new();
    discover_sources_by(workspace, |path| {
        reading = path.to_string();
        read_listed(&workspace.join(path))
    })
    .map_err(|failure| veiled_error(workspace, &reading, failure))
}

pub fn warn_spec(workspace: &Path, path: &str, record: &mut Value) {
    let Ok(bytes) = std::fs::read(workspace.join(path)) else {
        return;
    };
    let (config, unread) = spec_config(workspace);
    let mut found: Vec<Value> = unallowed_hits(path, &unix_text(&bytes), &config)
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
