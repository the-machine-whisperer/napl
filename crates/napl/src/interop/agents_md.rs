use std::io::Write as _;
use std::path::Path;

use serde_json::{json, Value};

use super::{agents_block, io_error, read_input, rejected};
use crate::error::Result;
use crate::source::{check_module_name, is_module_name, parse_source, SOURCE_EXTENSION};
use crate::workspace::discover_sources;

const DEFAULT_MODULE: &str = "agents";

pub fn import(workspace: &Path, module: Option<&str>) -> Result<Value> {
    let module = module.unwrap_or(DEFAULT_MODULE);
    check_module_name(module)?;
    if !is_module_name(module)
        || !module
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(rejected(format!(
            "module name {module:?} must be letters, digits, hyphens and underscores, at most 100 of them"
        )));
    }
    let name = format!("{module}.{SOURCE_EXTENSION}");
    let target = workspace.join(&name);
    if target.exists() {
        return Ok(report(module, &name, false));
    }
    if discover_sources(workspace)
        .is_ok_and(|sources| sources.iter().any(|source| source.module == module))
    {
        return Err(rejected(format!(
            "a module named {module:?} already exists elsewhere in the workspace"
        )));
    }
    let text = read_input(workspace, agents_block::FILE)?;
    let seed = agents_block::without_block(&text)?.replace("\r\n", "\n");
    if seed.trim().is_empty() {
        return Err(rejected(
            "AGENTS.md holds no text to seed a spec module from",
        ));
    }
    let body = format!("{}\n", seed.trim_matches('\n'));
    parse_source(
        &name,
        &format!("---\nmodule: {module}\ntargets: [rust]\n---\n{body}"),
    )?;
    let draft = format!("---\nmodule: {module}\nkind: spec\n---\n{body}");
    let created = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .and_then(|mut file| file.write_all(draft.as_bytes()));
    created.map_err(|err| io_error(&target, &err))?;
    Ok(report(module, &name, true))
}

fn report(module: &str, path: &str, written: bool) -> Value {
    json!({
        "module": module,
        "outcome": "success",
        "path": path,
        "source": "agents-md",
        "written": written,
    })
}
