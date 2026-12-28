use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use napl_redact::{parse_config, SpecAllowance};
use napl_store::store_io::{load_pack_index, loose_object_names, pack_names};
use serde_json::{json, Value};

use super::decisions::{undecided_bytes, Judge};
use super::outside::outside_covers;
use super::policy::{default_policy, failure_json, load_policy_file, parse_policy, POLICY_FILE};
use super::queue::plain;
use super::spec_gate::{self, Finding, Recorded, Scope, Spec};
use super::staged::{self, repository_prefix, Staged};
use super::unattributed;
use super::{emit, refusal_body, FINDINGS_EXIT};
use crate::cli::{resolve_workspace, CliResult};
use crate::disk::{self, Store, STORE_DIR};
use crate::error::{error, OutcomeCode, Result};
use crate::event_store::links::{
    self, PromptEvent, PROMPT_EVENT, REMINDER_MARKER, SESSION_END_EVENT, STOP_EVENT,
};
use crate::event_store::origin::HARNESS_ORIGIN;
use crate::event_store::{record, usable};
use crate::git::{common_git_dir, git_dir};
use crate::kinds::ModuleKind;
use crate::maintenance::pack_store_error;
use crate::proposals::{self, Proposal, REF_DIR};
use crate::reconcile::{self, Basis, Change, Module};
use crate::scrub::{
    allowance, spec_config, spec_finding, spec_hits, unallowed_hits, unix_text, unread_finding,
    veiled, SpecHit, CONFIG_UNREAD, SECRET_IN_SPEC,
};
use crate::source::{parse_source, SourceModule};
use crate::store_view::ObjectSource as _;
use crate::workspace::{covered_files, covers_path, is_source_path, source_paths};

const NAMED: usize = 20;
const REDACT_FILE: &str = ".napl/redact.json";
const SAID_PER_NAME: usize = 10;
const GAP: &str = "gate-bypassed";
const STORE_UNUSABLE: &str = "store-unusable";
const CODE_UNEXPLAINED: &str = "code-unexplained";
const CODE_OUTSIDE: &str = "code-outside-covers";
const UNSHARED: &str = "proposals-unshared";
const UNCHECKED: &str = "code-unchecked";

struct HookEnv {
    index: Option<PathBuf>,
    sessions: Vec<String>,
}

fn hook_env(cwd: &Path) -> HookEnv {
    let named = |held: Option<OsString>| held.filter(|value| !value.is_empty());
    HookEnv {
        index: named(std::env::var_os("GIT_INDEX_FILE")).map(|index| cwd.join(index)),
        sessions: [
            named(std::env::var_os("CLAUDE_CODE_SESSION_ID")),
            named(std::env::var_os("CODEX_THREAD_ID")),
        ]
        .into_iter()
        .flatten()
        .filter_map(|session| session.into_string().ok())
        .collect(),
    }
}

fn unreadable(err: std::io::Error) -> crate::error::CompilerError {
    error(
        OutcomeCode::IoError,
        format!("the staged state is unreadable: {err}"),
    )
}

fn piped_paths(workspace: &Path) -> Result<BTreeSet<String>> {
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw).map_err(|err| {
        error(
            OutcomeCode::IoError,
            format!("the path list is unreadable: {err}"),
        )
    })?;
    let prefix = repository_prefix(workspace);
    Ok(raw
        .lines()
        .map(|line| line.trim().trim_start_matches("./"))
        .filter(|line| !line.is_empty())
        .map(|line| {
            line.strip_prefix(prefix.as_str())
                .unwrap_or(line)
                .to_string()
        })
        .collect())
}

pub fn undispositioned_refusal(effective: &Value, events: &[PromptEvent]) -> Option<Value> {
    if events.is_empty() || effective["commitGate"].as_str() != Some("undispositioned") {
        return None;
    }
    let mut body = refusal_body(
        "prompts-undispositioned",
        "commit-gate",
        &format!(
            "{} prompt(s) in this workspace have no disposition; have the agent call napl_propose for each, or set commitGate to off in the policy file and approve that change in napl review",
            events.len()
        ),
        FINDINGS_EXIT,
    );
    body["promptEventIds"] = events.iter().map(|event| json!(event.id)).collect();
    Some(body)
}

fn carriers(store: &Store) -> Result<BTreeMap<String, Vec<String>>> {
    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for name in loose_object_names(&store.root).map_err(pack_store_error)? {
        let path = format!("{STORE_DIR}/objects/{}/{}", &name[..2], &name[2..]);
        found.entry(name).or_default().push(path);
    }
    for pack in pack_names(&store.root).map_err(pack_store_error)? {
        for name in load_pack_index(&store.root, &pack)
            .map_err(pack_store_error)?
            .into_keys()
        {
            found
                .entry(name)
                .or_default()
                .push(format!("{STORE_DIR}/objects/pack/pack-{pack}.naplpack"));
        }
    }
    Ok(found)
}

