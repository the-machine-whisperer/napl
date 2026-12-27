use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::canon::canonical_bytes;
use crate::cli::{
    positionals_from, resolve_workspace, usage, CliResult, CommandSpec, FlagSpec, WORKSPACE_FLAG,
};
use crate::error::{error, OutcomeCode, Result};
use crate::event_store::{layout, links};
use crate::git;

pub const UNRESOLVED: &str = "unresolved";
const CONFIG_FILE: &str = "config.json";
const SYSTEM_CONFIG: &str = "/etc/gitconfig";
const MAX_ID: usize = 128;
const MAX_INCLUDE_DEPTH: usize = 10;

const CONFIG_FLAGS: &[FlagSpec] = &[WORKSPACE_FLAG];

pub fn commands() -> &'static [CommandSpec] {
    &[CommandSpec {
        name: "config",
        example: "napl config principal ann@example.org",
        summary: "read or set who this machine's decisions are recorded as",
        usage: "napl config principal [<id>] [--workspace <path>]",
        flags: CONFIG_FLAGS,
        passthrough: false,
        run: run_config,
    }]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub id: String,
    pub source: &'static str,
}

#[derive(Debug, Default)]
struct Identity {
    name: Option<String>,
    email: Option<String>,
    unreadable_condition: bool,
}

struct Reader<'a> {
    home: Option<&'a Path>,
    git_dirs: &'a [PathBuf],
}

fn id_is_valid(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '@' | '-'))
}

fn printable(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let fits =
        !trimmed.is_empty() && trimmed.len() <= MAX_ID && !trimmed.chars().any(char::is_control);
    fits.then(|| trimmed.to_string())
}

fn configured(workspace: &Path) -> Option<String> {
    let bytes = std::fs::read(links::data_dir(workspace).ok()?.join(CONFIG_FILE)).ok()?;
    let config: Value = serde_json::from_slice(&bytes).ok()?;
    config["principal"]
        .as_str()
        .filter(|id| id_is_valid(id))
        .map(str::to_string)
}

fn write_configured(workspace: &Path, id: &str) -> std::io::Result<()> {
    let dir = links::data_dir(workspace)?;
    layout::make_dirs(&dir)?;
    layout::write_private_atomic(
        &dir.join(CONFIG_FILE),
        &canonical_bytes(&json!({"v": 1, "principal": id})),
    )
}

pub fn principal(workspace: &Path) -> Principal {
    if let Some(id) = configured(workspace) {
        return Principal {
            id,
            source: "config",
        };
    }
    let absolute = |value: Option<std::ffi::OsString>| {
        value.map(PathBuf::from).filter(|path| path.is_absolute())
    };
    let home = absolute(std::env::var_os("HOME"));
    let xdg = absolute(std::env::var_os("XDG_CONFIG_HOME"))
        .or_else(|| home.as_ref().map(|home| home.join(".config")));
    match git_identity(workspace, home.as_deref(), xdg.as_deref()) {
        Some(id) => Principal {
            id,
            source: "git-config",
        },
        None => Principal {
            id: UNRESOLVED.to_string(),
            source: UNRESOLVED,
        },
    }
}

#[cfg(unix)]
fn same_directory(one: &Path, other: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let identity = |path: &Path| {
        std::fs::metadata(path)
            .ok()
            .map(|found| (found.dev(), found.ino()))
    };
    identity(one).is_some_and(|found| identity(other) == Some(found))
}

#[cfg(not(unix))]
fn same_directory(one: &Path, other: &Path) -> bool {
    std::fs::canonicalize(one)
        .is_ok_and(|found| std::fs::canonicalize(other).is_ok_and(|also| also == found))
}

fn git_dir_spellings(workspace: &Path) -> Vec<PathBuf> {
    let Some(git_dir) = git::git_dir(workspace) else {
        return Vec::new();
    };
    let spelled = git::enclosing_repository(workspace)
        .filter(|top| top.join(".git").is_dir())
        .and_then(|top| std::fs::canonicalize(top).ok())
        .map(|top| {
            std::env::var_os("PWD")
                .map(PathBuf::from)
                .filter(|pwd| pwd.is_absolute() && same_directory(pwd, &top))
                .unwrap_or(top)
                .join(".git")
        });
    std::fs::canonicalize(git_dir)
        .into_iter()
        .chain(spelled)
        .collect()
}

