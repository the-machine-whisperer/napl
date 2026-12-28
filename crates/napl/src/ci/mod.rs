mod checks;
mod diff;
mod intent;
mod judge;
mod markdown;

use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::canon::{canonical_bytes, is_object_name};
use crate::cli::{
    flag, has_switch, positionals_from, resolve_workspace, switch, usage, value, CliResult,
    CommandSpec, FlagSpec, WORKSPACE_FLAG,
};
use crate::error::{error, OutcomeCode, Result};
use crate::review::{
    base_policy_input, govern, policy_input_refusal, spec_sync, BasePolicy, PolicyInput, Since,
};

pub(crate) use intent::paired;
pub use markdown::MARKER;

const BASE: &str = "--base";
const BASE_ABSENT: &str = "--base-absent";
const BASE_COMMIT: &str = "--base-commit";
const BASE_POLICY: &str = "--base-policy";
const BASE_POLICY_ABSENT: &str = "--base-policy-absent";
const HUNKS: &str = "--hunks";
const MARKDOWN: &str = "--markdown";

const FLAGS: &[FlagSpec] = &[
    value(
        BASE,
        "the spec snapshot at the merge base, as `git show <sha>:.napl/store/HEAD` prints it",
    ),
    switch(BASE_ABSENT, "the merge base has no spec snapshot"),
    value(
        BASE_COMMIT,
        "the merge base commit, so spec-sync tells a spec file it already held from a new one",
    ),
    value(
        BASE_POLICY,
        "the base commit's policy file, or - for standard input",
    ),
    switch(
        BASE_POLICY_ABSENT,
        "the base commit has no policy file, so the defaults apply",
    ),
    value(
        HUNKS,
        "`-` reads `git diff --unified=0 <base>...<head>` on standard input",
    ),
    switch(MARKDOWN, "print the intent diff as a pull request comment"),
    WORKSPACE_FLAG,
];

const USAGE: &str = "napl ci intent-diff|spec-sync|drift|land [--base <hash>|--base-absent] [--base-commit <sha>] [--base-policy <file|->|--base-policy-absent] [--hunks -] [--markdown] [--workspace <path>]";

pub fn commands() -> &'static [CommandSpec] {
    &[CommandSpec {
        name: "ci",
        example: "git diff --unified=0 main...HEAD | napl ci intent-diff --base-absent --hunks -",
        summary: "report a pull request's spec changes, approval state and drift, for a CI job",
        usage: USAGE,
        flags: FLAGS,
        passthrough: false,
        run: run_ci,
    }]
}

fn report(body: &Value, exit_code: i32) -> CliResult {
    CliResult {
        stdout: canonical_bytes(body),
        exit_code,
    }
}

fn refuse_flags(args: &[String], action: &str, allowed: &[&str]) -> Result<()> {
    let given = |name: &str| {
        args.iter()
            .any(|arg| arg == name || arg.starts_with(&format!("{name}=")))
    };
    match [
        BASE,
        BASE_ABSENT,
        BASE_COMMIT,
        BASE_POLICY,
        BASE_POLICY_ABSENT,
        HUNKS,
        MARKDOWN,
    ]
    .iter()
    .find(|name| !allowed.contains(name) && given(name))
    {
        Some(name) => Err(usage(&format!("napl ci {action} does not take {name}"))),
        None => Ok(()),
    }
}

fn since_input(args: &[String]) -> Result<Since> {
    match (flag(args, BASE)?, has_switch(args, BASE_ABSENT)) {
        (Some(hash), false) => {
            let hash = hash.trim().to_string();
            if !is_object_name(&hash) {
                return Err(usage(
                    "--base takes a snapshot hash of 64 lowercase hex digits",
                ));
            }
            Ok(Since::Snapshot(hash))
        }
        (None, true) => Ok(Since::Absent),
        _ => Err(usage("give exactly one of --base <hash> and --base-absent")),
    }
}

fn base_commit_input(args: &[String]) -> Result<Option<String>> {
    let Some(commit) = flag(args, BASE_COMMIT)? else {
        return Ok(None);
    };
    if !matches!(commit.len(), 40 | 64)
        || !commit
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(usage(
            "--base-commit takes a commit id of 40 or 64 lowercase hex digits",
        ));
    }
    Ok(Some(commit))
}