fn unstaged_carriers(
    workspace: &Path,
    repository: Option<&Staged>,
    staged: &BTreeSet<String>,
) -> Result<Vec<String>> {
    let records = format!("{STORE_DIR}/");
    let objects = format!("{STORE_DIR}/objects/");
    if !staged
        .iter()
        .any(|path| path.starts_with(&records) && !path.starts_with(&objects))
    {
        return Ok(Vec::new());
    }
    let mut known = staged.clone();
    if let Some(repository) = repository {
        let Some(tracked) = repository.tracked() else {
            return Ok(Vec::new());
        };
        known.extend(tracked);
    }
    let store = disk::open(workspace);
    let mut wanted = proposals::recorded_objects(&store);
    if let Some(head) = store.head()? {
        wanted.extend(crate::maintenance::reachable_from_head(&store, &head)?);
    }
    let carried = carriers(&store)?;
    let mut missing: BTreeSet<String> = proposals::provenance_files(&store)
        .into_iter()
        .filter(|path| !known.contains(path))
        .collect();
    let objects = wanted
        .iter()
        .filter_map(|name| carried.get(name))
        .filter(|paths| !paths.iter().any(|path| known.contains(path)))
        .filter_map(|paths| paths.first().cloned());
    missing.extend(objects);
    Ok(missing.into_iter().collect())
}

fn staged_bytes(workspace: &Path, staged: &Staged, path: &str) -> Result<Option<Vec<u8>>> {
    let Some(blob) = staged.read(path).map_err(unreadable)? else {
        return Ok(None);
    };
    Ok(Some(match std::fs::read(workspace.join(path)) {
        Ok(working) if unix_lines(&working).eq(unix_lines(&blob)) => working,
        _ => blob,
    }))
}

fn unix_lines(bytes: &[u8]) -> impl Iterator<Item = u8> + '_ {
    bytes
        .iter()
        .enumerate()
        .filter(|(at, byte)| **byte != b'\r' || bytes.get(at + 1) != Some(&b'\n'))
        .map(|(_, byte)| *byte)
}

fn held_bytes(workspace: &Path, staged: Option<&Staged>, path: &str) -> Result<Option<Vec<u8>>> {
    if let Some(staged) = staged {
        return staged_bytes(workspace, staged, path);
    }
    let full = workspace.join(path);
    if !full.is_file() {
        return Ok(None);
    }
    std::fs::read(&full)
        .map(Some)
        .map_err(|err| disk::io(&full, &err))
}

type Policy = (Option<Vec<u8>>, Value);

fn gate_policy(
    workspace: &Path,
    staged: Option<&Staged>,
) -> Result<std::result::Result<Policy, (Value, i32)>> {
    let refused = |failure: super::policy::PolicyFailure| {
        (failure_json(&failure, "working-tree"), failure.exit_code)
    };
    let Some(staged) = staged else {
        let bytes = std::fs::read(workspace.join(POLICY_FILE)).ok();
        return Ok(load_policy_file(workspace)
            .map(|(effective, _)| (bytes, effective))
            .map_err(refused));
    };
    let bytes = if staged.readable() {
        staged_bytes(workspace, staged, POLICY_FILE)?
    } else {
        None
    };
    let parsed = bytes
        .as_deref()
        .map_or_else(|| Ok(default_policy()), parse_policy);
    Ok(parsed.map(|effective| (bytes, effective)).map_err(refused))
}

#[derive(Debug, Clone)]
struct Turn {
    first: String,
    turn: Option<String>,
    over: bool,
}

