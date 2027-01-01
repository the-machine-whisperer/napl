use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use napl_redact::{load_config, redact, RedactConfig};
use serde_json::{json, Value};

use crate::canon::canonical_bytes;
use crate::cli::{
    flag, switch, value, wants_human, CliResult, CommandSpec, FlagSpec, WORKSPACE_FLAG,
};
use crate::error::{error, OutcomeCode, Result};
use crate::event_store::{layout, reader, record, snapshot, usable};
use crate::installers::env::{self, Environment};
use crate::installers::git_hooks::{self, State};
use crate::installers::harness::{command_line, hooks, upgrades, Harness, BLOCK_BEGIN, HARNESSES};
use crate::installers::merge_json::{carries, mentions};
use crate::installers::record::{load, Manifest};
use crate::principal::{principal, UNRESOLVED};
use crate::requires::{self, Pin, INSTALLED, PIN_FILE};
use crate::version::CONTRACT_VERSION;
use crate::workspace::find_workspace_root;

const PROBLEMS_EXIT: i32 = 1;

const DESCRIBABLE_GAPS: [&str; 9] = [
    "payload-too-large",
    "payload-not-object",
    "malformed-payload",
    requires::SKEW_REASON,
    reader::TORN_TAIL,
    reader::CORRUPT_RECORD,
    reader::HOOK_INCOMPLETE,
    reader::EMPTY_SEGMENT,
    reader::UNREADABLE_SEGMENT,
];

const SNAPSHOT_FIXES: [(&str, &str); 2] = [
    (
        snapshot::TOO_LARGE_GAP,
        "snapshot-too-large: the workspace has too many files to compare, so only files named by edit tools are listed; add build output and generated trees to .gitignore, or keep the napl workspace in a smaller directory",
    ),
    (
        snapshot::FAILED_GAP,
        "snapshot-failed: the files of a turn could not be compared; make the workspace and the data directory readable and writable and free disk space, then the next prompt compares again",
    ),
];

const WORKFLOW_DIRS: [&str; 3] = [
    ".github/workflows",
    ".gitea/workflows",
    ".forgejo/workflows",
];

const PIPELINE_FILES: [&str; 4] = [
    ".gitlab-ci.yml",
    ".circleci/config.yml",
    "azure-pipelines.yml",
    "bitbucket-pipelines.yml",
];

const DOCTOR_FLAGS: &[FlagSpec] = &[
    value(
        "--bundle",
        "write a bug report with no prompt text to this path, which must not exist",
    ),
    switch("--json", "print canonical JSON even on a terminal"),
    WORKSPACE_FLAG,
];

pub fn commands() -> &'static [CommandSpec] {
    &[CommandSpec {
        name: "doctor",
        example: "napl doctor",
        summary: "check the install, pin, harness hooks, store and event log, naming each fix",
        usage: "napl doctor [--json] [--bundle <path>] [--workspace <path>]",
        flags: DOCTOR_FLAGS,
        passthrough: false,
        run: run_doctor,
    }]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Note,
    Warn,
    Fail,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Pass => "pass",
            Status::Note => "note",
            Status::Warn => "warn",
            Status::Fail => "fail",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Status::Pass => "ok",
            Status::Note => "note",
            Status::Warn => "warn",
            Status::Fail => "FAIL",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub id: String,
    pub status: Status,
    pub detail: String,
    pub fix: Option<String>,
}

impl Check {
    fn new(id: impl Into<String>, status: Status, detail: impl Into<String>) -> Check {
        Check {
            id: id.into(),
            status,
            detail: detail.into(),
            fix: None,
        }
    }

    fn fix(mut self, fix: impl Into<String>) -> Check {
        self.fix = Some(fix.into());
        self
    }

    fn to_json(&self) -> Value {
        let mut out = json!({"id": self.id, "status": self.status.name(), "detail": self.detail});
        if let Some(fix) = &self.fix {
            out["fix"] = json!(fix);
        }
        out
    }
}

