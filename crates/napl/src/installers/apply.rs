use std::ops::Range;
use std::path::Path;

use napl_store::hash::content_hash;
use serde_json::{json, Value};

use super::files;
use super::harness::{
    artifacts, command_line, hooks, Artifact, Harness, BLOCK_BEGIN, BLOCK_END, CAPABILITIES,
    CODEX_MCP_BLOCK, HARNESSES, INSTRUCTIONS,
};
use super::merge_json;
use super::record::{load, save, Files, Kind, Manifest, Record, MANIFEST_FILE};
use crate::error::Result;
use crate::interop::agents_block::{self, FILE as AGENTS_FILE};
use crate::requires::{default_pin, PIN_FILE};

pub const ATTRIBUTES_FILE: &str = ".gitattributes";

#[derive(Debug, Default)]
pub struct Outcome {
    pub changed: Vec<String>,
    pub kept: Vec<Value>,
    pub skipped: Vec<Value>,
}

impl Outcome {
    fn keep(&mut self, path: &str, reason: impl Into<String>) {
        self.kept
            .push(json!({"path": path, "reason": reason.into()}));
    }

    fn skip(&mut self, path: &str, reason: impl Into<String>) {
        self.skipped
            .push(json!({"path": path, "reason": reason.into()}));
    }

    fn note(&mut self, path: &str) {
        if !self.changed.iter().any(|held| held == path) {
            self.changed.push(path.to_string());
        }
    }
}

fn text_of(bytes: &[u8]) -> Option<String> {
    String::from_utf8(bytes.to_vec()).ok()
}

fn put(
    root: &Path,
    path: &str,
    after: &[u8],
    manifest: &mut Manifest,
    out: &mut Outcome,
) -> Result<()> {
    let mut missing = Vec::new();
    let mut here = Path::new(path).parent();
    while let Some(dir) = here.filter(|dir| !dir.as_os_str().is_empty()) {
        if !root.join(dir).exists() {
            missing.push(dir.to_string_lossy().replace('\\', "/"));
        }
        here = dir.parent();
    }
    files::write(&root.join(path), after)?;
    manifest.dirs.extend(missing);
    out.note(path);
    Ok(())
}

fn separator(existing: &str) -> &'static str {
    if existing.is_empty() || existing.ends_with("\n\n") {
        ""
    } else if existing.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    }
}

struct Target<'a> {
    root: &'a Path,
    path: &'a str,
    existing: Option<String>,
}

const OUTSIDE: &str = "it leads outside the workspace, so napl leaves it alone";

fn open<'a>(root: &'a Path, path: &'a str, out: &mut Outcome) -> Option<Target<'a>> {
    if !files::contained(root, path) {
        out.skip(path, OUTSIDE);
        return None;
    }
    let existing = match files::read(&root.join(path)) {
        Ok(None) => None,
        Ok(Some(bytes)) => match text_of(&bytes) {
            Some(text) => Some(text),
            None => {
                out.skip(path, "not UTF-8 text");
                return None;
            }
        },
        Err(cause) => {
            out.skip(path, cause.detail);
            return None;
        }
    };
    Some(Target {
        root,
        path,
        existing,
    })
}

fn apply_json(
    target: Target,
    artifact: &Artifact,
    record: &mut Record,
    manifest: &mut Manifest,
    out: &mut Outcome,
) -> Result<()> {
    let Artifact::Json {
        settings, hooks, ..
    } = artifact
    else {
        return Ok(());
    };
    let original = target
        .existing
        .clone()
        .unwrap_or_else(|| "{}\n".to_string());
    let mut next = record.clone();
    match merge_json::add(&original, settings, hooks, &mut next) {
        Ok((document, differs)) => {
            for member in differs {
                out.keep(target.path, format!("{member} already holds another value"));
            }
            if document != original {
                next.created |= target.existing.is_none();
                put(target.root, target.path, document.as_bytes(), manifest, out)?;
                *record = next;
            }
        }
        Err(reason) => out.skip(target.path, reason),
    }
    Ok(())
}

fn codex_server(document: &str) -> std::result::Result<bool, String> {
    let parsed: toml_edit::DocumentMut = document
        .parse()
        .map_err(|cause: toml_edit::TomlError| cause.message().to_string())?;
    match parsed.get("mcp_servers") {
        None => Ok(false),
        Some(servers) => servers
            .as_table_like()
            .map(|table| table.get("napl").is_some())
            .ok_or_else(|| "mcp_servers is not a table".to_string()),
    }
}