fn running_turn(records: &[crate::event_store::reader::Record], session: &str) -> Option<Turn> {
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
                        let turn = Turn {
                            first: found.id.clone(),
                            turn: event["turn"].as_str().map(str::to_string),
                            over: false,
                        };
                        if event["origin"] != HARNESS_ORIGIN {
                            typed = Some(turn.clone());
                        }
                        any = Some(turn);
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

fn older_prompts(
    workspace: &Path,
    waiting: Vec<PromptEvent>,
    sessions: &[String],
) -> std::io::Result<Vec<PromptEvent>> {
    if waiting.is_empty() || sessions.is_empty() {
        return Ok(waiting);
    }
    let mut records = links::history(workspace)?.records;
    records.sort_by(|left, right| left.id.cmp(&right.id));
    let running: BTreeMap<&str, Turn> = sessions
        .iter()
        .filter_map(|session| Some((session.as_str(), running_turn(&records, session)?)))
        .collect();
    Ok(waiting
        .into_iter()
        .filter(|event| {
            !running.get(event.session.as_str()).is_some_and(|turn| {
                event.id >= turn.first || (turn.turn.is_some() && event.turn == turn.turn)
            })
        })
        .collect())
}

fn prompt_refusal(workspace: &Path, effective: &Value, env: &HookEnv) -> Result<Option<Value>> {
    if effective["commitGate"].as_str() != Some("undispositioned") {
        return Ok(None);
    }
    if let Err(err) = usable::check(workspace) {
        return Ok(Some(refusal_body(
            STORE_UNUSABLE,
            "prompts-unrecorded",
            &format!(
                "napl cannot record prompts here, so the commit gate cannot tell what is open: {err}; make that directory writable, or set XDG_DATA_HOME to one that is"
            ),
            FINDINGS_EXIT,
        )));
    }
    let unread = |err: std::io::Error| {
        error(
            OutcomeCode::IoError,
            format!("the prompt event store is unreadable: {err}"),
        )
    };
    let waiting = links::undispositioned(workspace).map_err(unread)?;
    let older = older_prompts(workspace, waiting, &env.sessions).map_err(unread)?;
    Ok(undispositioned_refusal(effective, &older))
}

fn staged_specs(
    workspace: &Path,
    staged: Option<&Staged>,
    paths: &BTreeSet<String>,
) -> Result<Vec<Spec>> {
    if staged.is_some_and(|staged| !staged.readable())
        && paths.iter().any(|path| is_source_path(workspace, path))
    {
        return Err(error(
            OutcomeCode::IoError,
            "the git index cannot be read, so the staged spec cannot be checked; a split index is not supported: run git update-index --no-split-index",
        ));
    }
    paths
        .iter()
        .filter(|path| is_source_path(workspace, path))
        .map(|path| {
            let bytes = match staged {
                Some(staged) => staged.read(path).map_err(unreadable)?,
                None => std::fs::read(workspace.join(path)).ok(),
            };
            Ok(Spec {
                path: path.clone(),
                text: bytes.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
            })
        })
        .collect()
}

fn declared_modules(
    workspace: &Path,
    staged: Option<&Staged>,
    specs: &[Spec],
) -> Result<BTreeSet<String>> {
    if specs.iter().all(|spec| spec.text.is_some()) {
        return Ok(BTreeSet::new());
    }
    let tracked = staged.and_then(Staged::tracked).unwrap_or_default();
    let mut declared = BTreeSet::new();
    for path in tracked
        .iter()
        .filter(|path| is_source_path(workspace, path))
    {
        if let Some(bytes) = staged
            .map(|staged| staged.read(path))
            .transpose()
            .map_err(unreadable)?
            .flatten()
        {
            declared.extend(spec_gate::module_of(path, &String::from_utf8_lossy(&bytes)));
        }
    }
    Ok(declared)
}

fn staged_head(store: &Store, staged: Option<&Staged>) -> Result<Option<String>> {
    let Some(staged) = staged else {
        return store.head();
    };
    Ok(staged
        .read(&format!("{STORE_DIR}/HEAD"))
        .map_err(unreadable)?
        .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
        .filter(|head| !head.is_empty()))
}

fn spec_fix(finding: &Finding, working: &[Recorded]) -> String {
    let path = finding.path.as_deref().unwrap_or_default();
    let module = finding.module.as_deref().unwrap_or_default();
    if finding.deleted {
        return format!(
            "the store still records module {module:?} and {path} is removed; run napl remove {module}, or restore the file"
        );
    }
    if finding
        .text
        .as_deref()
        .is_some_and(|text| spec_gate::records(working, path, text))
    {
        return format!(
            "{path} holds what napl records in .napl/store, but that record is not staged; run git add .napl, then commit again"
        );
    }
    format!(
        "{path} differs from the prompt napl records for module {module:?} and no proposal holds this text; have the agent call napl_propose with module \"{module}\" and fromWorkingTree: true, or restore the file"
    )
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let text = text.trim().as_bytes();
    if !matches!(text.len(), 40 | 64) {
        return None;
    }
    text.chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}

fn head_commit(workspace: &Path) -> Option<Vec<u8>> {
    let held = std::fs::read_to_string(git_dir(workspace)?.join("HEAD")).ok()?;
    let Some(name) = held.trim().strip_prefix("ref: ") else {
        return unhex(&held);
    };
    let common = common_git_dir(workspace)?;
    if let Ok(loose) = std::fs::read_to_string(common.join(name)) {
        return unhex(&loose);
    }
    std::fs::read_to_string(common.join("packed-refs"))
        .ok()?
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find(|(_, held)| *held == name)
        .and_then(|(id, _)| unhex(id))
}

fn held_commits(workspace: &Path, git: &Staged, committed: bool) -> Vec<Vec<u8>> {
    let Some(head) = head_commit(workspace) else {
        return Vec::new();
    };
    if committed {
        let commit = git
            .object(&head, 0)
            .map(|(_, held)| held)
            .unwrap_or_default();
        return String::from_utf8_lossy(&commit)
            .lines()
            .take_while(|line| !line.is_empty())
            .filter_map(|line| line.strip_prefix("parent "))
            .filter_map(unhex)
            .collect();
    }
    let merging = git_dir(workspace)
        .and_then(|own| std::fs::read_to_string(own.join("MERGE_HEAD")).ok())
        .unwrap_or_default();
    std::iter::once(head)
        .chain(merging.lines().filter_map(unhex))
        .collect()
}

fn entry_in(tree: &[u8], wanted: &str, width: usize) -> Option<Vec<u8>> {
    let mut rest = tree;
    while !rest.is_empty() {
        let space = rest.iter().position(|byte| *byte == b' ')?;
        let end = rest.iter().position(|byte| *byte == 0)?;
        let id = rest.get(end + 1..end + 1 + width)?;
        if rest.get(space + 1..end)? == wanted.as_bytes() {
            return Some(id.to_vec());
        }
        rest = &rest[end + 1 + width..];
    }
    None
}

fn committed_file(git: &Staged, commit: &[u8], path: &str) -> Option<Vec<u8>> {
    let read = |id: &[u8]| git.object(id, 0).ok().map(|(_, held)| held);
    let held = read(commit)?;
    let tree = held.strip_prefix(b"tree ")?.get(..2 * commit.len())?;
    let mut id = unhex(std::str::from_utf8(tree).ok()?)?;
    for name in path.split('/') {
        id = entry_in(&read(&id)?, name, commit.len())?;
    }
    read(&id)
}

type Lines = BTreeMap<String, usize>;

fn held_lines(git: Option<&Staged>, commits: &[Vec<u8>], below: &str) -> Lines {
    let mut held = Lines::new();
    let Some(git) = git else {
        return held;
    };
    for commit in commits {
        let Some(bytes) = committed_file(git, commit, below) else {
            continue;
        };
        let mut counted = Lines::new();
        for line in unix_text(&bytes).lines() {
            *counted.entry(line.to_string()).or_default() += 1;
        }
        for (line, count) in counted {
            let most = held.entry(line).or_default();
            *most = (*most).max(count);
        }
    }
    held
}

fn taken(lines: &mut Lines, line: &str) -> bool {
    match lines.get_mut(line) {
        Some(count) if *count > 0 => {
            *count -= 1;
            true
        }
        _ => false,
    }
}

fn added_lines(text: &str, own: &mut Lines, moved: &mut Lines) -> BTreeSet<usize> {
    text.lines()
        .zip(1..)
        .filter(|(line, _)| !taken(own, line) && !taken(moved, line))
        .map(|(_, at)| at)
        .collect()
}

#[derive(Default)]
struct Secrets {
    refusal: Option<Value>,
    warnings: Vec<Value>,
}

struct Prompt {
    path: String,
    text: String,
    hits: Vec<SpecHit>,
}

fn secret_refusal(findings: Vec<Value>) -> Value {
    let places: Vec<String> = findings
        .iter()
        .filter(|finding| finding["level"] == "fail")
        .take(NAMED)
        .map(|finding| {
            format!(
                "{} line {} ({})",
                text_of(finding, "path"),
                finding["line"],
                text_of(finding, "rule")
            )
        })
        .collect();
    let mut body = refusal_body(
        SECRET_IN_SPEC,
        "secret-in-added-line",
        &format!(
            "this commit adds lines to a prompt that the redaction rules take for a secret, a private key or a denied word: {}; remove it, then git add the file and commit again; a denied word can instead be allowed by taking it off deny in .napl/redact.json; a match of the secret or private-key rules that is not a secret, and only then, is allowed by adding the finding's allow entry, also printed on standard error, to the allowInSpec list of .napl/redact.json and running git add on that file",
            places.join(", ")
        ),
        FINDINGS_EXIT,
    );
    body["findings"] = Value::Array(findings);
    body
}

fn staged_allowances(staged: &Staged) -> Result<Vec<SpecAllowance>> {
    Ok(staged
        .read(REDACT_FILE)
        .map_err(unreadable)?
        .and_then(|bytes| parse_config(&String::from_utf8_lossy(&bytes)).ok())
        .map(|config| config.allow_in_spec)
        .unwrap_or_default())
}

fn allow_lines(body: &Value) -> Vec<String> {
    let entries: BTreeSet<String> = body["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|finding| finding.get("allow"))
        .map(Value::to_string)
        .collect();
    entries
        .into_iter()
        .map(|entry| {
            format!("napl precommit: only if this is not a secret, add to allowInSpec in {REDACT_FILE}: {entry}")
        })
        .collect()
}

fn secret_gate(
    workspace: &Path,
    staged: Option<&Staged>,
    paths: &BTreeSet<String>,
    committed: bool,
) -> Result<Secrets> {
    let specs = staged_specs(workspace, staged, paths)?;
    let present: Vec<(&String, String)> = specs
        .iter()
        .filter_map(|spec| Some((&spec.path, unix_text(spec.text.as_ref()?.as_bytes()))))
        .collect();
    if present.is_empty() {
        return Ok(Secrets::default());
    }
    let (mut config, unread) = spec_config(workspace);
    if unread {
        let mut body = refusal_body(
            CONFIG_UNREAD,
            "deny-list-unread",
            ".napl/redact.json does not read, so the deny list cannot be applied to the prompt text this commit holds: fix the file, then commit again",
            FINDINGS_EXIT,
        );
        body["findings"] = json!([unread_finding()]);
        return Ok(Secrets {
            refusal: Some(body),
            warnings: Vec::new(),
        });
    }
    if let Some(staged) = staged {
        config.allow_in_spec = staged_allowances(staged)?;
    }
    let prompts: Vec<Prompt> = present
        .into_iter()
        .map(|(path, text)| Prompt {
            path: path.clone(),
            hits: unallowed_hits(path, &text, &config),
            text,
        })
        .filter(|prompt| !prompt.hits.is_empty())
        .collect();
    if prompts.is_empty() {
        return Ok(Secrets::default());
    }
    let commits = staged.map_or_else(Vec::new, |git| held_commits(workspace, git, committed));
    let prefix = repository_prefix(workspace);
    let held = |path: &str| held_lines(staged, &commits, &format!("{prefix}{path}"));
    let mut moved = Lines::new();
    for gone in specs.iter().filter(|spec| spec.text.is_none()) {
        for (line, count) in held(&gone.path) {
            *moved.entry(line).or_default() += count;
        }
    }
    let (mut fails, mut warnings) = (Vec::new(), Vec::new());
    for prompt in &prompts {
        let mut own = held(&prompt.path);
        let added = added_lines(&prompt.text, &mut own, &mut moved);
        for hit in &prompt.hits {
            if added.range(hit.line..=hit.last_line).next().is_some() {
                let mut failed = spec_finding(&prompt.path, hit, "fail");
                if let Some(entry) = allowance(&prompt.path, hit) {
                    failed["allow"] = entry;
                }
                fails.push(failed);
            } else {
                let mut warning = spec_finding(&prompt.path, hit, "warn");
                warning["detail"] = json!(
                    "git already holds this line: remove it from the spec, and rotate it if it is a secret"
                );
                warnings.push(warning);
            }
        }
    }
    if fails.is_empty() {
        return Ok(Secrets {
            refusal: None,
            warnings,
        });
    }
    fails.extend(warnings);
    Ok(Secrets {
        refusal: Some(secret_refusal(fails)),
        warnings: Vec::new(),
    })
}

type SpecGate = (Option<Value>, Vec<Value>);

fn spec_gate_on(
    workspace: &Path,
    staged: Option<&Staged>,
    effective: &Value,
    paths: &BTreeSet<String>,
) -> Result<SpecGate> {
    let specs = staged_specs(workspace, staged, paths)?;
    if specs.is_empty() {
        return Ok((None, Vec::new()));
    }
    let store = disk::open(workspace);
    let recorded = spec_gate::recorded_in(&store, staged_head(&store, staged)?.as_deref())?;
    let declared = declared_modules(workspace, staged, &specs)?;
    let judge = Judge {
        effective: effective.clone(),
        auto: false,
    };
    let judged = spec_gate::judge(&recorded, &specs, &declared, Scope::Staged, || {
        proposals::load_judged(workspace, &judge, None)
    })?;
    let new = judged
        .new
        .iter()
        .map(|finding| spec_gate::finding_json(finding, spec_gate::NEW, "warn", None))
        .collect();
    if judged.unexplained.is_empty() {
        return Ok((None, new));
    }
    let working = spec_gate::recorded_in(&store, store.head()?.as_deref())?;
    let fixes: Vec<String> = judged
        .unexplained
        .iter()
        .take(NAMED)
        .map(|finding| spec_fix(finding, &working))
        .collect();
    let mut body = refusal_body(
        spec_gate::UNEXPLAINED,
        "proposal-or-landing-absent",
        &fixes.join("; "),
        FINDINGS_EXIT,
    );
    body["modules"] = judged
        .unexplained
        .iter()
        .zip(&fixes)
        .map(|(finding, fix)| {
            spec_gate::finding_json(finding, spec_gate::UNEXPLAINED, "fail", Some(fix))
        })
        .collect();
    Ok((Some(body), new))
}

struct Held<'a> {
    workspace: &'a Path,
    staged: Option<&'a Staged>,
    tracked: Option<BTreeSet<String>>,
}

type Source = (SourceModule, String);

fn held_sources(held: &Held) -> Result<(Vec<Source>, Vec<String>)> {
    let paths = match &held.tracked {
        Some(tracked) => tracked
            .iter()
            .filter(|path| is_source_path(held.workspace, path))
            .cloned()
            .collect(),
        None => source_paths(held.workspace)?,
    };
    let (mut sources, mut unread) = (Vec::new(), Vec::new());
    for path in paths {
        let Some(bytes) = held_bytes(held.workspace, held.staged, &path)? else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        match parse_source(&path, &text) {
            Ok(source) => sources.push((source, text)),
            Err(err) => {
                let (config, _) = spec_config(held.workspace);
                let hits = spec_hits(&unix_text(&bytes), &config);
                unread.push(veiled(err.detail, &hits));
            }
        }
    }
    sources.sort_by(|left, right| left.0.module.cmp(&right.0.module));
    Ok((sources, unread))
}

fn held_files(held: &Held, covers: &[String]) -> Result<BTreeMap<String, Vec<u8>>> {
    let Some(tracked) = &held.tracked else {
        return covered_files(held.workspace, covers);
    };
    let mut files = BTreeMap::new();
    for path in tracked
        .iter()
        .filter(|path| covers_path(held.workspace, covers, path))
    {
        let bytes = held_bytes(held.workspace, held.staged, path)?;
        if let Some(bytes) = bytes.filter(|bytes| !bytes.contains(&0)) {
            files.insert(path.clone(), bytes);
        }
    }
    Ok(files)
}

fn counted_proposals(held: &Held, effective: &Value) -> Result<(Vec<Proposal>, BTreeSet<String>)> {
    let judge = Judge {
        effective: effective.clone(),
        auto: false,
    };
    let mut open: Vec<Proposal> = proposals::load_judged(held.workspace, &judge, None)?
        .into_iter()
        .filter(Proposal::is_open)
        .collect();
    let committed: BTreeSet<String> = open
        .iter()
        .filter(|proposal| {
            let record = format!("{STORE_DIR}/{REF_DIR}/{}", proposal.id);
            proposal.shared
                && held
                    .tracked
                    .as_ref()
                    .is_none_or(|tracked| tracked.contains(&record))
        })
        .map(|proposal| proposal.id.clone())
        .collect();
    open.sort_by_key(|proposal| !committed.contains(&proposal.id));
    Ok((open, committed))
}

#[derive(Default)]
struct Compared {
    unexplained: Vec<Value>,
    unshared: BTreeMap<String, Value>,
    unchecked: Vec<String>,
}

fn unshared_finding(proposal: &Proposal) -> Value {
    let id = &proposal.id;
    let detail = if proposal.shared {
        format!("{id} claims staged lines and its record is not staged, so the pull request check cannot see it; before committing, run git add {STORE_DIR}")
    } else {
        format!("{id} claims staged lines and only this machine holds it, so the pull request check cannot see it; before committing, run napl proposal share {id}, then git add {STORE_DIR}")
    };
    json!({"code": UNSHARED, "level": "warn", "id": id, "module": proposal.module, "detail": detail})
}

fn unexplained_finding(change: &Change) -> Value {
    let mut finding = json!({
        "code": CODE_UNEXPLAINED,
        "level": "warn",
        "module": change.module,
        "path": change.path,
        "lines": change.lines,
    });
    if change.deleted > 0 {
        finding["deleted"] = json!(change.deleted);
    }
    finding
}

fn compare_staged(
    held: &Held,
    effective: &Value,
    touched: &[&Source],
    changed: &BTreeSet<String>,
) -> Result<Compared> {
    let mut compared = Compared::default();
    if touched.is_empty() {
        return Ok(compared);
    }
    let store = disk::open(held.workspace);
    let head = staged_head(&store, held.staged)?;
    let (open, committed) = counted_proposals(held, effective)?;
    let basis = Basis::new(&store, head.as_deref(), &open)?;
    for (source, text) in touched {
        let changes = held_files(held, &source.covers).and_then(|files| {
            let module = Module {
                source: source.clone(),
                text: text.clone(),
                files,
            };
            reconcile::module_changes(&basis, &module)
        });
        let changes = match changes {
            Ok(changes) => changes.unwrap_or_default(),
            Err(err) => {
                compared
                    .unchecked
                    .push(format!("module {}: {}", source.module, err.detail));
                continue;
            }
        };
        for change in changes
            .iter()
            .filter(|change| changed.contains(&change.path))
        {
            match &change.proposal {
                None => compared.unexplained.push(unexplained_finding(change)),
                Some(id) if !committed.contains(id) => {
                    if let Some(proposal) = open.iter().find(|proposal| &proposal.id == id) {
                        compared
                            .unshared
                            .insert(id.clone(), unshared_finding(proposal));
                    }
                }
                Some(_) => {}
            }
        }
    }
    Ok(compared)
}

fn unchecked_finding(reason: String) -> Value {
    json!({"code": UNCHECKED, "level": "warn", "reason": reason})
}

fn compared_findings(
    held: &Held,
    effective: &Value,
    changed: &BTreeSet<String>,
) -> Result<Vec<Value>> {
    let (sources, unread) = held_sources(held)?;
    let touched: Vec<&Source> = sources
        .iter()
        .filter(|(source, _)| {
            source.kind == ModuleKind::Anchored
                && changed
                    .iter()
                    .any(|path| covers_path(held.workspace, &source.covers, path))
        })
        .collect();
    let mut compared =
        compare_staged(held, effective, &touched, changed).unwrap_or_else(|err| Compared {
            unchecked: vec![err.detail],
            ..Compared::default()
        });
    let mut findings = std::mem::take(&mut compared.unexplained);
    if unread.is_empty() {
        let declared: Vec<SourceModule> =
            sources.iter().map(|(source, _)| source.clone()).collect();
        let outside = outside_covers(held.workspace, &declared, changed, |path| {
            held_bytes(held.workspace, held.staged, path)
        });
        match outside {
            Ok(paths) => findings.extend(
                paths
                    .iter()
                    .map(|path| json!({"code": CODE_OUTSIDE, "level": "warn", "path": path})),
            ),
            Err(err) => compared.unchecked.push(err.detail),
        }
    }
    findings.extend(compared.unshared.into_values());
    findings.extend(
        unread
            .into_iter()
            .chain(compared.unchecked)
            .map(unchecked_finding),
    );
    Ok(findings)
}

fn code_findings(
    workspace: &Path,
    staged: Option<&Staged>,
    effective: &Value,
    paths: &BTreeSet<String>,
) -> Vec<Value> {
    let records = format!("{STORE_DIR}/");
    let changed: BTreeSet<String> = paths
        .iter()
        .filter(|path| !path.starts_with(&records) && !is_source_path(workspace, path))
        .cloned()
        .collect();
    if changed.is_empty() {
        return Vec::new();
    }
    if staged.is_some_and(|staged| !staged.readable()) {
        return vec![unchecked_finding(
            "the git index cannot be read, so the staged code cannot be checked; a split index is not supported: run git update-index --no-split-index".to_string(),
        )];
    }
    let held = Held {
        workspace,
        staged,
        tracked: staged.and_then(Staged::tracked),
    };
    compared_findings(&held, effective, &changed)
        .unwrap_or_else(|err| vec![unchecked_finding(err.detail)])
}

fn span(finding: &Value) -> String {
    let line = |at: usize| finding["lines"][at].as_u64().unwrap_or_default();
    let (first, last) = (line(0), line(1));
    match finding["deleted"].as_u64() {
        Some(removed) => format!("{first} ({removed} removed)"),
        None if first == last => first.to_string(),
        None => format!("{first} to {last}"),
    }
}

fn numbered(spans: &[String]) -> String {
    let one = spans.len() == 1 && !spans[0].contains(" to ");
    let unit = if one { "line" } else { "lines" };
    format!("{unit} {}", spans.join(", "))
}

fn text_of<'a>(finding: &'a Value, member: &str) -> &'a str {
    finding[member].as_str().unwrap_or_default()
}

