use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use super::links::{
    self, PromptEvent, PROMPT_EVENT, REMINDER_MARKER, SESSION_END_EVENT, STOP_EVENT,
};
use super::origin::HARNESS_ORIGIN;
use super::reader::{self, Record};
use super::{layout, record, shell};
use crate::review::{load_policy_file, undispositioned_refusal, POLICY_FILE};
use crate::workspace::find_workspace_root;

const SHELL_TOOLS: [&str; 6] = [
    "bash",
    "shell",
    "powershell",
    "local_shell",
    "shell_command",
    "exec_command",
];
const NAMES_ITS_SHELL: [&str; 2] = ["claude-code", "codex"];
const UNNEEDED_LINES: [&str; 3] = [
    r#""kind":"started""#,
    r#""event":"pre-tool""#,
    r#""event":"post-tool""#,
];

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

fn shell_call(payload: &Map<String, Value>) -> Option<(String, Option<String>)> {
    let name = ["tool_name", "toolName"]
        .iter()
        .find_map(|key| payload.get(*key).and_then(Value::as_str));
    if name.is_some_and(|name| !SHELL_TOOLS.contains(&name.to_ascii_lowercase().as_str())) {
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
    Some((script_of(command)?, dir))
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

struct Turn {
    first: String,
    turn: Option<String>,
    over: bool,
}

fn running_turn(records: &[Record], session: &str) -> Option<Turn> {
    let (mut typed, mut any): (Option<Turn>, Option<Turn>) = (None, None);
    for found in records {
        let value = &found.value;
        match record::kind_of(value) {
            Some("event") if value["event"]["session"] == session => {
                let event = &value["event"];
                match event["event"].as_str() {
                    Some(PROMPT_EVENT)
                        if !event["prompt"]
                            .as_str()
                            .unwrap_or_default()
                            .starts_with(REMINDER_MARKER) =>
                    {
                        let turn = || Turn {
                            first: found.id.clone(),
                            turn: event["turn"].as_str().map(str::to_string),
                            over: false,
                        };
                        if event["origin"] != HARNESS_ORIGIN {
                            typed = Some(turn());
                        }
                        any = Some(turn());
                    }
                    Some(STOP_EVENT | SESSION_END_EVENT) => {
                        for turn in [&mut typed, &mut any].into_iter().flatten() {
                            turn.over = true;
                        }
                    }
                    _ => {}
                }
            }
            Some("reminder") if value["session"] == session => {
                for turn in [&mut typed, &mut any].into_iter().flatten() {
                    turn.over = false;
                }
            }
            _ => {}
        }
    }
    typed
        .filter(|turn| !turn.over)
        .or_else(|| any.filter(|turn| !turn.over))
}

fn due_prompts(root: &Path, call: &Call) -> io::Result<Vec<PromptEvent>> {
    let segments = layout::segments_dir(&links::data_dir(root)?);
    let records = reader::scan_skipping(&segments, &UNNEEDED_LINES)?.records;
    let mut open = links::undecided(&records).open;
    let running = NAMES_ITS_SHELL
        .contains(&call.harness)
        .then(|| running_turn(&records, call.session))
        .flatten();
    if let Some(running) = running {
        open.retain(|event| {
            event.session != call.session
                || !(event.id >= running.first
                    || (running.turn.is_some() && event.turn == running.turn))
        });
    }
    Ok(open)
}

pub fn refusal(call: &Call) -> io::Result<Option<String>> {
    let Some((script, dir)) = shell_call(call.payload) else {
        return Ok(None);
    };
    let start = dir.map_or_else(
        || PathBuf::from(call.cwd),
        |dir| Path::new(call.cwd).join(dir),
    );
    let roots: BTreeSet<PathBuf> = shell::gated_directories(&script, &start, call.home)
        .iter()
        .filter_map(|dir| std::fs::canonicalize(dir).ok())
        .filter_map(|dir| find_workspace_root(&dir))
        .collect();
    for root in roots {
        let Some(policy) = gate_policy(&root)? else {
            continue;
        };
        if let Some(body) = undispositioned_refusal(&policy, &due_prompts(&root, call)?) {
            return Ok(body["detail"].as_str().map(str::to_string));
        }
    }
    Ok(None)
}