fn apply_toml(
    target: Target,
    block: &str,
    record: &mut Record,
    manifest: &mut Manifest,
    out: &mut Outcome,
) -> Result<()> {
    let existing = target.existing.clone().unwrap_or_default();
    match codex_server(&existing) {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(reason) => {
            out.skip(target.path, reason);
            return Ok(());
        }
    }
    let segment = format!("{}{block}", separator(&existing));
    let after = format!("{existing}{segment}");
    if codex_server(&after) != Ok(true) {
        out.skip(
            target.path,
            "napl cannot add [mcp_servers.napl] to this file",
        );
        return Ok(());
    }
    record.created |= target.existing.is_none();
    record.text.push(segment);
    put(target.root, target.path, after.as_bytes(), manifest, out)
}

const EDITED_BLOCK: &str = "its napl block holds text napl has no record of writing, such as a hand edit, so it stays; to get the current text, delete the block, from <!-- napl:instructions:begin --> through <!-- napl:instructions:end -->, and run napl init --agent codex again";

fn block_span(document: &str) -> Option<Range<usize>> {
    let start = document.find(BLOCK_BEGIN)?;
    let end = start + document[start..].find(BLOCK_END)? + BLOCK_END.len();
    Some(start..end)
}

fn replace_block(
    target: Target,
    existing: &str,
    record: &mut Record,
    manifest: &mut Manifest,
    out: &mut Outcome,
) -> Result<()> {
    let current = format!("{BLOCK_BEGIN}\n{INSTRUCTIONS}{BLOCK_END}");
    let Some(span) = block_span(existing) else {
        out.keep(target.path, EDITED_BLOCK);
        return Ok(());
    };
    let held = existing[span.clone()].replace("\r\n", "\n");
    if held == current {
        return Ok(());
    }
    let Some(segment) = record
        .text
        .iter_mut()
        .find(|segment| block_span(segment).is_some_and(|at| segment[at] == held))
    else {
        out.keep(target.path, EDITED_BLOCK);
        return Ok(());
    };
    let newline = if existing[span.clone()].contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let after = format!(
        "{}{}{}",
        &existing[..span.start],
        current.replace('\n', newline),
        &existing[span.end..]
    );
    *segment = segment.replacen(&held, &current, 1);
    put(target.root, target.path, after.as_bytes(), manifest, out)
}

fn apply_block(
    target: Target,
    record: &mut Record,
    manifest: &mut Manifest,
    out: &mut Outcome,
) -> Result<()> {
    let existing = target.existing.clone().unwrap_or_default();
    if existing.contains(BLOCK_BEGIN) {
        return replace_block(target, &existing, record, manifest, out);
    }
    let segment = format!(
        "{}{BLOCK_BEGIN}\n{INSTRUCTIONS}{BLOCK_END}\n",
        separator(&existing)
    );
    let after = format!("{existing}{segment}");
    record.created |= target.existing.is_none();
    record.text.push(segment);
    put(target.root, target.path, after.as_bytes(), manifest, out)
}

fn apply_lines(
    target: Target,
    lines: &[&str],
    record: &mut Record,
    manifest: &mut Manifest,
    out: &mut Outcome,
) -> Result<()> {
    let existing = target.existing.clone().unwrap_or_default();
    let missing: Vec<&str> = lines
        .iter()
        .filter(|line| !existing.lines().any(|held| held.trim() == **line))
        .copied()
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let newline = if existing.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let lead = if existing.is_empty() || existing.ends_with('\n') {
        ""
    } else {
        newline
    };
    let segment = format!("{lead}{}{newline}", missing.join(newline));
    let after = format!("{existing}{segment}");
    record.created |= target.existing.is_none();
    record.text.push(segment);
    put(target.root, target.path, after.as_bytes(), manifest, out)
}

fn apply_owned(
    target: Target,
    content: &[u8],
    record: &mut Record,
    manifest: &mut Manifest,
    out: &mut Outcome,
) -> Result<()> {
    match &target.existing {
        None => {
            record.created = true;
            record.hash = Some(content_hash(&String::from_utf8_lossy(content)));
            put(target.root, target.path, content, manifest, out)
        }
        Some(held) if held.as_bytes() == content => Ok(()),
        Some(held) if record.hash.as_deref() == Some(content_hash(held).as_str()) => {
            record.hash = Some(content_hash(&String::from_utf8_lossy(content)));
            put(target.root, target.path, content, manifest, out)
        }
        Some(_) => {
            out.keep(
                target.path,
                "it holds other text than napl writes, so it stays",
            );
            Ok(())
        }
    }
}