fn capped(name: &str, mut lines: Vec<String>) -> Vec<String> {
    let rest = lines.len().saturating_sub(SAID_PER_NAME);
    lines.truncate(SAID_PER_NAME);
    if rest > 0 {
        lines.push(format!("{name}: {rest} more, all of them in the JSON"));
    }
    lines
}

fn warning_lines(findings: &[Value]) -> Vec<String> {
    let mut secrets = Vec::new();
    let mut unexplained: BTreeMap<&str, (BTreeSet<&str>, Vec<String>)> = BTreeMap::new();
    let (mut outside, mut unshared, mut unchecked) = (Vec::new(), Vec::new(), Vec::new());
    for finding in findings {
        match finding["code"].as_str() {
            Some(CODE_UNEXPLAINED) => {
                let entry = unexplained.entry(text_of(finding, "path")).or_default();
                entry.0.insert(text_of(finding, "module"));
                entry.1.push(span(finding));
            }
            Some(CODE_OUTSIDE) => outside.push(format!(
                "{CODE_OUTSIDE}: {} is code no module covers; add it to the covers of a module",
                text_of(finding, "path")
            )),
            Some(UNSHARED) => {
                unshared.push(format!("{UNSHARED}: {}", text_of(finding, "detail")));
            }
            Some(UNCHECKED) => unchecked.push(format!(
                "{UNCHECKED}: the staged code was not checked: {}",
                text_of(finding, "reason")
            )),
            Some(SECRET_IN_SPEC) => secrets.push(format!(
                "{SECRET_IN_SPEC}: {} line {} ({}): {}",
                text_of(finding, "path"),
                finding["line"],
                text_of(finding, "rule"),
                text_of(finding, "detail")
            )),
            _ => {}
        }
    }
    let unexplained = unexplained
        .into_iter()
        .map(|(path, (modules, spans))| {
            format!(
                "{CODE_UNEXPLAINED}: {path} {} changed and no claim explains the change (module {}); have the agent call napl_propose",
                numbered(&spans),
                modules.into_iter().collect::<Vec<&str>>().join(", ")
            )
        })
        .collect();
    [
        (SECRET_IN_SPEC, secrets),
        (CODE_UNEXPLAINED, unexplained),
        (CODE_OUTSIDE, outside),
        (UNSHARED, unshared),
        (UNCHECKED, unchecked),
    ]
    .into_iter()
    .flat_map(|(name, lines)| capped(name, lines))
    .map(|line| plain(&format!("napl precommit: {line}")))
    .collect()
}

