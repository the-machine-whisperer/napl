use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::doctor;
use crate::event_store::reader::{self, Record};
use crate::event_store::{layout, links, record, ulid};
use crate::installers::env::{self, Environment};
use crate::installers::harness::{command_line, hooks, Harness, HARNESSES};
use crate::installers::merge_json::{mentions, runs};

const RECENT_SEGMENTS: usize = 256;
const PROMPT_HOOK: &str = "prompt";
const CODEX_PROJECT_CONFIG: &str = ".codex/config.toml";
const MANAGED_CLAUDE: [&str; 2] = [
    "/etc/claude-code/managed-settings.json",
    "/Library/Application Support/ClaudeCode/managed-settings.json",
];
const MANAGED_CODEX: &str = "/etc/codex/requirements.toml";

type Unreadable = (String, String);

struct Look {
    registered: bool,
    set_up: bool,
    unreadable: Option<Unreadable>,
    project_unreadable: bool,
}

fn native(harness: Harness) -> &'static str {
    hooks(harness)
        .iter()
        .find(|hook| hook.event == PROMPT_HOOK)
        .map_or("", |hook| hook.native)
}

fn toml_text(path: &Path) -> Result<Option<String>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(cause) => return Err(cause.to_string()),
    };
    text.parse::<toml_edit::DocumentMut>()
        .map_err(|cause| cause.to_string())?;
    Ok(Some(text))
}

fn toml_runs(text: &str, command: &str) -> bool {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .any(|line| runs(line, command))
}

fn holds_prompt_hook(path: &Path, harness: Harness) -> Result<bool, String> {
    let command = command_line(harness, PROMPT_HOOK);
    if path
        .extension()
        .is_some_and(|extension| extension == "toml")
    {
        return Ok(toml_text(path)?.is_some_and(|text| toml_runs(&text, &command)));
    }
    let Some(document) = doctor::json_file(path).transpose()? else {
        return Ok(false);
    };
    Ok(document
        .get("hooks")
        .and_then(|held| held.get(native(harness)))
        .is_some_and(|entry| mentions(entry, &command)))
}

fn json_files_in(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect()
}

fn user_files(environment: &Environment, harness: Harness) -> Vec<PathBuf> {
    let home = environment.home_dir();
    let below = |names: &[&str]| -> Vec<PathBuf> {
        home.iter()
            .flat_map(|home| names.iter().map(|name| home.join(name)))
            .collect()
    };
    match harness {
        Harness::ClaudeCode => {
            let mut files = below(&[".claude/settings.json"]);
            files.extend(MANAGED_CLAUDE.map(PathBuf::from));
            files
        }
        Harness::Codex => {
            let mut files = below(&[".codex/hooks.json", CODEX_PROJECT_CONFIG]);
            files.push(PathBuf::from(MANAGED_CODEX));
            files
        }
        Harness::Cursor => below(&[".cursor/hooks.json"]),
        Harness::Copilot => home
            .map(|home| json_files_in(&home.join(".copilot/hooks")))
            .unwrap_or_default(),
    }
}

fn names_server(workspace: &Path, harness: Harness) -> Result<bool, String> {
    let path = workspace.join(harness.mcp_file());
    if harness == Harness::Codex {
        let Some(text) = toml_text(&path)? else {
            return Ok(false);
        };
        return Ok(text
            .parse::<toml_edit::DocumentMut>()
            .ok()
            .is_some_and(|document| {
                document
                    .get("mcp_servers")
                    .and_then(|servers| servers.as_table_like())
                    .is_some_and(|table| table.get("napl").is_some())
            }));
    }
    let document = doctor::json_file(&path).transpose()?;
    Ok(document.is_some_and(|document| document.pointer("/mcpServers/napl").is_some()))
}