fn run_doctor(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let root = match flag(args, "--workspace")? {
        Some(explicit) => cwd.join(explicit),
        None => find_workspace_root(cwd).unwrap_or_else(|| cwd.to_path_buf()),
    };
    let environment = env::read();
    let checks = run_checks(&root, &environment);
    let failed = checks.iter().any(|check| check.status == Status::Fail);
    let mut payload = json!({
        "v": 1,
        "contractVersion": CONTRACT_VERSION,
        "outcome": if failed { "problems" } else { "healthy" },
        "workspaceRoot": root.to_string_lossy(),
        "checks": checks.iter().map(Check::to_json).collect::<Vec<Value>>(),
    });
    let written = match flag(args, "--bundle")? {
        Some(path) => {
            let path = cwd.join(path);
            write_bundle(&path, &bundle(&root, &environment, &checks))?;
            payload["bundle"] = json!(path.to_string_lossy());
            Some(path)
        }
        None => None,
    };
    let stdout = if wants_human(args) {
        render(&root, &checks, written.as_deref()).into_bytes()
    } else {
        canonical_bytes(&payload)
    };
    Ok(CliResult {
        stdout,
        exit_code: if failed { PROBLEMS_EXIT } else { 0 },
    })
}

fn render(root: &Path, checks: &[Check], bundle: Option<&Path>) -> String {
    let width = checks.iter().map(|check| check.id.len()).max().unwrap_or(0);
    let mut out = format!("napl doctor: {}\n", root.display());
    for check in checks {
        out.push_str(&format!(
            "  {:4}  {:width$}  {}\n",
            check.status.label(),
            check.id,
            check.detail
        ));
        if let Some(fix) = &check.fix {
            out.push_str(&format!("        fix: {fix}\n"));
        }
    }
    if let Some(path) = bundle {
        out.push_str(&format!("bug report written to {}\n", path.display()));
    }
    out
}

pub fn run_checks(root: &Path, environment: &Environment) -> Vec<Check> {
    let workspace = root.join(".napl").is_dir();
    let mut out = vec![if workspace {
        Check::new("workspace", Status::Pass, "a .napl directory is here")
    } else {
        Check::new("workspace", Status::Fail, "no .napl directory is here")
            .fix("run napl init --agent <claude-code|codex|cursor|copilot>")
    }];
    out.push(install_check(environment));
    out.push(pin_check(root));
    out.extend(harness_checks(root, environment));
    out.push(git_hooks_check(root, environment));
    out.push(ci_check(root));
    if workspace {
        out.push(store_check(root));
    }
    out.push(events_check(root, environment));
    out.push(principal_check(root));
    out
}

fn on_path(environment: &Environment) -> Option<PathBuf> {
    let mut names = vec![format!("napl{}", std::env::consts::EXE_SUFFIX)];
    if cfg!(windows) {
        names.push("napl.cmd".to_string());
    }
    std::env::split_paths(environment.path.as_ref()?)
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|candidate| candidate.is_file() && git_hooks::is_executable(candidate))
}

fn is_wrapper(path: &Path) -> bool {
    let mut head = [0u8; 2];
    let script = std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut head));
    (script.is_ok() && &head == b"#!") || path.extension().is_some_and(|ext| ext == "cmd")
}

fn install_check(environment: &Environment) -> Check {
    let running = std::env::current_exe()
        .ok()
        .and_then(|path| std::fs::canonicalize(path).ok());
    let Some(found) = on_path(environment) else {
        let here = running
            .as_deref()
            .and_then(Path::parent)
            .map_or_else(String::new, |dir| format!(" ({})", dir.display()));
        return Check::new(
            "install",
            Status::Fail,
            "the harness hooks run `napl` by name and no napl is on PATH",
        )
        .fix(format!(
            "add the directory that holds napl{here} to PATH, or build it from source with `{}` and put ~/.cargo/bin on the PATH your coding agent sees",
            requires::BUILD_COMMAND
        ));
    };
    let same = std::fs::canonicalize(&found).ok() == running;
    if same {
        Check::new(
            "install",
            Status::Pass,
            format!("napl {INSTALLED} at {}", found.display()),
        )
    } else if is_wrapper(&found) {
        Check::new(
            "install",
            Status::Pass,
            format!("PATH finds the wrapper {}", found.display()),
        )
    } else {
        Check::new(
            "install",
            Status::Warn,
            format!(
                "PATH finds {}, which is not the napl running this check ({INSTALLED})",
                found.display()
            ),
        )
        .fix("put one napl first on PATH so hooks and you run the same one")
    }
}