fn git_identity(workspace: &Path, home: Option<&Path>, xdg: Option<&Path>) -> Option<String> {
    let git_dirs = git_dir_spellings(workspace);
    let reader = Reader {
        home,
        git_dirs: &git_dirs,
    };
    let files = [
        Some(PathBuf::from(SYSTEM_CONFIG)),
        xdg.map(|dir| dir.join("git").join("config")),
        home.map(|home| home.join(".gitconfig")),
        git::common_git_dir(workspace).map(|dir| dir.join("config")),
    ];
    let mut identity = Identity::default();
    for file in files.iter().flatten() {
        read_config(&reader, file, 0, &mut identity);
    }
    if identity.unreadable_condition {
        return None;
    }
    identity
        .email
        .as_deref()
        .and_then(printable)
        .or_else(|| identity.name.as_deref().and_then(printable))
}

fn read_config(reader: &Reader, file: &Path, depth: usize, identity: &mut Identity) {
    let Ok(bytes) = std::fs::read(file) else {
        return;
    };
    let mut section = (String::new(), None);
    for line in logical_lines(&String::from_utf8_lossy(&bytes)) {
        let mut rest = line.trim_start();
        if rest.starts_with('[') {
            let Some((found, after)) = section_header(rest) else {
                continue;
            };
            section = found;
            rest = after.trim_start();
        }
        let Some((key, value)) = key_value(rest) else {
            continue;
        };
        match (section.0.as_str(), section.1.as_deref(), key.as_str()) {
            ("user", None, "name") => identity.name = Some(value),
            ("user", None, "email") => identity.email = Some(value),
            ("include", None, "path") => include(reader, file, &value, depth, identity),
            ("includeif", Some(condition), "path") => {
                match condition_holds(reader, file, condition) {
                    Some(true) => include(reader, file, &value, depth, identity),
                    Some(false) => {}
                    None => identity.unreadable_condition = true,
                }
            }
            _ => {}
        }
    }
}

fn include(reader: &Reader, from: &Path, path: &str, depth: usize, identity: &mut Identity) {
    if depth >= MAX_INCLUDE_DEPTH {
        identity.unreadable_condition = true;
        return;
    }
    let target = match (path.strip_prefix("~/"), reader.home) {
        (Some(rest), Some(home)) => home.join(rest),
        (Some(_), None) => return,
        (None, _) => from.parent().unwrap_or(Path::new("/")).join(path),
    };
    read_config(reader, &target, depth + 1, identity);
}

fn logical_lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut open = false;
    for line in text.lines() {
        let slashes = line.bytes().rev().take_while(|byte| *byte == b'\\').count();
        let continues = slashes % 2 == 1;
        let kept = if continues {
            &line[..line.len() - 1]
        } else {
            line
        };
        match lines.last_mut() {
            Some(last) if open => last.push_str(kept),
            _ => lines.push(kept.to_string()),
        }
        open = continues;
    }
    lines
}

fn section_header(line: &str) -> Option<((String, Option<String>), &str)> {
    let inner = line.strip_prefix('[')?;
    let name_end =
        inner.find(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '-' | '.')))?;
    let name = inner[..name_end].to_ascii_lowercase();
    let after = inner[name_end..].trim_start();
    if let Some(rest) = after.strip_prefix(']') {
        return Some(((name, None), rest));
    }
    let quoted = after.strip_prefix('"')?;
    let mut subsection = String::new();
    let mut chars = quoted.char_indices();
    while let Some((at, ch)) = chars.next() {
        match ch {
            '\\' => subsection.push(chars.next()?.1),
            '"' => {
                let rest = quoted[at + 1..].trim_start().strip_prefix(']')?;
                return Some(((name, Some(subsection)), rest));
            }
            _ => subsection.push(ch),
        }
    }
    None
}