fn kind_of(artifact: &Artifact) -> (&'static str, Kind) {
    match artifact {
        Artifact::Json { path, .. } => (path, Kind::Json),
        Artifact::Toml { path, .. } => (path, Kind::Toml),
        Artifact::Block { path } => (path, Kind::Block),
        Artifact::Owned { path, .. } => (path, Kind::Owned),
    }
}

fn apply_artifact(
    root: &Path,
    artifact: &Artifact,
    held: &mut Files,
    manifest: &mut Manifest,
    out: &mut Outcome,
) {
    let (path, kind) = kind_of(artifact);
    let Some(target) = open(root, path, out) else {
        return;
    };
    let mut record = held.get(path).cloned().unwrap_or_else(|| Record::of(kind));
    let applied = match artifact {
        Artifact::Json { .. } => apply_json(target, artifact, &mut record, manifest, out),
        Artifact::Toml { block, .. } => apply_toml(target, block, &mut record, manifest, out),
        Artifact::Block { .. } => apply_block(target, &mut record, manifest, out),
        Artifact::Owned { content, .. } => {
            apply_owned(target, content.as_bytes(), &mut record, manifest, out)
        }
    };
    keep(path, record, applied, held, out);
}

fn keep(path: &str, record: Record, applied: Result<()>, held: &mut Files, out: &mut Outcome) {
    match applied {
        Err(cause) => out.skip(path, cause.detail),
        Ok(()) if !record.holds_nothing() => {
            held.insert(path.to_string(), record);
        }
        Ok(()) => {}
    }
}

fn apply_shared(root: &Path, lines: Option<&[&str]>, manifest: &mut Manifest, out: &mut Outcome) {
    let mut shared = std::mem::take(&mut manifest.shared);
    if let Some(lines) = lines {
        if let Some(target) = open(root, ATTRIBUTES_FILE, out) {
            let mut record = shared
                .get(ATTRIBUTES_FILE)
                .cloned()
                .unwrap_or_else(|| Record::of(Kind::Lines));
            let applied = apply_lines(target, lines, &mut record, manifest, out);
            keep(ATTRIBUTES_FILE, record, applied, &mut shared, out);
        }
    }
    if !root.join(PIN_FILE).exists() {
        if let Some(target) = open(root, PIN_FILE, out) {
            let mut record = Record::of(Kind::Owned);
            let applied = apply_owned(target, &default_pin(root), &mut record, manifest, out);
            keep(PIN_FILE, record, applied, &mut shared, out);
        }
    }
    manifest.shared = shared;
}

fn apply_state(root: &Path, existed: bool, manifest: &mut Manifest, out: &mut Outcome) {
    if out.skipped.iter().any(|held| held["path"] == AGENTS_FILE) {
        return;
    }
    let Some(target) = open(root, AGENTS_FILE, out) else {
        return;
    };
    let existing = target.existing.unwrap_or_default();
    let made = |files: &Files| files.get(AGENTS_FILE).is_some_and(|held| held.created);
    let created = !existed || made(&manifest.shared) || manifest.harnesses.values().any(made);
    let added = agents_block::appended(root, &existing).and_then(|added| {
        let Some(added) = added else {
            return Ok(None);
        };
        let after = format!("{existing}{added}");
        put(root, AGENTS_FILE, after.as_bytes(), manifest, out)?;
        Ok(Some(added))
    });
    match added {
        Ok(Some(added)) => {
            let record = Record {
                created,
                text: vec![added],
                ..Record::of(Kind::Block)
            };
            manifest.shared.insert(AGENTS_FILE.to_string(), record);
        }
        Ok(None) => {}
        Err(cause) => out.skip(AGENTS_FILE, cause.detail),
    }
}

fn cut_state(root: &Path, record: &Record, out: &mut Outcome) -> Result<bool> {
    let Some(target) = open(root, AGENTS_FILE, out) else {
        return Ok(false);
    };
    let Some(current) = target.existing else {
        return Ok(true);
    };
    let added = record.text.first().map_or("", String::as_str);
    let left = agents_block::cut(&current, added)?;
    if record.created && left.trim().is_empty() {
        files::delete(&root.join(AGENTS_FILE))?;
    } else if left != current {
        files::write(&root.join(AGENTS_FILE), left.as_bytes())?;
    } else {
        return Ok(true);
    }
    out.note(AGENTS_FILE);
    Ok(true)
}