fn pin_check(root: &Path) -> Check {
    let pin = requires::check(root);
    match &pin {
        Pin::Ok => Check::new(
            "pin",
            Status::Pass,
            format!("napl {INSTALLED} is inside {PIN_FILE}"),
        ),
        Pin::Absent => Check::new(
            "pin",
            Status::Warn,
            format!("no {PIN_FILE}, so any napl version is accepted"),
        )
        .fix("run napl init --agent <harness>, which writes one, and commit it"),
        Pin::Behind { .. } => Check::new(
            "pin",
            Status::Warn,
            requires::refusal_detail(&pin).unwrap_or_default(),
        )
        .fix(requires::install_command(&pin)),
        Pin::Mismatch { .. } => Check::new(
            "pin",
            Status::Fail,
            requires::refusal_detail(&pin).unwrap_or_default(),
        )
        .fix(requires::install_command(&pin)),
        Pin::Invalid(reason) => Check::new("pin", Status::Fail, format!("{PIN_FILE}: {reason}"))
            .fix(format!(
                "repair {PIN_FILE}, or delete it and run napl init --agent <harness>"
            )),
    }
}

pub(crate) fn json_file(path: &Path) -> Option<std::result::Result<Value, String>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => return None,
        Err(cause) => return Some(Err(cause.to_string())),
    };
    let body = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    Some(serde_json::from_slice(body).map_err(|cause| cause.to_string()))
}

pub(crate) fn hook_files(root: &Path, harness: Harness) -> Vec<String> {
    match harness {
        Harness::ClaudeCode => vec![
            harness.hook_file().to_string(),
            ".claude/settings.local.json".to_string(),
        ],
        Harness::Codex | Harness::Cursor => vec![harness.hook_file().to_string()],
        Harness::Copilot => {
            let mut found: Vec<String> = std::fs::read_dir(root.join(".github/hooks"))
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.ok())
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| name.ends_with(".json"))
                .map(|name| format!(".github/hooks/{name}"))
                .collect();
            found.sort();
            found
        }
    }
}

pub(crate) struct Registered {
    pub(crate) missing: Vec<&'static str>,
    pub(crate) any: bool,
    pub(crate) broken: Vec<(String, String)>,
    disabled: Option<String>,
    blocking: Vec<&'static str>,
}

fn switch_of(document: &Value) -> Option<bool> {
    document.get("disableAllHooks").and_then(Value::as_bool)
}

fn claude_disabled(root: &Path, environment: &Environment) -> Option<String> {
    let mut files = vec![
        (
            ".claude/settings.local.json".to_string(),
            root.join(".claude/settings.local.json"),
        ),
        (
            ".claude/settings.json".to_string(),
            root.join(".claude/settings.json"),
        ),
    ];
    if let Some(home) = environment.home_dir() {
        let path = home.join(".claude/settings.json");
        files.push((path.display().to_string(), path));
    }
    files
        .into_iter()
        .find_map(|(name, path)| {
            let on = switch_of(&json_file(&path)?.ok()?)?;
            Some((name, on))
        })
        .and_then(|(name, on)| on.then_some(name))
}

pub(crate) fn registered(root: &Path, environment: &Environment, harness: Harness) -> Registered {
    let mut documents = Vec::new();
    let mut broken = Vec::new();
    let mut disabled = None;
    for file in hook_files(root, harness) {
        match json_file(&root.join(&file)) {
            Some(Ok(document)) => {
                if switch_of(&document) == Some(true) {
                    disabled.get_or_insert(file);
                }
                documents.push(document);
            }
            Some(Err(reason)) => broken.push((file, reason)),
            None => {}
        }
    }
    let present: Vec<bool> = hooks(harness)
        .iter()
        .map(|hook| {
            let command = command_line(harness, hook.event);
            documents
                .iter()
                .filter_map(|document| document.get("hooks")?.get(hook.native))
                .any(|entry| mentions(entry, &command))
        })
        .collect();
    if harness == Harness::ClaudeCode {
        disabled = claude_disabled(root, environment);
    }
    let blocking = hooks(harness)
        .iter()
        .filter(|hook| {
            documents
                .iter()
                .filter_map(|document| document.get("hooks")?.get(hook.native))
                .any(|entry| {
                    upgrades(harness, hook)
                        .iter()
                        .any(|(old, _)| carries(entry, old))
                })
        })
        .map(|hook| hook.event)
        .collect();
    Registered {
        blocking,
        any: present.iter().any(|held| *held),
        missing: hooks(harness)
            .iter()
            .zip(present)
            .filter(|(_, held)| !held)
            .map(|(hook, _)| hook.event)
            .collect(),
        broken,
        disabled,
    }
}

