//! `napl prompt` (alias `napl p`): the prompt builder.
//!
//! It reads typed refs from stdin — the objects a `napl q` stage selected — and
//! emits markdown built from committed state at the refs' snapshot, never the
//! current head and never the working tree except under the explicit
//! `--working-tree` mode. A prompt ref yields specification prose; a file ref
//! yields code: one resolver, both directions. Law sections of every module a
//! ref touches are appended by default; refs into a stale module refuse unless
//! `--allow-stale` is set.
//!
//! Two retrieval modes sharpen the builder for a tool that is about to amend a
//! prompt. `--working-tree` resolves a ref against the on-disk file, so what is
//! read is what is pending; such a ref carries `workingTree: true` and no head,
//! and mixing the two kinds in one invocation is a usage error. `--bytes` is
//! byte-exact retrieval of exactly one ref: the source bytes of the named range
//! and one trailing newline, with no reflow, no header, no cases, and no laws,
//! so retrieve-then-splice is deterministic by construction.

use std::io::{Read as _, Write as _};
use std::path::Path;

use serde_json::{json, Value};

use crate::attribution::{self, Attribution};
use crate::canon::canonical_bytes;
use crate::cli::{has_switch, resolve_workspace, CliResult};
use crate::disk::{self, Store};
use crate::error::Result;
use crate::objects::{read_module_state, snapshot_states};
use crate::source::SourceModule;
use crate::store_view::{flatten_tree, get_blob, has_object, ObjectSource};
use crate::workspace::discover_sources;

/// One typed ref from stdin. A committed ref carries a head; a working-tree ref
/// carries `workingTree: true` and none, because no hash exists for bytes that
/// were never committed.
struct Ref {
    head: Option<String>,
    working_tree: bool,
    is_prompt: bool,
    path: String,
    start: u32,
    end: u32,
    module: Option<String>,
    note: Option<String>,
    cases: Vec<Value>,
    input_line: usize,
}

pub(crate) fn run_prompt(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let no_laws = has_switch(args, "--no-laws");
    let allow_stale = has_switch(args, "--allow-stale");
    let working_tree_flag = has_switch(args, "--working-tree");
    let bytes_mode = has_switch(args, "--bytes");
    let workspace = resolve_workspace(cwd, args)?;
    let store = disk::open(&workspace);

    let mut stdin = String::new();
    if std::io::stdin().read_to_string(&mut stdin).is_err() {
        return Ok(fail(2, "could not read stdin"));
    }
    let refs = match parse_refs(&stdin, working_tree_flag) {
        Ok(refs) => refs,
        Err(msg) => return Ok(fail(2, &msg)),
    };
    if refs.is_empty() {
        return Ok(fail(2, "nothing selected"));
    }
    let working_tree = refs[0].working_tree;
    if let Some(mixed) = refs.iter().find(|r| r.working_tree != working_tree) {
        return Ok(fail(
            2,
            &format!(
                "stdin line {} mixes working-tree and committed refs in one invocation",
                mixed.input_line
            ),
        ));
    }
    if bytes_mode && refs.len() > 1 {
        return Ok(fail(
            2,
            &format!(
                "stdin line {} is a second ref; --bytes accepts exactly one",
                refs[1].input_line
            ),
        ));
    }

    let head = match &refs[0].head {
        Some(head) => {
            let heads: std::collections::BTreeSet<&str> =
                refs.iter().filter_map(|r| r.head.as_deref()).collect();
            if heads.len() > 1 {
                return Ok(fail(2, "refs name more than one head"));
            }
            head.clone()
        }
        None => store.head()?.unwrap_or_default(),
    };

    let sources = discover_sources(&workspace).unwrap_or_default();
    let mut touched: Vec<String> = Vec::new();
    for r in &refs {
        if let Some(module) = ref_module(&store, &head, r, &sources)? {
            if !touched.contains(&module) {
                touched.push(module);
            }
        }
    }
    if !allow_stale && !working_tree {
        for module in &touched {
            if module_stale(&store, &head, module, &sources)? {
                return Ok(fail_stale(module));
            }
        }
    }

    if bytes_mode {
        let r = &refs[0];
        let module = ref_module(&store, &head, r, &sources)?;
        return match materialize(&store, &head, r, module.as_deref(), &sources, &workspace) {
            Ok(body) => Ok(CliResult {
                stdout: format!("{body}\n").into_bytes(),
                exit_code: 0,
            }),
            Err(msg) => Ok(fail(2, &msg)),
        };
    }

    let mut out = String::new();
    let mut seen: std::collections::BTreeSet<(String, bool, String, u32, u32)> =
        std::collections::BTreeSet::new();
    for r in &refs {
        let key = (
            r.head.clone().unwrap_or_default(),
            r.is_prompt,
            r.path.clone(),
            r.start,
            r.end,
        );
        if !seen.insert(key) {
            continue;
        }
        let module = ref_module(&store, &head, r, &sources)?;
        let stale_stamp = allow_stale
            && !working_tree
            && module
                .as_ref()
                .map(|m| module_stale(&store, &head, m, &sources).unwrap_or(false))
                .unwrap_or(false);
        match materialize(&store, &head, r, module.as_deref(), &sources, &workspace) {
            Ok(body) => {
                out.push_str(&header(r, module.as_deref(), stale_stamp));
                out.push_str(&body);
                out.push('\n');
                for case in &r.cases {
                    out.push_str(&fenced_json(case));
                    out.push('\n');
                }
            }
            Err(msg) => return Ok(fail(2, &msg)),
        }
    }

    if !no_laws {
        let laws = law_closure(&store, &head, &touched)?;
        if !laws.is_empty() {
            out.push_str("## Laws\n\n");
            out.push_str(&laws);
        }
    }

    Ok(CliResult {
        stdout: out.into_bytes(),
        exit_code: 0,
    })
}