fn remove_state(root: &Path, manifest: &mut Manifest, out: &mut Outcome) {
    let read_on = manifest
        .harnesses
        .keys()
        .any(|name| Harness::parse(name).is_some_and(Harness::reads_agents_md));
    if read_on {
        return;
    }
    let Some(record) = manifest.shared.remove(AGENTS_FILE) else {
        return;
    };
    let cut = cut_state(root, &record, out).unwrap_or_else(|cause| {
        out.skip(AGENTS_FILE, cause.detail);
        false
    });
    if !cut {
        manifest.shared.insert(AGENTS_FILE.to_string(), record);
    }
}

fn runs(root: &Path, harness: Harness) -> Vec<bool> {
    let mut files = vec![harness.hook_file()];
    if harness == Harness::ClaudeCode {
        files.push(".claude/settings.local.json");
    }
    let documents: Vec<Value> = files
        .iter()
        .filter_map(|file| std::fs::read(root.join(file)).ok())
        .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
        .collect();
    hooks(harness)
        .iter()
        .map(|hook| {
            let command = command_line(harness, hook.event);
            documents
                .iter()
                .filter_map(|document| document.get("hooks")?.get(hook.native))
                .any(|entry| entry.to_string().contains(&command))
        })
        .collect()
}

/// One row of the capability table for each harness set up in the project: the
/// install record names it, or its hook file runs one of napl's commands for it.
pub fn set_up(root: &Path) -> Vec<Value> {
    let manifest = load(root).unwrap_or_default();
    HARNESSES
        .into_iter()
        .filter_map(|harness| {
            let runs = runs(root, harness);
            let known = manifest.harnesses.contains_key(harness.name()) || runs.contains(&true);
            let can = CAPABILITIES
                .iter()
                .find(|can| can.name == harness.name())
                .filter(|_| known)?;
            Some(json!({
                "name": can.name,
                "installed": runs.iter().all(|held| *held),
                "captures": can.captures,
                "digest": can.digest,
                "promptNote": can.prompt_note,
                "subagentDigest": can.subagent_digest,
                "stopReminder": can.stop_reminder,
                "preToolGate": can.pre_tool_gate,
                "approval": can.approval,
            }))
        })
        .collect()
}

pub fn install(
    root: &Path,
    harnesses: &[Harness],
    attributes: Option<&[&str]>,
    workspace_created: bool,
) -> Result<Outcome> {
    let mut manifest = load(root)?;
    let before = manifest.clone();
    let mut out = Outcome::default();
    manifest.workspace_created |= workspace_created;
    let had_agents = root.join(AGENTS_FILE).exists();
    for harness in harnesses {
        let mut held = manifest
            .harnesses
            .get(harness.name())
            .cloned()
            .unwrap_or_default();
        for artifact in artifacts(*harness) {
            apply_artifact(root, &artifact, &mut held, &mut manifest, &mut out);
        }
        manifest.harnesses.insert(harness.name().to_string(), held);
    }
    apply_shared(root, attributes, &mut manifest, &mut out);
    if harnesses.iter().any(|harness| harness.reads_agents_md()) {
        apply_state(root, had_agents, &mut manifest, &mut out);
    }
    if manifest != before {
        save(root, &manifest)?;
        out.note(MANIFEST_FILE);
    }
    Ok(out)
}

fn strip_block(document: &str) -> Option<String> {
    let Range { start, end } = block_span(document)?;
    let after = document[end..]
        .strip_prefix('\n')
        .unwrap_or(&document[end..]);
    Some(format!("{}{after}", &document[..start]))
}

fn strip_table(document: &str) -> String {
    let header = CODEX_MCP_BLOCK.lines().next().unwrap_or_default();
    let mut inside = false;
    document
        .split_inclusive('\n')
        .filter(|line| {
            let trimmed = line.trim();
            if trimmed == header {
                inside = true;
            } else if trimmed.starts_with('[') {
                inside = false;
            }
            !inside
        })
        .collect()
}

