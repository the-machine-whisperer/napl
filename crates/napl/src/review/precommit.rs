use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::Path;

use napl_store::store_io::{load_pack_index, loose_object_names, pack_names};
use serde_json::{json, Value};

use super::decisions::undecided_policy;
use super::index::tracked_paths;
use super::policy::{failure_json, load_policy_file, POLICY_FILE};
use super::unattributed;
use super::{emit, refusal_body, FINDINGS_EXIT};
use crate::cli::{resolve_workspace, CliResult};
use crate::disk::{self, Store, STORE_DIR};
use crate::error::{error, OutcomeCode, Result};
use crate::event_store::links::{self, PromptEvent};
use crate::maintenance::pack_store_error;
use crate::proposals;
use crate::store_view::ObjectSource as _;

const NAMED: usize = 20;
const GAP: &str = "gate-bypassed";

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

fn repository_prefix(workspace: &Path) -> String {
    let real = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    crate::git::enclosing_repository(&real)
        .and_then(|repository| {
            let below = real.strip_prefix(&repository).ok()?.to_str()?.to_string();
            (!below.is_empty()).then(|| format!("{below}/"))
        })
        .unwrap_or_default()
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

fn unstaged_carriers(workspace: &Path, staged: &BTreeSet<String>) -> Result<Vec<String>> {
    let records = format!("{STORE_DIR}/");
    let objects = format!("{STORE_DIR}/objects/");
    if !staged
        .iter()
        .any(|path| path.starts_with(&records) && !path.starts_with(&objects))
    {
        return Ok(Vec::new());
    }
    let mut known = staged.clone();
    if crate::git::enclosing_repository(workspace).is_some() {
        let Some(tracked) = tracked_paths(workspace) else {
            return Ok(Vec::new());
        };
        let prefix = repository_prefix(workspace);
        known.extend(
            tracked
                .into_iter()
                .filter_map(|path| path.strip_prefix(prefix.as_str()).map(str::to_string)),
        );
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

fn first_refusal(workspace: &Path, paths: &BTreeSet<String>) -> Result<Option<(Value, i32)>> {
    let policy_changes = paths.contains(POLICY_FILE);
    let effective = match load_policy_file(workspace) {
        Ok((effective, _)) => effective,
        Err(failure) => {
            return Ok(Some((
                failure_json(&failure, "working-tree"),
                failure.exit_code,
            )))
        }
    };
    if policy_changes && undecided_policy(workspace).is_some() {
        return Ok(Some((
            refusal_body(
                "policy-changed-undecided",
                "policy-decision-absent",
                "the policy file changed or was deleted, and the approvals the policy it replaces asks for are not recorded; run napl review, then commit again",
                FINDINGS_EXIT,
            ),
            FINDINGS_EXIT,
        )));
    }
    let waiting = links::undispositioned(workspace).map_err(|err| {
        error(
            OutcomeCode::IoError,
            format!("the prompt event store is unreadable: {err}"),
        )
    })?;
    if let Some(body) = undispositioned_refusal(&effective, &waiting) {
        return Ok(Some((body, FINDINGS_EXIT)));
    }
    let missing = unstaged_carriers(workspace, paths)?;
    if missing.is_empty() {
        return Ok(None);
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
    Ok(Some((body, FINDINGS_EXIT)))
}

pub fn run_precommit(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let paths = piped_paths(&workspace)?;
    if let Err(err) = unattributed::signal(&workspace, &paths) {
        eprintln!("napl precommit: cannot record the unattributed-change gap: {err}");
    }
    Ok(match first_refusal(&workspace, &paths)? {
        Some((body, exit_code)) => emit(&body, exit_code),
        None => emit(
            &json!({"v": 1, "outcome": "success", "checked": paths.len()}),
            0,
        ),
    })
}

pub fn run_postcommit(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let paths = piped_paths(&workspace)?;
    let Some((refused, _)) = first_refusal(&workspace, &paths)? else {
        return Ok(emit(
            &json!({"v": 1, "outcome": "success", "checked": paths.len()}),
            0,
        ));
    };
    let gate = refused["outcome"].as_str().unwrap_or_default();
    links::record_gap(&workspace, GAP, gate).map_err(|err| {
        error(
            OutcomeCode::IoError,
            format!("the capture gap is not writable: {err}"),
        )
    })?;
    Ok(emit(
        &json!({"v": 1, "outcome": GAP, "gate": gate, "detail": refused["detail"], "checked": paths.len()}),
        0,
    ))
}