fn hunks_input(args: &[String]) -> Result<Option<String>> {
    match flag(args, HUNKS)?.as_deref() {
        None => Ok(None),
        Some("-") => {
            if flag(args, BASE_POLICY)?.as_deref() == Some("-") {
                return Err(usage(
                    "only one of --base-policy - and --hunks - can read standard input",
                ));
            }
            let mut diff = String::new();
            std::io::stdin().read_to_string(&mut diff).map_err(|err| {
                error(
                    OutcomeCode::IoError,
                    format!("the diff on standard input is unreadable: {err}"),
                )
            })?;
            Ok(Some(diff))
        }
        Some(other) => Err(usage(&format!(
            "--hunks takes `-` and reads the diff on stdin; {other:?} is not `-`"
        ))),
    }
}

fn optional_policy(cwd: &Path, args: &[String]) -> Result<Option<Option<BasePolicy>>> {
    Ok(match base_policy_input(cwd, args)? {
        PolicyInput::Both => None,
        PolicyInput::None => Some(None),
        PolicyInput::Given(base) => Some(Some(base)),
    })
}

fn run_intent(cwd: &Path, workspace: &Path, args: &[String]) -> Result<CliResult> {
    refuse_flags(
        args,
        "intent-diff",
        &[
            BASE,
            BASE_ABSENT,
            BASE_POLICY,
            BASE_POLICY_ABSENT,
            HUNKS,
            MARKDOWN,
        ],
    )?;
    let since = since_input(args)?;
    let Some(base) = optional_policy(cwd, args)? else {
        return Ok(policy_input_refusal());
    };
    let diff = hunks_input(args)?;
    let governing = match base.as_ref().map(|base| govern(workspace, base)) {
        Some(Ok(governing)) => Some(governing),
        Some(Err(refused)) => return Ok(refused),
        None => None,
    };
    let (body, unchanged, compared) =
        intent::intent_diff(workspace, &since, diff.as_deref(), governing.as_ref())?;
    Ok(if has_switch(args, MARKDOWN) {
        CliResult {
            stdout: markdown::render(&body, &unchanged, compared).into_bytes(),
            exit_code: 0,
        }
    } else {
        report(&body, 0)
    })
}

fn run_ci(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let words = positionals_from(args, 1);
    let resolved: PathBuf = resolve_workspace(cwd, args)?;
    let workspace = std::fs::canonicalize(&resolved).unwrap_or(resolved);
    let action = match words.as_slice() {
        [action] => action.as_str(),
        _ => {
            return Err(usage(
                "napl ci takes exactly one of intent-diff, spec-sync, drift and land",
            ))
        }
    };
    match action {
        "intent-diff" => run_intent(cwd, &workspace, args),
        "spec-sync" => {
            refuse_flags(
                args,
                action,
                &[
                    BASE,
                    BASE_ABSENT,
                    BASE_COMMIT,
                    BASE_POLICY,
                    BASE_POLICY_ABSENT,
                ],
            )?;
            let since = since_input(args)?;
            let commit = base_commit_input(args)?;
            match base_policy_input(cwd, args)? {
                PolicyInput::Given(base) => {
                    spec_sync(&workspace, &base, Some(&since), commit.as_deref())
                }
                PolicyInput::None | PolicyInput::Both => Ok(policy_input_refusal()),
            }
        }
        "drift" => {
            refuse_flags(args, action, &[BASE_POLICY, BASE_POLICY_ABSENT, HUNKS])?;
            let base = match base_policy_input(cwd, args)? {
                PolicyInput::Given(base) => base,
                PolicyInput::None | PolicyInput::Both => return Ok(policy_input_refusal()),
            };
            let diff = hunks_input(args)?;
            let governing = match govern(&workspace, &base) {
                Ok(governing) => governing,
                Err(refused) => return Ok(refused),
            };
            let (body, exit_code) = checks::drift(&workspace, &governing, diff.as_deref())?;
            Ok(report(&body, exit_code))
        }
        "land" => {
            refuse_flags(args, action, &[])?;
            let (body, exit_code) = checks::land(&workspace)?;
            Ok(report(&body, exit_code))
        }
        other => Err(usage(&format!(
            "napl ci does not know {other:?}; it takes intent-diff, spec-sync, drift or land"
        ))),
    }
}