enum Outcome {
    Refused(Value, i32),
    Passed(Vec<Value>, Option<Staged>, Value),
}

fn first_refusal(
    workspace: &Path,
    paths: &BTreeSet<String>,
    env: &HookEnv,
    committed: bool,
) -> Result<Outcome> {
    let index = staged::open(workspace, env.index.as_deref()).map_err(unreadable)?;
    let staged = index.as_ref();
    let (policy, effective) = match gate_policy(workspace, staged)? {
        Ok(read) => read,
        Err((body, exit_code)) => return Ok(Outcome::Refused(body, exit_code)),
    };
    if paths.contains(POLICY_FILE) && undecided_bytes(workspace, policy.as_deref()).is_some() {
        return Ok(Outcome::Refused(
            refusal_body(
                "policy-changed-undecided",
                "policy-decision-absent",
                "the policy file changed or was deleted, and the approvals the policy it replaces asks for are not recorded; run napl review, then commit again",
                FINDINGS_EXIT,
            ),
            FINDINGS_EXIT,
        ));
    }
    let secrets = secret_gate(workspace, staged, paths, committed)?;
    if let Some(body) = secrets.refusal {
        return Ok(Outcome::Refused(body, FINDINGS_EXIT));
    }
    if let Some(body) = prompt_refusal(workspace, &effective, env)? {
        return Ok(Outcome::Refused(body, FINDINGS_EXIT));
    }
    let (unexplained, new) = spec_gate_on(workspace, staged, &effective, paths)?;
    if let Some(body) = unexplained {
        return Ok(Outcome::Refused(body, FINDINGS_EXIT));
    }
    let missing = unstaged_carriers(workspace, staged, paths)?;
    if missing.is_empty() {
        let mut new = new;
        new.splice(0..0, secrets.warnings);
        return Ok(Outcome::Passed(new, index, effective));
    }
    let mut body = refusal_body(
        "store-objects-unstaged",
        "closure-incomplete",
        &format!(
            "{} store file(s) hold objects this commit's napl state names and are neither staged nor tracked, so a clone could not read it; run git add {STORE_DIR}, then commit again",
            missing.len()
        ),
        FINDINGS_EXIT,
    );
    body["missing"] = missing.iter().take(NAMED).map(|path| json!(path)).collect();
    Ok(Outcome::Refused(body, FINDINGS_EXIT))
}