fn strip_segments(document: &str, record: &Record) -> String {
    let mut out = document.to_string();
    for segment in record.text.iter().rev() {
        if let Some(at) = out.rfind(segment.as_str()) {
            out.replace_range(at..at + segment.len(), "");
            continue;
        }
        match record.kind {
            Kind::Block => out = strip_block(&out).unwrap_or(out),
            Kind::Toml => out = strip_table(&out),
            _ => {
                let added: Vec<&str> = segment.lines().filter(|line| !line.is_empty()).collect();
                out = out
                    .split_inclusive('\n')
                    .filter(|line| !added.contains(&line.trim()))
                    .collect();
            }
        }
    }
    out
}

fn residue(
    current: &str,
    record: &Record,
    path: &str,
    out: &mut Outcome,
) -> Option<Option<String>> {
    match record.kind {
        Kind::Owned => {
            if record.hash.as_deref() == Some(content_hash(current).as_str()) {
                Some(None)
            } else {
                out.keep(path, "changed since napl wrote it, so it stays");
                Some(Some(current.to_string()))
            }
        }
        Kind::Json => match merge_json::take_back(current, record) {
            Ok((document, changed)) => {
                for member in changed {
                    out.keep(
                        path,
                        format!("{member} changed since napl wrote it, so it stays"),
                    );
                }
                if record.created && merge_json::is_bare(&document) {
                    Some(None)
                } else {
                    Some(Some(document))
                }
            }
            Err(reason) => {
                out.skip(path, reason);
                None
            }
        },
        Kind::Toml | Kind::Block | Kind::Lines => {
            let left = strip_segments(current, record);
            if record.created && left.trim().is_empty() {
                Some(None)
            } else {
                Some(Some(left))
            }
        }
    }
}

fn undo_one(root: &Path, path: &str, record: &Record, out: &mut Outcome) -> Result<bool> {
    if !files::contained(root, path) {
        out.skip(path, OUTSIDE);
        return Ok(false);
    }
    let full = root.join(path);
    let Some(bytes) = files::read(&full)? else {
        return Ok(true);
    };
    let Some(current) = text_of(&bytes) else {
        out.skip(path, "not UTF-8 text");
        return Ok(false);
    };
    match residue(&current, record, path, out) {
        None => return Ok(false),
        Some(None) => files::delete(&full)?,
        Some(Some(next)) if next != current => files::write(&full, next.as_bytes())?,
        Some(Some(_)) => return Ok(true),
    }
    out.note(path);
    Ok(true)
}

fn undo(root: &Path, held: Files, out: &mut Outcome) -> Files {
    let mut left = Files::new();
    for (path, record) in held {
        let undone = undo_one(root, &path, &record, out).unwrap_or_else(|cause| {
            out.skip(&path, cause.detail);
            false
        });
        if !undone {
            left.insert(path, record);
        }
    }
    left
}

fn holds_no_file(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries
        .flatten()
        .all(|entry| entry.path().is_dir() && holds_no_file(&entry.path()))
}

fn prune(root: &Path, manifest: &mut Manifest) {
    let mut dirs: Vec<String> = manifest.dirs.iter().cloned().collect();
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.len()));
    for dir in dirs {
        if files::contained(root, &dir) && std::fs::remove_dir(root.join(&dir)).is_ok() {
            manifest.dirs.remove(&dir);
        }
    }
}

pub fn remove(root: &Path, harnesses: &[Harness]) -> Result<Outcome> {
    let mut manifest = load(root)?;
    let before = manifest.clone();
    let mut out = Outcome::default();
    for harness in harnesses {
        let Some(held) = manifest.harnesses.remove(harness.name()) else {
            out.keep(harness.name(), "napl did not install this harness here");
            continue;
        };
        let left = undo(root, held, &mut out);
        if !left.is_empty() {
            manifest.harnesses.insert(harness.name().to_string(), left);
        }
    }
    if manifest != before {
        remove_state(root, &mut manifest, &mut out);
    }
    if manifest.harnesses.is_empty() && manifest != before {
        let shared = std::mem::take(&mut manifest.shared);
        manifest.shared = undo(root, shared, &mut out);
    }
    if manifest == before {
        return Ok(out);
    }
    prune(root, &mut manifest);
    if manifest.harnesses.is_empty() {
        manifest.dirs.clear();
    }
    save(root, &manifest)?;
    out.note(MANIFEST_FILE);
    let records = root.join(".napl");
    if manifest.is_empty() && manifest.workspace_created && holds_no_file(&records) {
        std::fs::remove_dir_all(&records).map_err(|cause| crate::disk::io(&records, &cause))?;
    }
    Ok(out)
}