fn server_in_json(root: &Path, file: &str) -> bool {
    matches!(json_file(&root.join(file)), Some(Ok(document)) if document.pointer("/mcpServers/napl").is_some())
}

fn server_in_toml(root: &Path, file: &str) -> bool {
    std::fs::read_to_string(root.join(file))
        .ok()
        .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
        .is_some_and(|document| {
            document
                .get("mcp_servers")
                .and_then(|servers| servers.as_table_like())
                .is_some_and(|table| table.get("napl").is_some())
        })
}

fn server_registered(root: &Path, harness: Harness) -> bool {
    match harness {
        Harness::Codex => server_in_toml(root, harness.mcp_file()),
        Harness::Copilot => {
            server_in_json(root, harness.mcp_file()) || server_in_json(root, ".mcp.json")
        }
        Harness::ClaudeCode | Harness::Cursor => server_in_json(root, harness.mcp_file()),
    }
}

fn instructed(root: &Path, harness: Harness) -> bool {
    let holds = |file: &str, mark: &str| {
        std::fs::read_to_string(root.join(file)).is_ok_and(|text| text.contains(mark))
    };
    match harness {
        Harness::ClaudeCode => {
            holds(harness.instruction_file(), "napl_propose") || holds("CLAUDE.md", "napl_propose")
        }
        Harness::Codex => holds(harness.instruction_file(), BLOCK_BEGIN),
        Harness::Cursor | Harness::Copilot => holds(harness.instruction_file(), "napl_propose"),
    }
}

pub(crate) fn plugin_enabled(root: &Path, environment: &Environment) -> bool {
    let mut files = vec![
        root.join(".claude/settings.local.json"),
        root.join(".claude/settings.json"),
    ];
    if let Some(home) = environment.home_dir() {
        files.push(home.join(".claude/settings.json"));
    }
    files
        .iter()
        .find_map(|file| {
            let document = json_file(file)?.ok()?;
            let enabled: Vec<bool> = document
                .get("enabledPlugins")?
                .as_object()?
                .iter()
                .filter(|(name, _)| name.starts_with("napl@"))
                .map(|(_, on)| on.as_bool() == Some(true))
                .collect();
            (!enabled.is_empty()).then(|| enabled.contains(&true))
        })
        .unwrap_or(false)
}

fn plugin_check(registered_here: bool) -> Check {
    if registered_here {
        Check::new(
            "plugin:claude-code",
            Status::Warn,
            "the napl plugin is enabled and this repository registers the hooks too, so each prompt is recorded twice",
        )
        .fix("run napl init --agent claude-code --remove, or disable the plugin")
    } else {
        Check::new(
            "plugin:claude-code",
            Status::Note,
            "the napl plugin is enabled; it brings the hooks and the server, which napl cannot read from here",
        )
    }
}

