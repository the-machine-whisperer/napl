use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{json, Value};

use crate::authoring::draft_receipt;
use crate::commit::{commit_judged, recover, AttributionMode, CommitReport};
use crate::compile::{base_output_files, head_states};
use crate::disk::{self, Store};
use crate::error::{error, error_payload, error_with, CompilerError, OutcomeCode, Result};
use crate::paths::join_root;
use crate::porcelain::committed_state;
use crate::store_view::{get_blob, ObjectSource};
use crate::target::{
    builtin_target, lines_naming, placement_root, projection_owned_paths, TargetDef,
};
use crate::transaction::{
    held_by_others, owner_label, taken_json, taken_paths, target_flag, HandOver, Taken,
};
use crate::workspace::{discover_sources, write_file};

/// Relocate a module's installed files to a new placement through the guarded
/// commit path, re-verifying at the destination. Nothing installs unless the
/// commit succeeds, and no edit or file on disk is lost to it. The answer names
/// the lines of the old crate's entry file that still point at the module, and
/// none of them is edited.
pub fn relocate_module(
    workspace: &Path,
    target_name: &str,
    module: &str,
    dest: &str,
) -> CommitReport {
    match prepare(workspace, target_name, module, dest) {
        Ok(plan) => {
            let mut report = commit_judged(
                workspace,
                &plan.receipt_path,
                &plan.staging,
                plan.attribution_path.as_deref(),
                if plan.no_verify {
                    AttributionMode::Escape
                } else {
                    AttributionMode::Prove
                },
                None,
                &HandOver::default(),
                Some(&|store, states| judge_disk(workspace, store, states, &plan.judged)),
            );
            if report.outcome == OutcomeCode::Success {
                let left = left_references(workspace, &plan.old_root, &plan.judged);
                if !left.is_empty() {
                    report.payload["leftReferences"] = json!(left);
                }
            }
            report
        }
        Err(err) => CommitReport {
            outcome: err.code,
            payload: error_payload(&err, false, false),
        },
    }
}

/// The staged relocation ready for the guarded commit, including the attribution
/// carried forward with its path prefixes recomputed against the destination.
struct RelocationPlan {
    staging: std::path::PathBuf,
    receipt_path: std::path::PathBuf,
    attribution_path: Option<std::path::PathBuf>,
    no_verify: bool,
    old_root: String,
    judged: Judged,
}

/// What a move asks of the disk, before anything is written and again inside the
/// lock.
struct Judged {
    target: String,
    module: String,
    dest: String,
    moves: Vec<Move>,
}

/// One committed file of a moving module: where it stands, where it goes, and
/// the bytes it was committed with.
struct Move {
    from: String,
    to: String,
    bytes: Vec<u8>,
}

fn prepare(
    workspace: &Path,
    target_name: &str,
    module: &str,
    dest: &str,
) -> Result<RelocationPlan> {
    let target = builtin_target(target_name)?;
    let sources = discover_sources(workspace)?;
    let source = sources
        .iter()
        .find(|source| source.module == module)
        .ok_or_else(|| {
            error(
                OutcomeCode::MappingIntegrity,
                format!("module {module:?} has no prompt file in the workspace"),
            )
        })?;
    let canonical = placement_root(source);
    if dest != canonical {
        return Err(error(
            OutcomeCode::InvalidCandidate,
            format!(
                "destination {dest:?} does not match {module:?}'s prompt directory {canonical:?}; move the prompt into the destination crate first"
            ),
        ));
    }

    let store = disk::open(workspace);
    recover(&store)?;
    let state = committed_state(&store, target_name, module)?.ok_or_else(|| {
        error(
            OutcomeCode::MappingIntegrity,
            format!("module {module:?} has no committed output to relocate"),
        )
    })?;
    let blobs = base_output_files(&store, &state)?;
    if blobs.is_empty() {
        return Err(error(
            OutcomeCode::MappingIntegrity,
            format!("module {module:?} has no committed output to relocate"),
        ));
    }
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (path, blob) in &blobs {
        files.insert(path.clone(), get_blob(&store, blob)?);
    }

    let old_root = derive_old_root(&files, &target)?;
    let relocated = relocate_files(&files, &old_root, dest)?;
    let states = head_states(&store, store.head()?.as_deref())?;
    let own = (target.name.clone(), module.to_string());
    let taken = taken_paths(&store, &states, &own, relocated.keys())?;
    if !taken.is_empty() {
        return Err(destination_held(&own, dest, &taken));
    }
    let judged = Judged {
        target: target.name.clone(),
        module: module.to_string(),
        dest: dest.to_string(),
        moves: files
            .into_iter()
            .zip(relocated.keys())
            .map(|((from, bytes), to)| Move {
                from,
                to: to.clone(),
                bytes,
            })
            .collect(),
    };
    judge_disk(workspace, &store, &states, &judged)?;

    let scratch = crate::paths::encode_name(module);
    let staging = store.root.join("tmp").join(format!("mv-{scratch}"));
    if staging.exists() {
        std::fs::remove_dir_all(&staging).map_err(|e| disk::io(&staging, &e))?;
    }
    for (path, bytes) in &relocated {
        write_file(&staging.join(path), bytes)?;
    }

    let receipt = draft_receipt(workspace, target_name, module, &staging, None)?;
    let receipt_path = store.root.join("tmp").join(format!("mv-{scratch}.json"));
    write_file(&receipt_path, &crate::canon::canonical_bytes(&receipt))?;

    let (attribution_path, no_verify) =
        match crate::porcelain::committed_attribution_yaml(&store, target_name, module)? {
            Some(bytes) => {
                let text = String::from_utf8(bytes).map_err(|_| {
                    error(
                        OutcomeCode::MappingIntegrity,
                        "committed attribution is not valid UTF-8",
                    )
                })?;
                let mut record = crate::attribution::parse(&text).ok_or_else(|| {
                    error(
                        OutcomeCode::MappingIntegrity,
                        "committed attribution is not a parseable record",
                    )
                })?;
                crate::attribution::remap_prefix(&mut record, &old_root, dest);
                let path = store.root.join("tmp").join(format!("mv-{scratch}.yaml"));
                write_file(&path, &crate::attribution::to_yaml(&record))?;
                (Some(path), false)
            }
            None => (None, true),
        };

    Ok(RelocationPlan {
        staging,
        receipt_path,
        attribution_path,
        no_verify,
        old_root,
        judged,
    })
}

