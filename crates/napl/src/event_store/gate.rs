use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use super::links::{self, PromptEvent};
use super::reader::{self, Bound};
use super::{layout, powershell, shell};
use crate::review::{load_policy_file, undispositioned_refusal, POLICY_FILE};
use crate::workspace::find_workspace_root;

const SHELL_TOOLS: [&str; 6] = [
    "bash",
    "shell",
    POWERSHELL,
    "local_shell",
    "shell_command",
    "exec_command",
];
const POWERSHELL: &str = "powershell";
const NAMES_ITS_SHELL: [&str; 2] = ["claude-code", "codex"];
const UNNEEDED_LINES: [&str; 3] = [
    r#""kind":"started""#,
    r#""event":"pre-tool""#,
    r#""event":"post-tool""#,
];

const NEWEST_SEGMENTS: usize = 4096;
const READ_NANOS: u128 = 30_000_000;
const ALWAYS_READ_BYTES: usize = 64 * 1024;

type Read = fn(&str, &Path, Option<&Path>) -> Vec<PathBuf>;

pub struct Call<'a> {
    pub harness: &'a str,
    pub session: &'a str,
    pub cwd: &'a str,
    pub payload: &'a Map<String, Value>,
    pub home: Option<&'a Path>,
}

fn quoted(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

fn script_of(command: &Value) -> Option<String> {
    match command {
        Value::String(text) => Some(text.clone()),
        Value::Array(words) => {
            let words: Option<Vec<String>> =
                words.iter().map(|word| word.as_str().map(quoted)).collect();
            words.map(|words| words.join(" "))
        }
        _ => None,
    }
}

fn input_of(payload: &Map<String, Value>) -> Map<String, Value> {
    ["tool_input", "toolArgs"]
        .iter()
        .find_map(|key| match payload.get(*key)? {
            Value::Object(input) => Some(input.clone()),
            Value::String(text) => serde_json::from_str(text).ok(),
            _ => None,
        })
        .unwrap_or_default()
}

fn shell_call(payload: &Map<String, Value>) -> Option<(String, Option<String>, Read)> {
    let name = ["tool_name", "toolName"]
        .iter()
        .find_map(|key| payload.get(*key).and_then(Value::as_str))
        .map(str::to_ascii_lowercase);
    if name
        .as_deref()
        .is_some_and(|name| !SHELL_TOOLS.contains(&name))
    {
        return None;
    }
    let input = input_of(payload);
    let command = ["command", "cmd"]
        .iter()
        .find_map(|key| input.get(*key))
        .or_else(|| payload.get("command"))?;
    let dir = ["workdir", "working_directory", "cwd"]
        .iter()
        .find_map(|key| input.get(*key).and_then(Value::as_str))
        .filter(|dir| !dir.is_empty())
        .map(str::to_string);
    let read: Read = if name.as_deref() == Some(POWERSHELL) && command.is_string() {
        powershell::gated_directories
    } else {
        shell::gated_directories
    };
    Some((script_of(command)?, dir, read))
}

fn gate_policy(root: &Path) -> io::Result<Option<Value>> {
    let mut policy = match load_policy_file(root) {
        Ok((effective, _)) => effective,
        Err(failure) => std::fs::read(root.join(POLICY_FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .filter(Value::is_object)
            .ok_or_else(|| io::Error::other(failure.detail))?,
    };
    if policy["commitGate"].is_null() {
        policy["commitGate"] = json!("undispositioned");
    }
    Ok((policy["preToolGate"] == "commit").then_some(policy))
}

fn due_prompts(root: &Path, call: &Call, bound: &Bound) -> io::Result<Vec<PromptEvent>> {
    let segments = layout::segments_dir(&links::data_dir(root)?);
    let (scanned, partial) = reader::scan_recent(&segments, bound, &UNNEEDED_LINES)?;
    let records = scanned.records;
    let mut open = links::undecided(&records).open;
    if !NAMES_ITS_SHELL.contains(&call.harness) {
        return Ok(open);
    }
    if partial && !links::holds_typed_prompt(&records, call.session) {
        open.retain(|event| event.session != call.session);
        return Ok(open);
    }
    Ok(links::outside_running_turn(&records, open, call.session))
}

pub fn refusal(call: &Call) -> io::Result<Option<String>> {
    let Some((script, dir, read)) = shell_call(call.payload) else {
        return Ok(None);
    };
    let start = dir.map_or_else(
        || PathBuf::from(call.cwd),
        |dir| Path::new(call.cwd).join(dir),
    );
    let found: BTreeSet<PathBuf> = read(&script, &start, call.home).into_iter().collect();
    let roots: BTreeSet<PathBuf> = found
        .iter()
        .filter_map(|dir| std::fs::canonicalize(dir).ok())
        .filter_map(|dir| find_workspace_root(&dir))
        .collect();
    let bound = Bound {
        segments: NEWEST_SEGMENTS,
        nanos: READ_NANOS,
        always_bytes: ALWAYS_READ_BYTES,
    };
    for root in roots {
        let Some(policy) = gate_policy(&root)? else {
            continue;
        };
        if let Some(body) = undispositioned_refusal(&policy, &due_prompts(&root, call, &bound)?) {
            return Ok(body["detail"].as_str().map(str::to_string));
        }
    }
    Ok(None)
}
