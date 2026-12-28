pub mod agent_trace;
pub mod agents_block;
pub mod agents_md;
pub mod git_ai;

use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::canon::canonical_bytes;
use crate::cli::{
    flag, has_switch, ok, positionals_from, resolve_workspace, switch, usage, value, CliResult,
    CommandSpec, FlagSpec, WORKSPACE_FLAG,
};
use crate::error::{error, OutcomeCode, Result};
use crate::event_store::{layout, links};

const MAX_INPUT_BYTES: u64 = 32 * 1024 * 1024;

const EXPORT_FLAGS: &[FlagSpec] = &[
    value(
        "--since",
        "agent-trace only: export the transitions that landed after this one",
    ),
    switch(
        "--write",
        "agents-block only: create or replace the block in AGENTS.md and nothing else",
    ),
    WORKSPACE_FLAG,
];

const IMPORT_FLAGS: &[FlagSpec] = &[
    value(
        "--commit",
        "git-ai only: the commit the piped note belongs to",
    ),
    value(
        "--module",
        "agents-md only: the name of the drafted spec module, default agents",
    ),
    WORKSPACE_FLAG,
];

pub fn commands() -> &'static [CommandSpec] {
    &[
        CommandSpec {
            name: "export",
            example: "napl export agents-block --write",
            summary: "write the AGENTS.md state block or Agent Trace records for landed transitions",
            usage: "napl export (agents-block [--write] | agent-trace [--since <transition>]) [--workspace <path>]",
            flags: EXPORT_FLAGS,
            passthrough: false,
            run: run_export,
        },
        CommandSpec {
            name: "import",
            example: "git notes --ref ai show HEAD | napl import git-ai --commit 7734793b -",
            summary: "import git-ai notes, Agent Trace records or an AGENTS.md seed as references",
            usage: "napl import (git-ai --commit <sha> - | agent-trace <file|-> | agents-md [--module <name>]) [--workspace <path>]",
            flags: IMPORT_FLAGS,
            passthrough: false,
            run: run_import,
        },
    ]
}

fn refuse_flag(args: &[String], format: &str, names: &[&str]) -> Result<()> {
    match names.iter().find(|name| has_switch(args, name)) {
        Some(name) => Err(usage(&format!("{format} takes no {name}"))),
        None => Ok(()),
    }
}

fn run_export(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let words = positionals_from(args, 1);
    let workspace = resolve_workspace(cwd, args)?;
    match words
        .iter()
        .map(String::as_str)
        .collect::<Vec<&str>>()
        .as_slice()
    {
        ["agents-block"] => {
            refuse_flag(args, "agents-block", &["--since"])?;
            let write = has_switch(args, "--write");
            let changed = write && agents_block::write(&workspace)?;
            ok(&json!({
                "block": agents_block::render(&workspace, "\n")?,
                "changed": changed,
                "outcome": "success",
                "path": agents_block::FILE,
            }))
        }
        ["agent-trace"] => {
            refuse_flag(args, "agent-trace", &["--write"])?;
            let records = agent_trace::export(&workspace, flag(args, "--since")?.as_deref())?;
            Ok(CliResult {
                stdout: records.iter().flat_map(canonical_bytes).collect(),
                exit_code: 0,
            })
        }
        _ => Err(usage(
            "export takes one format: agents-block or agent-trace",
        )),
    }
}

fn run_import(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let words = positionals_from(args, 1);
    let workspace = resolve_workspace(cwd, args)?;
    let report = match words
        .iter()
        .map(String::as_str)
        .collect::<Vec<&str>>()
        .as_slice()
    {
        ["git-ai", "-"] => {
            refuse_flag(args, "git-ai", &["--module"])?;
            let commit =
                flag(args, "--commit")?.ok_or_else(|| usage("git-ai needs --commit <sha>"))?;
            git_ai::import(&workspace, &commit, &read_input(cwd, "-")?)?
        }
        ["agent-trace", source] => {
            refuse_flag(args, "agent-trace", &["--commit", "--module"])?;
            agent_trace::import(&workspace, &read_input(cwd, source)?)?
        }
        ["agents-md"] => {
            refuse_flag(args, "agents-md", &["--commit"])?;
            agents_md::import(&workspace, flag(args, "--module")?.as_deref())?
        }
        _ => {
            return Err(usage(
                "import takes git-ai --commit <sha> -, agent-trace <file|-> or agents-md",
            ))
        }
    };
    ok(&report)
}

pub(crate) fn read_input(cwd: &Path, source: &str) -> Result<String> {
    let reader: Box<dyn std::io::Read> = if source == "-" {
        Box::new(std::io::stdin().lock())
    } else {
        let path = cwd.join(source);
        Box::new(std::fs::File::open(&path).map_err(|err| io_error(&path, &err))?)
    };
    let unreadable = |err: &dyn std::fmt::Display| {
        error(
            OutcomeCode::IoError,
            format!("{source} does not read: {err}"),
        )
    };
    let mut bytes = Vec::new();
    reader
        .take(MAX_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| unreadable(&err))?;
    if bytes.len() as u64 > MAX_INPUT_BYTES {
        return Err(error(
            OutcomeCode::ResourceLimit,
            format!("{source} exceeds {MAX_INPUT_BYTES} bytes"),
        ));
    }
    String::from_utf8(bytes).map_err(|err| unreadable(&err))
}

pub(crate) fn io_error(path: &Path, err: &std::io::Error) -> crate::error::CompilerError {
    error(OutcomeCode::IoError, format!("{}: {err}", path.display()))
}

pub(crate) fn rejected(detail: impl Into<String>) -> crate::error::CompilerError {
    error(OutcomeCode::InvalidReceipt, detail.into())
}

pub(crate) fn bounded(value: &Value) -> Value {
    value.as_str().map_or(Value::Null, |text| {
        Value::String(text.chars().take(512).collect())
    })
}

pub(crate) fn import_dir(workspace: &Path, source: &str) -> Result<PathBuf> {
    let dir = links::data_dir(workspace)
        .map_err(|err| io_error(workspace, &err))?
        .join("imports")
        .join(source);
    layout::make_dirs(&dir).map_err(|err| io_error(&dir, &err))?;
    Ok(dir)
}

pub(crate) fn store_record(dir: &Path, name: &str, record: &Value) -> Result<PathBuf> {
    let path = dir.join(format!("{name}.json"));
    layout::write_private_atomic(&path, &canonical_bytes(record))
        .map_err(|err| io_error(&path, &err))?;
    Ok(path)
}
