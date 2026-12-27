use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::canon::canonical_bytes;
use crate::cli::{flag, has_switch, positionals_from, CliResult};
use crate::contract::{workspace_contract, MIGRATED_FROM};
use crate::error::{error_payload, error_with, outcome_exit_code, CompilerError, OutcomeCode};
use crate::version::CONTRACT_VERSION;
use crate::workspace::find_workspace_root;

pub const PIN_FILE: &str = ".napl/requires.json";
pub const SKEW_REASON: &str = "version-skew";
pub const INSTALLED: &str = env!("CARGO_PKG_VERSION");

const PIN_VERSION: u64 = 1;
const MIGRATE_COMMAND: &str = "napl migrate";
pub const BUILD_COMMAND: &str =
    "cargo install --locked --force --git https://github.com/conciv-dev/napl napl";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pin {
    Absent,
    Ok,
    Behind { pinned: bool },
    Mismatch { range: String, installed: String },
    Invalid(String),
}

type Version = (u64, u64, u64);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Bounds {
    low: Option<Version>,
    high: Option<Version>,
}

struct PinFile {
    range: String,
    contract: u64,
}

pub fn check(workspace: &Path) -> Pin {
    match read(workspace) {
        Ok(None) if workspace_contract(workspace).is_some_and(|found| found < CONTRACT_VERSION) => {
            Pin::Behind { pinned: false }
        }
        Ok(None) => Pin::Absent,
        Ok(Some(file)) => judge(&file, INSTALLED),
        Err(detail) => Pin::Invalid(detail),
    }
}

pub fn pinned_contract(workspace: &Path) -> Option<u64> {
    read(workspace).ok()?.map(|file| file.contract)
}

fn pin_at(contract: u32) -> Value {
    let (major, minor, patch) = parse_version(INSTALLED).unwrap_or_default();
    json!({
        "contract": contract,
        "napl": format!("^{major}.{minor}.{patch}"),
        "v": PIN_VERSION,
    })
}

pub fn default_pin(workspace: &Path) -> Vec<u8> {
    canonical_bytes(&pin_at(
        workspace_contract(workspace).unwrap_or(CONTRACT_VERSION),
    ))
}

pub fn raise(workspace: &Path) -> crate::error::Result<bool> {
    if pinned_contract(workspace) == Some(u64::from(CONTRACT_VERSION)) {
        return Ok(false);
    }
    let path = workspace.join(PIN_FILE);
    let mut pin = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .unwrap_or_else(|| pin_at(CONTRACT_VERSION));
    pin["contract"] = json!(CONTRACT_VERSION);
    crate::disk::replace_output(&path, &canonical_bytes(&pin))?;
    Ok(true)
}

pub fn refusal(pin: &Pin) -> CompilerError {
    let data = json!({"install": install_command(pin), "pin": PIN_FILE});
    error_with(
        OutcomeCode::UnsupportedVersion,
        refusal_detail(pin).unwrap_or_else(|| format!("{PIN_FILE} does not allow this write")),
        data,
    )
}

pub fn tool_refusal(workspace: &Path) -> Option<String> {
    match check(workspace) {
        pin @ Pin::Behind { .. } => refusal_detail(&pin),
        _ => None,
    }
}

pub fn install_command(pin: &Pin) -> String {
    match pin {
        Pin::Behind { .. } => MIGRATE_COMMAND.to_string(),
        _ => BUILD_COMMAND.to_string(),
    }
}

