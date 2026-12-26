use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::env::Environment;
use super::files;
use crate::error::{error, OutcomeCode, Result};

const HOOK_NAMES: [&str; 2] = ["pre-commit", "post-commit"];
const MAX_INCLUDES: usize = 8;

const LEFTHOOK_FILES: [&str; 6] = [
    "lefthook.yml",
    "lefthook.yaml",
    "lefthook.toml",
    ".lefthook.yml",
    ".lefthook.yaml",
    ".lefthook.toml",
];
const PRE_COMMIT_FILES: [&str; 2] = [".pre-commit-config.yaml", "prek.toml"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Manager {
    HooksPath(String),
    Husky,
    Lefthook(&'static str),
    PreCommit(&'static str),
}

impl Manager {
    pub fn name(&self) -> String {
        match self {
            Manager::HooksPath(dir) => format!("core.hooksPath = {dir}"),
            Manager::Husky => "husky (.husky/)".to_string(),
            Manager::Lefthook(file) => format!("lefthook ({file})"),
            Manager::PreCommit(file) => format!("pre-commit ({file})"),
        }
    }

    fn config(&self, repository: &Path) -> Vec<PathBuf> {
        match self {
            Manager::HooksPath(dir) => HOOK_NAMES
                .iter()
                .map(|name| repository.join(dir).join(name))
                .collect(),
            Manager::Husky => HOOK_NAMES
                .iter()
                .map(|name| repository.join(".husky").join(name))
                .collect(),
            Manager::Lefthook(file) | Manager::PreCommit(file) => vec![repository.join(file)],
        }
    }

    pub fn calls_napl(&self, repository: &Path) -> bool {
        self.config(repository).iter().any(|path| {
            std::fs::read_to_string(path).is_ok_and(|text| text.contains("napl precommit"))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    pub root: PathBuf,
    pub common: PathBuf,
    pub workspace: String,
}

pub fn repository_of(workspace: &Path) -> Option<Repository> {
    let root = crate::git::enclosing_repository(workspace)?;
    let common = crate::git::common_git_dir(workspace)?;
    let workspace = workspace
        .strip_prefix(&root)
        .map(|relative| relative.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    Some(Repository {
        root,
        common,
        workspace,
    })
}

fn git_dir(repository: &Path) -> Option<PathBuf> {
    let entry = repository.join(".git");
    if entry.is_dir() {
        return Some(entry);
    }
    let text = std::fs::read_to_string(entry).ok()?;
    let target = text.strip_prefix("gitdir:")?.trim();
    Some(repository.join(target))
}

pub fn config_files(repository: Option<&Repository>, environment: &Environment) -> Vec<PathBuf> {
    let mut out = vec![PathBuf::from("/etc/gitconfig")];
    if let Some(dir) = environment.git_config_dir() {
        out.push(dir.join("git/config"));
    }
    if let Some(home) = environment.home_dir() {
        out.push(home.join(".gitconfig"));
    }
    if let Some(repository) = repository {
        out.push(repository.common.join("config"));
        if let Some(dir) = git_dir(&repository.root) {
            out.push(dir.join("config.worktree"));
        }
    }
    out
}

fn config_value(raw: &str) -> String {
    let text = raw.trim();
    let text = if let Some(rest) = text.strip_prefix('"') {
        rest.split('"').next().unwrap_or_default()
    } else {
        text.split(['#', ';']).next().unwrap_or_default().trim_end()
    };
    text.to_string()
}

fn included(file: &Path, value: &str, environment: &Environment) -> PathBuf {
    if let Some(rest) = value.strip_prefix("~/") {
        if let Some(home) = environment.home_dir() {
            return home.join(rest);
        }
    }
    file.parent().unwrap_or(Path::new("/")).join(value)
}

fn visit(
    file: &Path,
    environment: &Environment,
    depth: usize,
    out: &mut Vec<(String, String, String)>,
) {
    let Ok(text) = std::fs::read_to_string(file) else {
        return;
    };
    let mut section = String::new();
    for line in text.lines() {
        let mut rest = line.trim();
        if let Some(header) = rest.strip_prefix('[') {
            let Some((name, after)) = header.split_once(']') else {
                continue;
            };
            section = name
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            rest = after.trim();
        }
        let Some((key, value)) = rest.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = config_value(value);
        if matches!(section.as_str(), "include" | "includeif") && key == "path" {
            if depth < MAX_INCLUDES {
                visit(
                    &included(file, &value, environment),
                    environment,
                    depth + 1,
                    out,
                );
            }
            continue;
        }
        out.push((section.clone(), key, value));
    }
}

pub fn settings(
    repository: Option<&Repository>,
    environment: &Environment,
) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for file in config_files(repository, environment) {
        visit(&file, environment, 0, &mut out);
    }
    out
}

pub fn setting(held: &[(String, String, String)], section: &str, key: &str) -> Option<String> {
    held.iter()
        .rev()
        .find(|(in_section, name, _)| in_section == section && name == key)
        .map(|(_, _, value)| value.clone())
}

pub fn manager(
    repository: &Repository,
    workspace: &Path,
    environment: &Environment,
) -> Option<Manager> {
    if let Some(dir) = setting(
        &settings(Some(repository), environment),
        "core",
        "hookspath",
    ) {
        return Some(Manager::HooksPath(dir));
    }
    let places = [repository.root.as_path(), workspace];
    if places.iter().any(|place| place.join(".husky").is_dir()) {
        return Some(Manager::Husky);
    }
    let present = |file: &&str| places.iter().any(|place| place.join(file).is_file());
    if let Some(file) = LEFTHOOK_FILES.into_iter().find(present) {
        return Some(Manager::Lefthook(file));
    }
    PRE_COMMIT_FILES
        .into_iter()
        .find(present)
        .map(Manager::PreCommit)
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

pub fn command(hook: &str, workspace: &str) -> String {
    let git = "git -c core.quotePath=false";
    let (relative, flag, store) = if workspace.is_empty() {
        (
            String::new(),
            String::new(),
            format!("{git} ls-files --cached .napl/store"),
        )
    } else {
        let prefix = format!("{workspace}/");
        let pattern = prefix
            .replace('\\', "\\\\")
            .replace('|', "\\|")
            .replace('.', "\\.")
            .replace('*', "\\*")
            .replace('[', "\\[")
            .replace('^', "\\^")
            .replace('$', "\\$");
        (
            format!(" --relative={}", quoted(&prefix)),
            format!(" --workspace {}", quoted(workspace)),
            format!(
                "{git} ls-files --cached {} | sed {}",
                quoted(&format!("{prefix}.napl/store")),
                quoted(&format!("s|^{pattern}||"))
            ),
        )
    };
    if hook == "pre-commit" {
        format!("{{ {git} diff --cached --name-only{relative}; {store}; }} | napl precommit{flag}")
    } else {
        format!("{git} diff-tree --no-commit-id --name-only -r --root{relative} HEAD | napl postcommit{flag}")
    }
}

pub fn script(hook: &str, workspace: &str) -> String {
    format!(
        "#!/bin/sh\ncommand -v napl >/dev/null 2>&1 || {{ echo \"napl is not on PATH, so the napl {hook} check did not run\" >&2; exit 0; }}\n{}\n",
        command(hook, workspace)
    )
}

fn yaml_scalar(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

pub fn snippet(manager: &Manager, workspace: &str) -> String {
    let pre = command("pre-commit", workspace);
    let post = command("post-commit", workspace);
    match manager {
        Manager::HooksPath(dir) => format!(
            "add to {dir}/pre-commit:\n{pre}\n\nadd to {dir}/post-commit:\n{post}\n"
        ),
        Manager::Husky => format!(
            "add to .husky/pre-commit:\n{pre}\n\nadd to .husky/post-commit:\n{post}\n"
        ),
        Manager::Lefthook(file) => format!(
            "add to {file}:\npre-commit:\n  commands:\n    napl:\n      run: {}\npost-commit:\n  commands:\n    napl:\n      run: {}\n",
            yaml_scalar(&pre),
            yaml_scalar(&post)
        ),
        Manager::PreCommit(file) => format!(
            "add under `repos:` in {file}, then run `pre-commit install --hook-type pre-commit --hook-type post-commit`:\n- repo: local\n  hooks:\n    - id: napl-precommit\n      name: napl precommit\n      entry: sh -c\n      args: [{}]\n      language: system\n      pass_filenames: false\n      always_run: true\n    - id: napl-postcommit\n      name: napl postcommit\n      entry: sh -c\n      args: [{}]\n      language: system\n      stages: [post-commit]\n      pass_filenames: false\n      always_run: true\n",
            yaml_scalar(&pre),
            yaml_scalar(&post)
        ),
    }
}

#[cfg(unix)]
fn executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .map_err(|cause| crate::disk::io(path, &cause))
}

#[cfg(not(unix))]
fn executable(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
pub fn is_executable(path: &Path) -> bool {
    path.is_file()
}

fn required(workspace: &Path) -> Result<Repository> {
    repository_of(workspace).ok_or_else(|| {
        error(
            OutcomeCode::IoError,
            "napl init --git-hooks needs a git repository: no ancestor of the workspace holds a .git entry",
        )
    })
}

pub fn install(workspace: &Path, environment: &Environment) -> Result<Value> {
    let repository = required(workspace)?;
    if let Some(found) = manager(&repository, workspace, environment) {
        return Ok(json!({
            "manager": found.name(),
            "snippet": snippet(&found, &repository.workspace),
            "written": Vec::<String>::new(),
        }));
    }
    let hooks = repository.common.join("hooks");
    let mut written = Vec::new();
    let mut existing = Vec::new();
    for name in HOOK_NAMES {
        let path = hooks.join(name);
        let body = script(name, &repository.workspace);
        match std::fs::symlink_metadata(&path) {
            Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => {
                files::write(&path, body.as_bytes())?;
                executable(&path)?;
                written.push(name.to_string());
            }
            _ => {
                if !std::fs::read(&path).is_ok_and(|held| held == body.as_bytes()) {
                    existing.push(json!({
                        "hook": name,
                        "reason": "a hook is already there and napl never overwrites one",
                        "snippet": command(name, &repository.workspace),
                    }));
                }
            }
        }
    }
    Ok(json!({"existing": existing, "written": written}))
}

pub fn remove(workspace: &Path) -> Result<Value> {
    let repository = required(workspace)?;
    let hooks = repository.common.join("hooks");
    let mut removed = Vec::new();
    let mut kept = Vec::new();
    for name in HOOK_NAMES {
        let path = hooks.join(name);
        let Some(held) = files::read(&path)? else {
            continue;
        };
        if held == script(name, &repository.workspace).as_bytes() {
            files::delete(&path)?;
            removed.push(name.to_string());
        } else {
            kept.push(name.to_string());
        }
    }
    Ok(json!({"kept": kept, "removed": removed}))
}

pub fn installed(repository: &Repository) -> Vec<(&'static str, bool)> {
    HOOK_NAMES
        .into_iter()
        .filter(|name| {
            std::fs::read(repository.common.join("hooks").join(name))
                .is_ok_and(|held| held == script(name, &repository.workspace).as_bytes())
        })
        .map(|name| {
            (
                name,
                is_executable(&repository.common.join("hooks").join(name)),
            )
        })
        .collect()
}
