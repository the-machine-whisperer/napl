use serde_json::Value;
use std::io::ErrorKind;
use std::path::Path;

const CONFIG_PATH: &str = ".napl/redact.json";
const CONFIG_VERSION: u64 = 1;
const MAX_DENY_BYTES: usize = 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RedactConfig {
    pub deny: Vec<String>,
    pub home: Option<String>,
    pub user: Option<String>,
}

fn deny_entry(value: &Value) -> Result<String, String> {
    value
        .as_str()
        .filter(|entry| !entry.trim().is_empty() && entry.len() <= MAX_DENY_BYTES)
        .map(str::to_string)
        .ok_or_else(|| {
            format!("every deny entry must be a non-blank string of at most {MAX_DENY_BYTES} bytes")
        })
}

fn parse(text: &str) -> Result<RedactConfig, String> {
    let value: Value = serde_json::from_str(text).map_err(|error| format!("not JSON: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "the top level must be an object".to_string())?;
    if let Some(key) = object.keys().find(|key| *key != "v" && *key != "deny") {
        return Err(format!("unknown field \"{key}\""));
    }
    if object.get("v").and_then(Value::as_u64) != Some(CONFIG_VERSION) {
        return Err(format!("\"v\" must be {CONFIG_VERSION}"));
    }
    let deny = object
        .get("deny")
        .and_then(Value::as_array)
        .ok_or_else(|| "\"deny\" must be an array of strings".to_string())?
        .iter()
        .map(deny_entry)
        .collect::<Result<Vec<String>, String>>()?;
    Ok(RedactConfig {
        deny,
        home: None,
        user: None,
    })
}

pub fn load_config(workspace: &Path) -> Result<RedactConfig, String> {
    let path = workspace.join(CONFIG_PATH);
    let described = |reason: String| format!("{}: {reason}", path.display());
    match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text).map_err(described),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(RedactConfig::default()),
        Err(error) => Err(described(error.to_string())),
    }
}