pub fn refusal_detail(pin: &Pin) -> Option<String> {
    match pin {
        Pin::Absent | Pin::Ok => None,
        Pin::Behind { pinned } => Some(format!(
            "{} store contract {MIGRATED_FROM} and this napl writes only contract {CONTRACT_VERSION}, so the store is read-only here; run `{MIGRATE_COMMAND}`, then commit {} and {PIN_FILE} (`{MIGRATE_COMMAND} --plan` prints the team procedure)",
            if *pinned {
                format!("{PIN_FILE} pins")
            } else {
                format!("this workspace has no {PIN_FILE} and holds")
            },
            crate::disk::STORE_DIR,
        )),
        Pin::Mismatch { range, installed } => Some(format!(
            "this workspace pins napl {range} in {PIN_FILE}, and the installed napl is {installed}; build a matching one from source with `{}` (add `--rev <commit>` to choose the commit), then run the command again",
            install_command(pin)
        )),
        Pin::Invalid(reason) => Some(format!(
            "{PIN_FILE} is not a valid version pin ({reason}); repair it, or delete it and run `napl init --agent <harness>` to write a fresh one"
        )),
    }
}

pub fn status_member(workspace: &Path) -> Option<Value> {
    let pin = check(workspace);
    match &pin {
        Pin::Absent | Pin::Ok => None,
        Pin::Behind { .. } => Some(json!({
            "contract": MIGRATED_FROM,
            "fix": install_command(&pin),
            "state": "behind",
        })),
        Pin::Mismatch { range, installed } => Some(json!({
            "fix": install_command(&pin),
            "installed": installed,
            "range": range,
            "state": "mismatch",
        })),
        Pin::Invalid(reason) => Some(json!({
            "detail": reason,
            "fix": format!("repair or delete {PIN_FILE}"),
            "state": "invalid",
        })),
    }
}

pub(crate) fn guard(command: &str, cwd: &Path, args: &[String]) -> Option<CliResult> {
    if command != "mcp" && !writes_the_store(command, args) {
        return None;
    }
    let workspace = workspace_of(cwd, args)?;
    let pin = check(&workspace);
    let reads_while_behind = matches!(command, "mcp" | "migrate" | "precommit");
    match refusal_detail(&pin) {
        Some(_) if reads_while_behind && matches!(pin, Pin::Behind { .. }) => None,
        Some(detail) if command == "mcp" => Some(serve_refusal(&workspace, &detail)),
        Some(_) => Some(refuse(&refusal(&pin))),
        None if reads_while_behind || matches!(command, "merge" | "review") => None,
        None => crate::migrate::before_a_write(&workspace)
            .err()
            .map(|err| refuse(&err)),
    }
}

fn writes_the_store(command: &str, args: &[String]) -> bool {
    match command {
        "commit" | "mv" | "notes" | "precommit" | "recover" | "remove" | "review" => true,
        "add" => !has_switch(args, "--check"),
        "migrate" => !has_switch(args, "--plan"),
        "gc" => has_switch(args, "--apply"),
        "lint" => has_switch(args, "--fix"),
        "merge" => has_switch(args, "--repair-head") && !has_switch(args, "--dry-run"),
        "edit" | "write" => matches!(flag(args, "--ref"), Ok(Some(_))),
        "proposal" => positionals_from(args, 1)
            .first()
            .is_some_and(|verb| verb == "share" || verb == "withdraw"),
        _ => false,
    }
}

fn workspace_of(cwd: &Path, args: &[String]) -> Option<PathBuf> {
    match flag(args, "--workspace") {
        Ok(Some(explicit)) => Some(cwd.join(explicit)),
        _ => find_workspace_root(cwd),
    }
}

fn refuse(err: &CompilerError) -> CliResult {
    CliResult {
        stdout: canonical_bytes(&error_payload(err, false, false)),
        exit_code: outcome_exit_code(err.code),
    }
}

fn tool_call_id(line: &[u8]) -> Option<Value> {
    let message: Value = serde_json::from_slice(line).ok()?;
    if message.get("method").and_then(Value::as_str) != Some("tools/call") {
        return None;
    }
    message.get("id").cloned()
}

fn refused_tool(id: Value, detail: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {"content": [{"type": "text", "text": detail}], "isError": true},
    })
}