/// The module a ref resolves to at the snapshot: a prompt ref carries it (or is
/// matched by prompt path); a file ref is resolved through the output manifests.
fn ref_module(
    store: &Store,
    head: &str,
    r: &Ref,
    sources: &[SourceModule],
) -> Result<Option<String>> {
    if let Some(module) = &r.module {
        return Ok(Some(module.clone()));
    }
    if r.is_prompt {
        return Ok(sources
            .iter()
            .find(|s| s.path == r.path)
            .map(|s| s.module.clone()));
    }
    if head.is_empty() {
        return Ok(None);
    }
    for ((_, module), state_hash) in snapshot_states(store, head)? {
        let state = read_module_state(store, &state_hash)?;
        if !has_object(store, &state.output_tree) {
            continue;
        }
        if flatten_tree(store, &state.output_tree)?.contains_key(&r.path) {
            return Ok(Some(module));
        }
    }
    Ok(None)
}

/// Materialize a ref's bytes: from the snapshot's content-addressed blobs for a
/// committed ref, and from the named file on disk for a working-tree ref. A
/// working-tree prompt ref reads the normalized body, which is the text the
/// document's line ranges are expressed in.
fn materialize(
    store: &Store,
    head: &str,
    r: &Ref,
    module: Option<&str>,
    sources: &[SourceModule],
    workspace: &Path,
) -> std::result::Result<String, String> {
    let bytes = if r.working_tree {
        working_tree_bytes(r, sources, workspace).ok_or_else(|| {
            format!(
                "stdin line {} names {:?}, which is not readable in the working tree",
                r.input_line, r.path
            )
        })?
    } else if r.is_prompt {
        prompt_bytes(store, head, module)
            .ok_or_else(|| format!("cannot resolve prompt ref {:?} at its snapshot", r.path))?
    } else {
        file_bytes(store, head, &r.path)
            .or_else(|| crate::kinds::covered_bytes(workspace, store, head, &r.path))
            .ok_or_else(|| format!("cannot resolve file ref {:?} at its snapshot", r.path))?
    };
    let text = String::from_utf8_lossy(&bytes);
    slice_lines(&text, r.start, r.end).ok_or_else(|| {
        format!(
            "stdin line {} names lines {}-{} out of range for {:?}",
            r.input_line, r.start, r.end, r.path
        )
    })
}

/// The on-disk bytes a working-tree ref names: the normalized body of a prompt
/// the workspace discovered, or the raw bytes of a generated file.
fn working_tree_bytes(r: &Ref, sources: &[SourceModule], workspace: &Path) -> Option<Vec<u8>> {
    if r.is_prompt {
        return sources
            .iter()
            .find(|s| s.path == r.path)
            .map(|s| s.normalized_body.clone().into_bytes());
    }
    std::fs::read(workspace.join(&r.path)).ok()
}

/// The committed prompt bytes of a module at a snapshot, from the blob the
/// attribution's prompt hash names.
fn prompt_bytes(store: &Store, head: &str, module: Option<&str>) -> Option<Vec<u8>> {
    let module = module?;
    let states = snapshot_states(store, head).ok()?;
    let state_hash = crate::kinds::state_of_any_kind(&states, "rust", module)?;
    let state = read_module_state(store, state_hash).ok()?;
    let attribution = state.attribution.as_ref()?;
    if !has_object(store, &attribution.prompt_hash) {
        return None;
    }
    get_blob(store, &attribution.prompt_hash).ok()
}

