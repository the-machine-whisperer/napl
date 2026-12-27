use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use napl_store::store_io::{load_pack_index, loose_object_names, pack_names};
use serde_json::{json, Value};

use super::decisions::{undecided_bytes, Judge};
use super::policy::{default_policy, failure_json, load_policy_file, parse_policy, POLICY_FILE};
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
use crate::maintenance::pack_store_error;
use crate::proposals;
use crate::store_view::ObjectSource as _;
use crate::workspace::is_source_path;

const NAMED: usize = 20;
const GAP: &str = "gate-bypassed";
const STORE_UNUSABLE: &str = "store-unusable";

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
    let lines = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace("\r\n", "\n");
    Ok(Some(match std::fs::read(workspace.join(path)) {
        Ok(working) if lines(&working) == lines(&blob) => working,
        _ => blob,
    }))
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

enum Outcome {
    Refused(Value, i32),
    Passed(Vec<Value>),
}

fn first_refusal(workspace: &Path, paths: &BTreeSet<String>, env: &HookEnv) -> Result<Outcome> {
    let staged = staged::open(workspace, env.index.as_deref()).map_err(unreadable)?;
    let staged = staged.as_ref();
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
    if let Some(body) = prompt_refusal(workspace, &effective, env)? {
        return Ok(Outcome::Refused(body, FINDINGS_EXIT));
    }
    let (unexplained, new) = spec_gate_on(workspace, staged, &effective, paths)?;
    if let Some(body) = unexplained {
        return Ok(Outcome::Refused(body, FINDINGS_EXIT));
    }
    let missing = unstaged_carriers(workspace, staged, paths)?;
    if missing.is_empty() {
        return Ok(Outcome::Passed(new));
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
    Ok(match first_refusal(&workspace, &paths, &hook_env(cwd))? {
        Outcome::Refused(body, exit_code) => emit(&body, exit_code),
        Outcome::Passed(new) => passed(&paths, new),
    })
}

pub fn run_postcommit(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let paths = piped_paths(&workspace)?;
    let refused = match first_refusal(&workspace, &paths, &hook_env(cwd))? {
        Outcome::Refused(body, _) => body,
        Outcome::Passed(new) => return Ok(passed(&paths, new)),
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