fn look(workspace: &Path, environment: &Environment, harness: Harness) -> Look {
    let project = doctor::registered(workspace, environment, harness);
    let mut registered = !project.missing.contains(&PROMPT_HOOK)
        || (harness == Harness::ClaudeCode && doctor::plugin_enabled(workspace, environment));
    let mut set_up = project.any;
    let mut unreadable: Option<Unreadable> = project.broken.into_iter().next();
    match names_server(workspace, harness) {
        Ok(named) => set_up |= named,
        Err(reason) => {
            unreadable.get_or_insert((harness.mcp_file().to_string(), reason));
        }
    }
    if harness == Harness::Codex {
        let inline = toml_text(&workspace.join(CODEX_PROJECT_CONFIG))
            .ok()
            .flatten();
        if let Some(text) = inline {
            registered |= toml_runs(&text, &command_line(harness, PROMPT_HOOK));
            set_up |= hooks(harness)
                .iter()
                .any(|hook| toml_runs(&text, &command_line(harness, hook.event)));
        }
    }
    let project_unreadable = unreadable.is_some();
    for path in user_files(environment, harness) {
        if registered {
            break;
        }
        match holds_prompt_hook(&path, harness) {
            Ok(held) => registered = held,
            Err(reason) => {
                unreadable.get_or_insert((path.display().to_string(), reason));
            }
        }
    }
    Look {
        registered,
        set_up,
        unreadable,
        project_unreadable,
    }
}

fn modified_millis(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let since = modified.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(since.as_millis()).ok()
}

fn configuration_changed(
    workspace: &Path,
    environment: &Environment,
    harness: Harness,
) -> Option<u64> {
    let own = workspace.join(harness.hook_file());
    let own_changed = modified_millis(&own).or_else(|| modified_millis(own.parent()?));
    let mut others: Vec<PathBuf> = doctor::hook_files(workspace, harness)
        .iter()
        .map(|file| workspace.join(file))
        .collect();
    if harness == Harness::Codex {
        others.push(workspace.join(CODEX_PROJECT_CONFIG));
    }
    others.extend(user_files(environment, harness));
    others
        .iter()
        .filter_map(|path| modified_millis(path))
        .chain(own_changed)
        .max()
}

fn of_harness(found: &Record, harness: Harness) -> bool {
    record::kind_of(&found.value) == Some("event")
        && found.value["event"]["harness"] == harness.name()
}

fn came_back(
    since: u64,
    records: &[Record],
    workspace: &Path,
    environment: &Environment,
    harness: Harness,
) -> bool {
    let captured = records
        .iter()
        .filter(|found| {
            of_harness(found, harness) && found.value["event"]["event"] == links::PROMPT_EVENT
        })
        .filter_map(|found| ulid::millis_of(&found.id))
        .max();
    captured.is_some_and(|captured| {
        captured > since
            && configuration_changed(workspace, environment, harness)
                .is_some_and(|changed| changed > captured)
    })
}

fn detail(harness: Harness) -> String {
    let name = harness.name();
    format!(
        "{name}: the prompt hook {} (`{}`) is registered in no project, local or user configuration {name} reads, so its prompts are not captured; run napl init --agent {name}",
        native(harness),
        command_line(harness, PROMPT_HOOK)
    )
}

pub fn signal(workspace: &Path) -> std::io::Result<()> {
    let environment = env::read();
    let data = links::data_dir(workspace)?;
    let mut recent: Option<Vec<Record>> = None;
    for harness in HARNESSES {
        let marker = data.join(format!("{}-{}", links::HOOKS_MISSING_GAP, harness.name()));
        let found = look(workspace, &environment, harness);
        if found.registered {
            match std::fs::remove_file(&marker) {
                Err(cause) if cause.kind() != std::io::ErrorKind::NotFound => return Err(cause),
                _ => continue,
            }
        }
        let records = match &mut recent {
            Some(records) => records,
            empty => {
                let segments = layout::segments_dir(&data);
                empty.insert(reader::scan_newest(&segments, Some(RECENT_SEGMENTS))?.records)
            }
        };
        let set_up = found.set_up || records.iter().any(|held| of_harness(held, harness));
        if let Some((file, reason)) = found.unreadable {
            if set_up || found.project_unreadable {
                eprintln!(
                    "napl precommit: cannot tell whether the {} hooks are registered, so no capture gap is recorded: {file} cannot be read: {reason}",
                    harness.name()
                );
            }
            continue;
        }
        if !set_up {
            continue;
        }
        let told = modified_millis(&marker);
        if told.is_some_and(|since| !came_back(since, records, workspace, &environment, harness)) {
            continue;
        }
        links::record_gap(workspace, links::HOOKS_MISSING_GAP, &detail(harness))?;
        layout::write_private_atomic(&marker, harness.name().as_bytes())?;
    }
    Ok(())
}