fn one_harness(
    root: &Path,
    environment: &Environment,
    harness: Harness,
    manifest: &Manifest,
) -> Vec<Check> {
    let name = harness.name();
    let found = registered(root, environment, harness);
    let server = server_registered(root, harness);
    let installed = manifest.harnesses.contains_key(name);
    if !installed && !found.any {
        return Vec::new();
    }
    let reinstall = format!("run napl init --agent {name}");
    let hooks_id = format!("hooks:{name}");
    let hooks_check = if let Some((file, reason)) = found.broken.first() {
        Check::new(
            &hooks_id,
            Status::Fail,
            format!("{file} cannot be read: {reason}"),
        )
        .fix(format!("repair the JSON in {file}, then {reinstall}"))
    } else if let Some(file) = &found.disabled {
        Check::new(
            &hooks_id,
            Status::Fail,
            format!("{file} sets disableAllHooks"),
        )
        .fix(format!("remove disableAllHooks from {file}"))
    } else if found.missing.is_empty() && !found.blocking.is_empty() {
        Check::new(
            &hooks_id,
            Status::Warn,
            format!(
                "hooks that can block when the napl on PATH is older: {}",
                found.blocking.join(", ")
            ),
        )
        .fix(reinstall.clone())
    } else if found.missing.is_empty() {
        Check::new(
            &hooks_id,
            Status::Pass,
            "all eight napl hooks are registered",
        )
    } else {
        Check::new(
            &hooks_id,
            Status::Fail,
            format!("hooks missing for: {}", found.missing.join(", ")),
        )
        .fix(reinstall.clone())
    };
    let mcp_id = format!("mcp:{name}");
    let mcp_check = if server {
        Check::new(
            &mcp_id,
            Status::Pass,
            format!("{} registers the napl server", harness.mcp_file()),
        )
    } else {
        Check::new(
            &mcp_id,
            Status::Fail,
            format!("{} does not register the napl server", harness.mcp_file()),
        )
        .fix(reinstall.clone())
    };
    let mut out = vec![hooks_check, mcp_check];
    if !instructed(root, harness) {
        out.push(
            Check::new(
                format!("instructions:{name}"),
                Status::Warn,
                format!(
                    "{} does not tell the agent about napl_propose",
                    harness.instruction_file()
                ),
            )
            .fix(reinstall),
        );
    }
    if harness == Harness::Codex {
        out.push(
            Check::new(
                "trust:codex",
                Status::Note,
                "Codex runs project hooks only in a trusted project and skips a changed hook until you trust it again; napl cannot read that state",
            )
            .fix("run /hooks in Codex and trust the napl hooks"),
        );
    }
    out
}

fn harness_checks(root: &Path, environment: &Environment) -> Vec<Check> {
    let manifest = match load(root) {
        Ok(manifest) => manifest,
        Err(cause) => {
            return vec![Check::new("installed", Status::Fail, cause.detail)
                .fix("restore .napl/install.json from git")]
        }
    };
    let mut out: Vec<Check> = HARNESSES
        .iter()
        .flat_map(|harness| one_harness(root, environment, *harness, &manifest))
        .collect();
    if plugin_enabled(root, environment) {
        let registered_here = out.iter().any(|check| check.id == "hooks:claude-code");
        out.push(plugin_check(registered_here));
    }
    if out.is_empty() {
        return vec![Check::new(
            "harness",
            Status::Warn,
            "no agent harness is set up to capture prompts here",
        )
        .fix("run napl init --agent <claude-code|codex|cursor|copilot>")];
    }
    out
}