/// The lines of the old crate's entry file that still name what the move took
/// out of it: each module path whose source is gone, and each file.
fn left_references(workspace: &Path, old_root: &str, judged: &Judged) -> Vec<Value> {
    let Ok(target) = builtin_target(&judged.target) else {
        return Vec::new();
    };
    let Some(entry) = projection_owned_paths(&target, old_root).into_iter().next() else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(workspace.join(&entry)) else {
        return Vec::new();
    };
    let source_dir = join_root(old_root, &target.source_dir);
    let extension = format!(".{}", target.source_extension);
    let there = |path: &str| workspace.join(&source_dir).join(path).is_file();
    let mut modules: BTreeSet<String> = BTreeSet::new();
    let mut files: BTreeSet<String> = BTreeSet::new();
    for gone in &judged.moves {
        let Some(file) = gone.from.strip_prefix(&format!("{source_dir}/")) else {
            continue;
        };
        let Some(stem) = file.strip_suffix(&extension) else {
            continue;
        };
        if matches!(stem, "lib" | "main") || there(file) {
            continue;
        }
        files.insert(file.to_string());
        let stem = stem.strip_suffix("/mod").unwrap_or(stem);
        let parts: Vec<&str> = stem.split('/').collect();
        for taken in 1..=parts.len() {
            let path = parts[..taken].join("/");
            if !there(&format!("{path}{extension}")) && !there(&format!("{path}/mod{extension}")) {
                modules.insert(parts[..taken].join("::"));
            }
        }
    }
    lines_naming(&text, &modules, &files)
        .into_iter()
        .map(|(line, text)| json!({ "line": line, "path": entry, "text": text }))
        .collect()
}

/// Refuse a move that would discard an edit or write over a file.
///
/// An old file another module holds stays where it is, so what was done to it is
/// not the move's to lose. A file that stands at its destination with the
/// committed bytes, the old one gone, was moved by hand.
fn judge_disk(
    workspace: &Path,
    store: &Store,
    states: &BTreeMap<(String, String), String>,
    judged: &Judged,
) -> Result<()> {
    let own = (judged.target.clone(), judged.module.clone());
    let held = held_by_others(store, states, &own)?;
    let holds = |path: &str, bytes: &[u8]| {
        std::fs::read(workspace.join(path)).is_ok_and(|found| found == bytes)
    };
    let absent = |path: &str| {
        std::fs::symlink_metadata(workspace.join(path))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    };
    let mut edited: Vec<&str> = Vec::new();
    let mut standing: Vec<&str> = Vec::new();
    for Move { from, to, bytes } in &judged.moves {
        let arrived = holds(to, bytes);
        if !held.contains_key(from) && !holds(from, bytes) && !(arrived && absent(from)) {
            edited.push(from);
        }
        if !arrived && !absent(to) {
            standing.push(to);
        }
    }
    let Judged {
        target,
        module,
        dest,
        ..
    } = judged;
    let flag = target_flag(target);
    let refusal = |code: OutcomeCode, paths: &[&str], detail: String| {
        error_with(
            code,
            detail,
            json!({ "module": module, "paths": paths, "target": target }),
        )
    };
    if !edited.is_empty() {
        return Err(refusal(
            OutcomeCode::BaseOutputChanged,
            &edited,
            format!(
                "module {module:?} has drifted from its committed state at {}, and a move never discards an edit. Nothing moved. To keep what is on disk, put the prompt and those files back where they were, record them with `napl add --module {module}{flag}` and `napl commit`, then move the prompt again and run `napl mv {module} {dest}{flag}`. To drop the edit, run `napl restore {target} --apply`, which writes back every drifted committed file of the target",
                edited.join(", ")
            ),
        ));
    }
    if !standing.is_empty() {
        return Err(refusal(
            OutcomeCode::InvalidCandidate,
            &standing,
            format!(
                "module {module:?} may not move to {dest:?}, where it would write over {}, which does not hold the bytes the move writes there. Nothing moved. Move each named file out of the way, then run `napl mv {module} {dest}{flag}` again",
                standing.join(", ")
            ),
        ));
    }
    Ok(())
}