fn serve_refusal(workspace: &Path, detail: &str) -> CliResult {
    let _ = writeln!(std::io::stderr(), "napl mcp: {detail}");
    let mut session = crate::mcp::Session::new(Some(workspace.to_path_buf()));
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout();
    let mut line: Vec<u8> = Vec::new();
    loop {
        line.clear();
        if !matches!(input.read_until(b'\n', &mut line), Ok(read) if read > 0) {
            break;
        }
        let reply = match tool_call_id(&line) {
            Some(id) => Some(refused_tool(id, detail)),
            None => crate::mcp::handle_bytes(&mut session, &line),
        };
        if let Some(reply) = reply {
            let written = output
                .write_all(&canonical_bytes(&reply))
                .and_then(|()| output.flush());
            if written.is_err() {
                break;
            }
        }
    }
    CliResult {
        stdout: Vec::new(),
        exit_code: outcome_exit_code(OutcomeCode::UnsupportedVersion),
    }
}

fn read(workspace: &Path) -> Result<Option<PinFile>, String> {
    let bytes = match std::fs::read(workspace.join(PIN_FILE)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|error| format!("not JSON: {error}"))?;
    if value.get("v").and_then(Value::as_u64) != Some(PIN_VERSION) {
        return Err(format!("\"v\" must be {PIN_VERSION}"));
    }
    let range = value
        .get("napl")
        .and_then(Value::as_str)
        .ok_or("\"napl\" must be a version range string")?;
    let contract = value
        .get("contract")
        .and_then(Value::as_u64)
        .filter(|contract| matches!(contract, 4 | 5))
        .ok_or("\"contract\" must be 4 or 5")?;
    Ok(Some(PinFile {
        range: range.to_string(),
        contract,
    }))
}

fn judge(file: &PinFile, installed: &str) -> Pin {
    match satisfies(installed, &file.range) {
        Err(reason) => Pin::Invalid(reason),
        Ok(false) => Pin::Mismatch {
            range: file.range.clone(),
            installed: installed.to_string(),
        },
        Ok(true) if file.contract < u64::from(CONTRACT_VERSION) => Pin::Behind { pinned: true },
        Ok(true) => Pin::Ok,
    }
}

pub fn satisfies(version: &str, range: &str) -> Result<bool, String> {
    let version = parse_version(version).ok_or_else(|| format!("{version:?} is not a version"))?;
    let mut matched = false;
    for alternative in range.split("||") {
        let bounds = comparators(alternative)?;
        matched |= bounds.iter().all(|one| {
            one.low.is_none_or(|low| version >= low) && one.high.is_none_or(|high| version < high)
        });
    }
    Ok(matched)
}