fn git_hooks_check(root: &Path, environment: &Environment) -> Check {
    let id = "git-hooks";
    let Some(repository) = git_hooks::repository_of(root) else {
        return Check::new(id, Status::Note, "not a git repository");
    };
    let hooks = git_hooks::hooks_of(&repository, environment);
    let states =
        git_hooks::HOOK_NAMES.map(|name| (name, git_hooks::state(&repository, root, &hooks, name)));
    if let Some((name, _)) = states
        .iter()
        .find(|(_, state)| *state == State::NotExecutable)
    {
        let path = hooks.dir.join(name);
        return Check::new(
            id,
            Status::Fail,
            format!("{} is not executable", path.display()),
        )
        .fix(format!("chmod +x {}", path.display()));
    }
    let running = states
        .iter()
        .filter(|(_, state)| *state == State::Runs)
        .count();
    let manager = git_hooks::manager(&repository, root);
    let place = hooks.configured.as_ref().map_or_else(
        || "the repository hooks directory".to_string(),
        |value| format!("core.hooksPath = {value}"),
    );
    if running == states.len() {
        let detail = manager
            .filter(|found| found.names_napl(&[repository.root.as_path(), root]))
            .map_or_else(
                || "pre-commit and post-commit run napl".to_string(),
                |found| format!("{} runs napl", found.name()),
            );
        return Check::new(id, Status::Pass, detail);
    }
    if running > 0 {
        return Check::new(
            id,
            Status::Warn,
            format!("only one of the two napl git hooks runs from {place}"),
        )
        .fix("napl init --git-hooks");
    }
    let default = repository.common.join("hooks");
    if hooks.configured.is_some() && git_hooks::holds_own(&repository, &default) {
        return Check::new(
            id,
            Status::Warn,
            format!(
                "napl's hooks are in {}, but git runs the hooks of {place}",
                default.display()
            ),
        )
        .fix("napl init --git-hooks");
    }
    match manager {
        Some(found) if found.names_napl(&[repository.root.as_path(), root]) => Check::new(
            id,
            Status::Warn,
            format!(
                "{} names napl, but no hook git runs from {place} reaches it",
                found.name()
            ),
        )
        .fix(format!("install the hooks of {}", found.name())),
        Some(found) => Check::new(
            id,
            Status::Note,
            format!(
                "{} owns the git hooks and does not run napl (optional)",
                found.name()
            ),
        )
        .fix("napl init --git-hooks prints the lines to add"),
        None => Check::new(
            id,
            Status::Note,
            format!("no napl git hooks in {place} (they are optional)"),
        )
        .fix("napl init --git-hooks"),
    }
}

fn forge_url(url: &str) -> bool {
    match url.split_once("://") {
        Some((scheme, _)) => scheme != "file",
        None => url
            .split_once(':')
            .is_some_and(|(host, _)| host.len() > 1 && !host.contains('/')),
    }
}

fn has_forge_remote(config: &str) -> bool {
    let mut remote = false;
    config.lines().map(str::trim).any(|line| {
        if line.starts_with('[') {
            remote = line.starts_with("[remote ");
            return false;
        }
        remote
            && line.split_once('=').is_some_and(|(key, value)| {
                key.trim() == "url" && forge_url(value.trim().trim_matches('"'))
            })
    })
}

fn runs_spec_sync(workflow: &str) -> bool {
    workflow
        .lines()
        .map(|line| line.trim_start().trim_start_matches("- "))
        .filter(|line| !line.starts_with('#'))
        .any(|line| {
            line.contains("spec-sync") && (line.contains("napl") || line.starts_with("mode:"))
        })
}

fn workflow_files(repository: &Path) -> Vec<PathBuf> {
    let listed = WORKFLOW_DIRS
        .iter()
        .filter_map(|dir| std::fs::read_dir(repository.join(dir)).ok())
        .flat_map(|entries| entries.filter_map(|entry| entry.ok().map(|entry| entry.path())));
    let mut files: Vec<PathBuf> = PIPELINE_FILES
        .iter()
        .map(|file| repository.join(file))
        .chain(listed)
        .collect();
    files.sort();
    files
}

fn ci_check(root: &Path) -> Check {
    let id = "ci";
    let Some(repository) = git_hooks::repository_of(root) else {
        return Check::new(id, Status::Pass, "not a git repository");
    };
    let config = std::fs::read_to_string(repository.common.join("config")).unwrap_or_default();
    if !has_forge_remote(&config) {
        return Check::new(
            id,
            Status::Pass,
            "no forge remote, so no pull request to check",
        );
    }
    let runs = workflow_files(&repository.root)
        .into_iter()
        .find(|file| std::fs::read_to_string(file).is_ok_and(|text| runs_spec_sync(&text)));
    match runs {
        Some(file) => {
            let named = file.strip_prefix(&repository.root).unwrap_or(&file);
            Check::new(
                id,
                Status::Pass,
                format!("{} runs napl spec-sync", named.display()),
            )
        }
        None => Check::new(
            id,
            Status::Note,
            "the repository has a forge remote and no workflow runs napl spec-sync, so nothing checks the spec of a pull request",
        )
        .fix("add a workflow that runs napl ci spec-sync, as action/example-workflow.yml does, and make it a required check on the forge"),
    }
}