/// The committed bytes of a generated file at a snapshot.
fn file_bytes(store: &Store, head: &str, path: &str) -> Option<Vec<u8>> {
    let states = snapshot_states(store, head).ok()?;
    for state_hash in states.values() {
        let state = read_module_state(store, state_hash).ok()?;
        if !has_object(store, &state.output_tree) {
            continue;
        }
        if let Some((blob, _)) = flatten_tree(store, &state.output_tree).ok()?.get(path) {
            return get_blob(store, blob).ok();
        }
    }
    None
}

/// Slice a 1-based inclusive line range out of body text.
fn slice_lines(text: &str, start: u32, end: u32) -> Option<String> {
    if start == 0 || start > end {
        return None;
    }
    let lines: Vec<&str> = text.lines().collect();
    if (end as usize) > lines.len() {
        return None;
    }
    Some(lines[(start as usize - 1)..(end as usize)].join("\n"))
}

/// The provenance header for a chunk: `path:start-end` plus module and note.
fn header(r: &Ref, module: Option<&str>, stale: bool) -> String {
    let mut head = format!("### {}:{}-{}", r.path, r.start, r.end);
    if let Some(module) = module {
        head.push_str(&format!(" (module {module})"));
    }
    if stale {
        head.push_str(" (stale)");
    }
    head.push('\n');
    if let Some(note) = &r.note {
        if !note.is_empty() {
            head.push_str(note);
            head.push('\n');
        }
    }
    head.push('\n');
    head
}

/// Render a value as a canonical JSON code block inside a fence sized one longer
/// than the longest backtick run in the content, immune to backticks in values.
fn fenced_json(value: &Value) -> String {
    let body = String::from_utf8_lossy(&canonical_bytes(value))
        .trim_end()
        .to_string();
    let mut longest = 0usize;
    let mut run = 0usize;
    for ch in body.chars() {
        if ch == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}json\n{body}\n{fence}\n")
}

/// The law sections of every touched module, deduplicated, ordered by module
/// then prompt range, materialized as prose.
fn law_closure(store: &Store, head: &str, touched: &[String]) -> Result<String> {
    if head.is_empty() {
        return Ok(String::new());
    }
    let mut modules: Vec<String> = touched.to_vec();
    modules.sort();
    modules.dedup();
    let mut out = String::new();
    for module in modules {
        let Some(mut record) = committed_attribution(store, head, &module)? else {
            continue;
        };
        if !record.entries.iter().any(|e| e.is_law()) {
            continue;
        }
        let Some(bytes) = prompt_bytes(store, head, Some(&module)) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        attribution::resolve_whole(
            &mut record,
            text.lines().count() as u32,
            &std::collections::BTreeMap::new(),
        );
        let mut laws: Vec<&attribution::Entry> =
            record.entries.iter().filter(|e| e.is_law()).collect();
        laws.sort_by_key(|e| (e.prompt_start, e.prompt_end));
        for law in laws {
            out.push_str(&format!(
                "### law {module}:{}-{}\n",
                law.prompt_start, law.prompt_end
            ));
            if !law.note.is_empty() {
                out.push_str(&law.note);
                out.push('\n');
            }
            if let Some(prose) = slice_lines(&text, law.prompt_start, law.prompt_end) {
                out.push('\n');
                out.push_str(&prose);
                out.push('\n');
            }
            out.push('\n');
        }
    }
    Ok(out)
}

fn committed_attribution(store: &Store, head: &str, module: &str) -> Result<Option<Attribution>> {
    let states = snapshot_states(store, head)?;
    let Some(state_hash) = crate::kinds::state_of_any_kind(&states, "rust", module) else {
        return Ok(None);
    };
    let state = read_module_state(store, state_hash)?;
    let Some(attribution) = state.attribution.as_ref() else {
        return Ok(None);
    };
    if !has_object(store, &attribution.record) {
        return Ok(None);
    }
    let bytes = get_blob(store, &attribution.record)?;
    Ok(attribution::parse(&String::from_utf8_lossy(&bytes)))
}