fn key_value(line: &str) -> Option<(String, String)> {
    let (key, raw) = line.split_once('=')?;
    let key = key.trim();
    let valid = key.starts_with(|ch: char| ch.is_ascii_alphabetic())
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-');
    valid.then(|| (key.to_ascii_lowercase(), config_value(raw)))
}

fn config_value(raw: &str) -> String {
    let mut value = String::new();
    let mut kept = 0;
    let mut quoted = false;
    let mut chars = raw.trim_start().chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                quoted = !quoted;
                kept = value.len();
                continue;
            }
            '#' | ';' if !quoted => break,
            '\\' => match chars.next() {
                Some('n') => value.push('\n'),
                Some('t') => value.push('\t'),
                Some(escaped) => value.push(escaped),
                None => {}
            },
            _ => value.push(ch),
        }
        if quoted || !ch.is_whitespace() {
            kept = value.len();
        }
    }
    value.truncate(kept);
    value
}

fn condition_holds(reader: &Reader, file: &Path, condition: &str) -> Option<bool> {
    let (pattern, fold) = match (
        condition.strip_prefix("gitdir:"),
        condition.strip_prefix("gitdir/i:"),
    ) {
        (Some(pattern), _) => (pattern, false),
        (_, Some(pattern)) => (pattern, true),
        _ => return None,
    };
    if pattern.contains(['[', '\\']) {
        return None;
    }
    let mut full = match (pattern.strip_prefix("~/"), pattern.strip_prefix("./")) {
        (Some(rest), _) => match reader.home {
            Some(home) => format!("{}/{rest}", home.display()),
            None => return Some(false),
        },
        (_, Some(rest)) => {
            let file = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
            format!(
                "{}/{rest}",
                file.parent().unwrap_or(Path::new("")).display()
            )
        }
        _ if pattern.starts_with('/') => pattern.to_string(),
        _ => format!("**/{pattern}"),
    };
    if full.ends_with('/') {
        full.push_str("**");
    }
    let spelled = |text: String| if fold { text.to_lowercase() } else { text };
    let pattern = spelled(full);
    Some(reader.git_dirs.iter().any(|dir| {
        path_matches(
            pattern.as_bytes(),
            spelled(dir.to_string_lossy().into_owned()).as_bytes(),
        )
    }))
}

fn path_matches(pattern: &[u8], text: &[u8]) -> bool {
    match pattern {
        [] => text.is_empty(),
        [b'*', b'*', b'/', rest @ ..] => {
            path_matches(rest, text)
                || (0..text.len()).any(|at| text[at] == b'/' && path_matches(rest, &text[at + 1..]))
        }
        [b'*', b'*'] => true,
        [b'*', rest @ ..] => {
            let segment = text
                .iter()
                .position(|byte| *byte == b'/')
                .unwrap_or(text.len());
            (0..=segment).any(|taken| path_matches(rest, &text[taken..]))
        }
        [b'?', rest @ ..] => {
            text.first().is_some_and(|byte| *byte != b'/') && path_matches(rest, &text[1..])
        }
        [byte, rest @ ..] => text.first() == Some(byte) && path_matches(rest, &text[1..]),
    }
}

fn run_config(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let words = positionals_from(args, 1);
    let requested = match words.as_slice() {
        [key] if key == "principal" => None,
        [key, id] if key == "principal" => Some(id),
        _ => return Err(usage("napl config takes principal and, to set it, one id")),
    };
    let workspace = resolve_workspace(cwd, args)?;
    if let Some(id) = requested {
        if !id_is_valid(id) {
            return Err(usage(
                "a principal id is 1 to 128 letters, digits, dots, underscores, at signs and hyphens",
            ));
        }
        write_configured(&workspace, id).map_err(|err| {
            error(
                OutcomeCode::IoError,
                format!("the principal is not writable: {err}"),
            )
        })?;
    }
    let found = principal(&workspace);
    Ok(CliResult {
        stdout: canonical_bytes(&json!({
            "v": 1,
            "outcome": "success",
            "principal": found.id,
            "source": found.source,
        })),
        exit_code: 0,
    })
}