fn store_check(root: &Path) -> Check {
    let id = "store";
    let fix = "run napl fsck for each finding; restore missing objects with git checkout -- .napl/store, then run napl recover";
    match crate::porcelain::fsck_store(root) {
        Ok((true, _)) => Check::new(id, Status::Pass, "napl fsck finds nothing wrong"),
        Ok((false, report)) => {
            let count = report["findings"].as_array().map_or(0, Vec::len);
            Check::new(
                id,
                Status::Fail,
                format!("napl fsck reports {count} findings"),
            )
            .fix(fix)
        }
        Err(cause) => Check::new(id, Status::Fail, cause.detail).fix(fix),
    }
}

struct Events {
    segments: usize,
    records: usize,
    gaps: Vec<Value>,
}

fn data_dir(root: &Path, environment: &Environment) -> Option<PathBuf> {
    let base = crate::hook::data_base(environment.home.clone());
    let home = layout::data_home(environment.xdg_data.clone(), base)?;
    Some(layout::workspace_dir(&home, &layout::workspace_id(root)))
}

fn events_of(segments: &Path) -> std::io::Result<Events> {
    let scan = reader::scan(segments)?;
    let gap = |reason: &str, detail: Option<&str>, at: Option<&str>| {
        let mut out = json!({"reason": reason});
        if let Some(detail) = detail.filter(|_| DESCRIBABLE_GAPS.contains(&reason)) {
            out["detail"] = json!(detail);
        }
        if let Some(at) = at {
            out["at"] = json!(at);
        }
        out
    };
    let mut gaps: Vec<Value> = scan
        .gaps
        .iter()
        .map(|found| gap(found.reason, Some(&found.detail), None))
        .collect();
    gaps.extend(
        scan.records
            .iter()
            .filter(|held| record::kind_of(&held.value) == Some("gap"))
            .map(|held| {
                gap(
                    held.value["reason"].as_str().unwrap_or("unknown"),
                    held.value["detail"].as_str(),
                    held.value["at"].as_str(),
                )
            }),
    );
    Ok(Events {
        segments: scan.segments.len(),
        records: scan
            .records
            .iter()
            .filter(|held| record::kind_of(&held.value) == Some("event"))
            .count(),
        gaps,
    })
}

fn gap_fix(counted: &BTreeMap<String, usize>, segments: &Path) -> String {
    let mut fixes: Vec<String> = SNAPSHOT_FIXES
        .iter()
        .filter(|(reason, _)| counted.contains_key(*reason))
        .map(|(_, fix)| (*fix).to_string())
        .collect();
    if counted.len() > fixes.len() {
        let which = if fixes.is_empty() {
            "those"
        } else {
            "the other"
        };
        fixes.push(format!(
            "prompts in {which} gaps were not captured; see the records under {}",
            segments.display()
        ));
    }
    fixes.join("; ")
}

fn events_check(root: &Path, environment: &Environment) -> Check {
    let id = "events";
    let Some(dir) = data_dir(root, environment) else {
        return Check::new(
            id,
            Status::Fail,
            "there is no data directory to keep prompt events in",
        )
        .fix(format!(
            "set {} or XDG_DATA_HOME to an absolute path",
            layout::BASE_VARIABLE
        ));
    };
    let segments = layout::segments_dir(&dir);
    if let Err(cause) = usable::writable(&segments) {
        return Check::new(
            id,
            Status::Fail,
            format!("prompt events cannot be recorded: {cause}"),
        )
        .fix("make the data directory writable, or set XDG_DATA_HOME to one that is");
    }
    if !segments.exists() {
        return Check::new(
            id,
            Status::Note,
            "no prompt events yet; send your agent a prompt, then run napl doctor again",
        );
    }
    let locked = std::fs::metadata(&segments).is_ok_and(|meta| meta.permissions().readonly());
    if locked {
        return Check::new(
            id,
            Status::Fail,
            format!("{} is read-only", segments.display()),
        )
        .fix(format!("chmod u+w {}", segments.display()));
    }
    match events_of(&segments) {
        Err(cause) => Check::new(id, Status::Fail, format!("{}: {cause}", segments.display()))
            .fix(format!("make {} readable by you", segments.display())),
        Ok(events) if events.gaps.is_empty() => Check::new(
            id,
            Status::Pass,
            format!("{} events, no capture gaps", events.records),
        ),
        Ok(events) => {
            let mut counted: BTreeMap<String, usize> = BTreeMap::new();
            for gap in &events.gaps {
                *counted
                    .entry(gap["reason"].as_str().unwrap_or("unknown").to_string())
                    .or_default() += 1;
            }
            let listed: Vec<String> = counted
                .iter()
                .map(|(reason, count)| format!("{reason} x{count}"))
                .collect();
            Check::new(
                id,
                Status::Warn,
                format!(
                    "{} events; capture gaps: {}",
                    events.records,
                    listed.join(", ")
                ),
            )
            .fix(gap_fix(&counted, &segments))
        }
    }
}