fn parse_version(text: &str) -> Option<Version> {
    let core = text.trim_start_matches('v').split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|part| part.parse::<u64>().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

const OPERATORS: [&str; 7] = [">=", "<=", ">", "<", "=", "^", "~"];

fn comparators(alternative: &str) -> Result<Vec<Bounds>, String> {
    let mut words: Vec<String> = Vec::new();
    let mut pending = String::new();
    for word in alternative.split(|c: char| c.is_whitespace() || c == ',') {
        if word.is_empty() {
            continue;
        }
        if OPERATORS.contains(&word) {
            pending = word.to_string();
            continue;
        }
        words.push(format!("{pending}{word}"));
        pending.clear();
    }
    if words.is_empty() || !pending.is_empty() {
        return Err(format!("{alternative:?} is not a version range"));
    }
    words.iter().map(|word| comparator(word)).collect()
}

fn partial(text: &str) -> Result<Vec<u64>, String> {
    let core = text
        .trim_start_matches('v')
        .split(['-', '+'])
        .next()
        .unwrap_or_default();
    let mut numbers = Vec::new();
    for part in core.split('.') {
        if matches!(part, "x" | "X" | "*") {
            break;
        }
        let number = part
            .parse::<u64>()
            .map_err(|_| format!("{text:?} is not a version in a range"))?;
        numbers.push(number);
    }
    if numbers.len() > 3 {
        return Err(format!("{text:?} has more than three version parts"));
    }
    Ok(numbers)
}

fn floor(parts: &[u64]) -> Version {
    (
        parts.first().copied().unwrap_or(0),
        parts.get(1).copied().unwrap_or(0),
        parts.get(2).copied().unwrap_or(0),
    )
}

fn after(parts: &[u64]) -> Version {
    let (major, minor, patch) = floor(parts);
    match parts.len() {
        1 => (major.saturating_add(1), 0, 0),
        2 => (major, minor.saturating_add(1), 0),
        _ => (major, minor, patch.saturating_add(1)),
    }
}

fn caret_ceiling(parts: &[u64]) -> Version {
    let (major, minor, patch) = floor(parts);
    if major > 0 || parts.len() == 1 {
        (major.saturating_add(1), 0, 0)
    } else if minor > 0 || parts.len() == 2 {
        (0, minor.saturating_add(1), 0)
    } else {
        (0, 0, patch.saturating_add(1))
    }
}

fn comparator(word: &str) -> Result<Bounds, String> {
    let operator = OPERATORS
        .iter()
        .find(|operator| word.starts_with(*operator))
        .copied()
        .unwrap_or("");
    let parts = partial(&word[operator.len()..])?;
    if parts.is_empty() {
        return Ok(Bounds::default());
    }
    let low = Some(floor(&parts));
    Ok(match operator {
        "^" => Bounds {
            low,
            high: Some(caret_ceiling(&parts)),
        },
        "~" => Bounds {
            low,
            high: Some(after(&parts[..parts.len().min(2)])),
        },
        ">=" => Bounds { low, high: None },
        ">" => Bounds {
            low: Some(after(&parts)),
            high: None,
        },
        "<=" => Bounds {
            low: None,
            high: Some(after(&parts)),
        },
        "<" => Bounds {
            low: None,
            high: low,
        },
        _ => Bounds {
            low,
            high: Some(after(&parts)),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_follow_the_semver_operators() {
        let holds = |version: &str, range: &str| satisfies(version, range).unwrap();
        assert!(holds("0.1.0", "^0.1.0"));
        assert!(!holds("0.2.0", "^0.1.0"));
        assert!(holds("1.4.2", "^1.0"));
        assert!(!holds("2.0.0", "^1.0"));
        assert!(holds("0.0.3", "^0.0.3"));
        assert!(!holds("0.0.4", "^0.0.3"));
        assert!(holds("1.2.9", "~1.2.1"));
        assert!(!holds("1.3.0", "~1.2.1"));
        assert!(holds("1.5.0", ">=1.2.0 <2"));
        assert!(holds("1.5.0", ">= 1.2.0, <2.0.0"));
        assert!(holds("3.0.0", "^1 || ^3"));
        assert!(holds("0.1.0", "*"));
        assert!(holds("0.1.7", "0.1.x"));
        assert!(holds("0.2.0-beta.1", "^0.2.0"));
        assert!(!holds("0.1.0", ">0.1"));
        assert!(holds("0.1.0", "<=0.1"));
        assert!(!holds("0.1.0", "=0.1.1"));
    }

    #[test]
    fn a_range_that_cannot_be_read_is_an_error() {
        for range in ["", "latest", "^one", ">=", "1.2.3.4"] {
            assert!(satisfies("0.1.0", range).is_err(), "{range:?}");
        }
    }

    #[test]
    fn a_pin_below_this_contract_is_behind_and_one_at_it_is_ok() {
        let at = |contract: u64| {
            let file = PinFile {
                range: "^0.1.0".to_string(),
                contract,
            };
            judge(&file, "0.1.0")
        };
        assert_eq!(at(4), Pin::Behind { pinned: true });
        assert_eq!(at(5), Pin::Ok);
    }
}