/// True when a module's committed attribution no longer matches the current
/// prompt body.
fn module_stale(
    store: &Store,
    head: &str,
    module: &str,
    sources: &[crate::source::SourceModule],
) -> Result<bool> {
    let states = snapshot_states(store, head)?;
    let Some(state_hash) = crate::kinds::state_of_any_kind(&states, "rust", module) else {
        return Ok(false);
    };
    let state = read_module_state(store, state_hash)?;
    let Some(attribution) = state.attribution.as_ref() else {
        return Ok(true);
    };
    if attribution.stale {
        return Ok(true);
    }
    let current = sources
        .iter()
        .find(|s| s.module == module)
        .map(|s| s.normalized_source_hash.as_str());
    Ok(current != Some(attribution.prompt_hash.as_str()))
}

fn parse_refs(stdin: &str, working_tree_flag: bool) -> std::result::Result<Vec<Ref>, String> {
    let mut refs: Vec<Ref> = Vec::new();
    for (index, line) in stdin.lines().enumerate() {
        let number = index + 1;
        if line.trim().is_empty() {
            continue;
        }
        let value: Value =
            serde_json::from_str(line).map_err(|_| format!("stdin line {number} is not JSON"))?;
        let object = value
            .as_object()
            .ok_or_else(|| format!("stdin line {number} is not an object"))?;
        let declared_head = object.get("head").and_then(Value::as_str);
        let declared_working = object
            .get("workingTree")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if declared_working && declared_head.is_some() {
            return Err(format!(
                "stdin line {number} carries both a head and workingTree; a working-tree ref has no snapshot"
            ));
        }
        if working_tree_flag && declared_head.is_some() {
            return Err(format!(
                "stdin line {number} carries a committed head under --working-tree"
            ));
        }
        let working_tree = declared_working || (working_tree_flag && declared_head.is_none());
        let head = match declared_head {
            Some(head) => Some(head.to_string()),
            None if working_tree => None,
            None => return Err(format!("stdin line {number} has no head")),
        };
        let prompt_path = object.get("promptPath").and_then(Value::as_str);
        let file_path = object.get("path").and_then(Value::as_str);
        let (is_prompt, path) = match (prompt_path, file_path) {
            (Some(p), None) => (true, p.to_string()),
            (None, Some(p)) => (false, p.to_string()),
            _ => {
                return Err(format!(
                    "stdin line {number} must carry exactly one of promptPath or path"
                ))
            }
        };
        let (start, end) = parse_lines(object.get("lines"), number)?;
        let module = object
            .get("module")
            .and_then(Value::as_str)
            .map(str::to_string);
        let note = object
            .get("note")
            .and_then(Value::as_str)
            .map(str::to_string);
        let cases = object
            .get("cases")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        refs.push(Ref {
            head,
            working_tree,
            is_prompt,
            path,
            start,
            end,
            module,
            note,
            cases,
            input_line: number,
        });
    }
    Ok(refs)
}

fn parse_lines(lines: Option<&Value>, number: usize) -> std::result::Result<(u32, u32), String> {
    let array = lines
        .and_then(Value::as_array)
        .ok_or_else(|| format!("stdin line {number} has no lines range"))?;
    if array.len() != 2 {
        return Err(format!("stdin line {number} lines range is not a pair"));
    }
    let start = array[0]
        .as_u64()
        .ok_or_else(|| format!("stdin line {number} lines start is not an integer"))?;
    let end = array[1]
        .as_u64()
        .ok_or_else(|| format!("stdin line {number} lines end is not an integer"))?;
    if start == 0 || start > end {
        return Err(format!(
            "stdin line {number} lines range is zero or reversed"
        ));
    }
    let start = u32::try_from(start)
        .map_err(|_| format!("stdin line {number} lines start is out of range"))?;
    let end =
        u32::try_from(end).map_err(|_| format!("stdin line {number} lines end is out of range"))?;
    Ok((start, end))
}

fn fail(code: i32, detail: &str) -> CliResult {
    let payload = json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "detail": detail,
        "outcome": "prompt-error",
    });
    emit_stderr(&canonical_bytes(&payload));
    CliResult {
        stdout: Vec::new(),
        exit_code: code,
    }
}

fn fail_stale(module: &str) -> CliResult {
    let payload = json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "detail": format!("module {module:?} attribution is stale; pass --allow-stale to proceed"),
        "fix": {
            "command": "commit",
            "directive": format!(
                "commit module {module:?} for target \"rust\" with a fresh attribution update"
            ),
            "module": module,
            "target": "rust",
        },
        "outcome": "prompt-stale",
    });
    emit_stderr(&canonical_bytes(&payload));
    CliResult {
        stdout: Vec::new(),
        exit_code: 20,
    }
}

fn emit_stderr(bytes: &[u8]) {
    let stderr = std::io::stderr();
    let mut lock = stderr.lock();
    let _ = lock.write_all(bytes);
    let _ = lock.flush();
}