/// The refusal for a destination where another module holds a file this one
/// would write. The way on keeps that file under another name, because a move
/// writes its own bytes at the old one.
fn destination_held(own: &(String, String), dest: &str, taken: &[Taken]) -> CompilerError {
    let (target, module) = own;
    let listed: Vec<String> = taken
        .iter()
        .map(|one| {
            let owners: Vec<String> = one
                .owners
                .iter()
                .map(|owner| owner_label(owner, target))
                .collect();
            format!("{:?} is held by {}", one.path, owners.join(" and "))
        })
        .collect();
    let renames: Vec<String> = taken
        .iter()
        .flat_map(|one| {
            one.owners.iter().map(|(owner_target, owner)| {
                format!(
                    "move {path} to a new name, run `napl add {path} <new name> --module {owner}{}` and `napl commit`",
                    target_flag(owner_target),
                    path = one.path,
                )
            })
        })
        .collect();
    error_with(
        OutcomeCode::InvalidCandidate,
        format!(
            "module {module:?} may not move to {dest:?}, where it would write a file another recorded module holds, since a file has one owner: {}. Nothing moved. To keep those bytes, {}, then run `napl mv {module} {dest}{}` again. Where `add` lists claims on the old name, answer them with --attribution, or pass --no-verify, which records that module with no claims",
            listed.join("; "),
            renames.join(", then "),
            target_flag(target),
        ),
        taken_json(own, taken),
    )
}

/// The placement root a module's committed output currently occupies, read off
/// its own source tree rather than any placement rule, so a relocation reads
/// where the bytes are and not where the rule now says they should be. Manifests
/// are user-owned and never appear in committed output, so the source directory
/// marks the crate root.
fn derive_old_root(files: &BTreeMap<String, Vec<u8>>, target: &TargetDef) -> Result<String> {
    let marker = format!("/{}/", target.source_dir);
    let mut roots: Vec<String> = files
        .keys()
        .filter_map(|path| path.split_once(&marker).map(|(root, _)| root.to_string()))
        .filter(|root| !root.is_empty())
        .collect();
    roots.sort();
    roots.dedup();
    match roots.len() {
        1 => Ok(roots.remove(0)),
        _ => Err(error(
            OutcomeCode::MappingIntegrity,
            format!(
                "committed output does not carry exactly one {} source tree",
                target.source_dir
            ),
        )),
    }
}

/// Re-root a module's owned files from `old_root` to `dest`. A relocation moves
/// bytes and recomputes the path prefix only; manifests are the user's to
/// update, so nothing here rewrites one.
pub fn relocate_files(
    files: &BTreeMap<String, Vec<u8>>,
    old_root: &str,
    dest: &str,
) -> Result<BTreeMap<String, Vec<u8>>> {
    let prefix = format!("{old_root}/");
    let mut out: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (path, bytes) in files {
        let rest = path.strip_prefix(&prefix).ok_or_else(|| {
            error(
                OutcomeCode::MappingIntegrity,
                format!("committed path {path:?} is outside the placement root {old_root:?}"),
            )
        })?;
        out.insert(format!("{dest}/{rest}"), bytes.clone());
    }
    Ok(out)
}

/// The `/`-separated relative path from directory `from` to directory `to`,
/// where both are workspace-relative and drawn from the portable grammar.
pub fn relative_dir(from: &str, to: &str) -> String {
    let from_parts: Vec<&str> = from.split('/').filter(|p| !p.is_empty()).collect();
    let to_parts: Vec<&str> = to.split('/').filter(|p| !p.is_empty()).collect();
    let mut common = 0;
    while common < from_parts.len()
        && common < to_parts.len()
        && from_parts[common] == to_parts[common]
    {
        common += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..from_parts.len() {
        parts.push("..".to_string());
    }
    for part in &to_parts[common..] {
        parts.push((*part).to_string());
    }
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}