fn principal_check(root: &Path) -> Check {
    let who = principal(root);
    if who.source == UNRESOLVED {
        return Check::new(
            "principal",
            Status::Warn,
            "no principal is configured and git names no user, so approvals cannot say who decided",
        )
        .fix("napl config principal <id>, or git config --global user.email you@example.com");
    }
    Check::new(
        "principal",
        Status::Pass,
        format!("approvals are recorded as {} (from {})", who.id, who.source),
    )
}

fn parsed_or_null(path: &Path) -> Value {
    match json_file(path) {
        Some(Ok(value)) => value,
        Some(Err(reason)) => json!({"unreadable": reason}),
        None => Value::Null,
    }
}

fn scrubbed(value: Value, config: &RedactConfig) -> Value {
    match value {
        Value::String(text) => Value::String(redact(&text, config).text),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| scrubbed(item, config))
                .collect(),
        ),
        Value::Object(members) => Value::Object(
            members
                .into_iter()
                .map(|(key, item)| (redact(&key, config).text, scrubbed(item, config)))
                .collect(),
        ),
        other => other,
    }
}

fn bundle(root: &Path, environment: &Environment, checks: &[Check]) -> Value {
    let events = data_dir(root, environment)
        .map(|dir| layout::segments_dir(&dir))
        .filter(|segments| segments.exists())
        .and_then(|segments| events_of(&segments).ok());
    let installed: Vec<String> = load(root)
        .map(|manifest| manifest.harnesses.into_keys().collect())
        .unwrap_or_default();
    let registration: Vec<Value> = HARNESSES
        .iter()
        .map(|harness| {
            let found = registered(root, environment, *harness);
            json!({
                "harness": harness.name(),
                "hooksMissing": found.missing,
                "mcp": server_registered(root, *harness),
            })
        })
        .collect();
    let report = json!({
        "v": 1,
        "napl": INSTALLED,
        "contractVersion": CONTRACT_VERSION,
        "platform": {"os": std::env::consts::OS, "arch": std::env::consts::ARCH},
        "checks": checks.iter().map(Check::to_json).collect::<Vec<Value>>(),
        "pin": parsed_or_null(&root.join(PIN_FILE)),
        "policy": parsed_or_null(&root.join(".napl/policy.json")),
        "installed": installed,
        "registration": registration,
        "events": events.as_ref().map(|held| json!({"segments": held.segments, "records": held.records})),
        "captureGaps": events.map(|held| held.gaps).unwrap_or_default(),
    });
    let mut config = load_config(root).unwrap_or_default();
    config.home = environment
        .home_dir()
        .map(|home| home.to_string_lossy().into_owned());
    config.user = environment.home_dir().and_then(|home| {
        home.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    });
    scrubbed(report, &config)
}

#[cfg(unix)]
fn private(options: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    use std::os::unix::fs::OpenOptionsExt as _;
    options.mode(0o600)
}

#[cfg(not(unix))]
fn private(options: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    options
}

fn write_bundle(path: &Path, report: &Value) -> Result<()> {
    let written = private(std::fs::OpenOptions::new().write(true).create_new(true))
        .open(path)
        .and_then(|mut file| file.write_all(&canonical_bytes(report)));
    written.map_err(|cause| {
        error(
            OutcomeCode::IoError,
            format!("cannot write the bug report to {}: {cause}", path.display()),
        )
    })
}