fn passed(paths: &BTreeSet<String>, new: Vec<Value>) -> CliResult {
    let mut body = json!({"v": 1, "outcome": "success", "checked": paths.len()});
    if !new.is_empty() {
        body["findings"] = Value::Array(new);
    }
    emit(&body, 0)
}

pub fn run_precommit(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let paths = piped_paths(&workspace)?;
    if let Err(err) = unattributed::signal(&workspace, &paths) {
        eprintln!("napl precommit: cannot record the unattributed-change gap: {err}");
    }
    Ok(
        match first_refusal(&workspace, &paths, &hook_env(cwd), false)? {
            Outcome::Refused(body, exit_code) => {
                for line in allow_lines(&body) {
                    eprintln!("{line}");
                }
                emit(&body, exit_code)
            }
            Outcome::Passed(mut findings, staged, effective) => {
                findings.extend(code_findings(
                    &workspace,
                    staged.as_ref(),
                    &effective,
                    &paths,
                ));
                for line in warning_lines(&findings) {
                    eprintln!("{line}");
                }
                passed(&paths, findings)
            }
        },
    )
}

pub fn run_postcommit(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let paths = piped_paths(&workspace)?;
    let refused = match first_refusal(&workspace, &paths, &hook_env(cwd), true)? {
        Outcome::Refused(body, _) => body,
        Outcome::Passed(new, ..) => return Ok(passed(&paths, new)),
    };
    let gate = refused["outcome"].as_str().unwrap_or_default();
    if let Err(err) = links::record_gap(&workspace, GAP, gate) {
        if gate != STORE_UNUSABLE {
            return Err(error(
                OutcomeCode::IoError,
                format!("the capture gap is not writable: {err}"),
            ));
        }
    }
    Ok(emit(
        &json!({"v": 1, "outcome": GAP, "gate": gate, "detail": refused["detail"], "checked": paths.len()}),
        0,
    ))
}
