//! `napl check`: dry validation of an on-disk prompt file before `add`.
//!
//! It reuses the reader `add` uses, so passing here means the prompt parses
//! there: frontmatter shape and the module-name rules of the napl contract, body
//! normalization, the `::: test` directive grammar including canonical JSON in
//! `given` and `expect`, and case-name uniqueness across frontmatter and body.
//! Findings are canonical JSON on stdout, each naming the file, the line, and
//! what failed. The store is never opened, nothing stages, and no clock or
//! randomness is read, so the same bytes always produce the same findings.
//!
//! Passing says the prompt parses. It says nothing about outcomes that depend on
//! a candidate, an attribution map, or placement, and its wording never implies
//! otherwise.
//!
//! It teaches while it refuses. The finding for a missing opening frontmatter
//! fence embeds a complete minimal valid prompt inline, so the first error a cold
//! user sees contains the whole grammar they were missing, and a checked file
//! whose name lacks the `.napl` extension is told that discovery will never find
//! it, naming the extension, whatever else is valid about its content.
//!
//! `--lines` prints the lines claims count by: each semantic body line with the
//! number `promptLines` uses and the line it sits on in the file.
//!
//! A line the redaction rules take for a secret, a private key or a denied word
//! is a `secret-in-spec` warning, which changes neither `valid` nor the exit
//! code, and no output quotes it. An entry of `allowInSpec` takes the warning
//! away, not the veil.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::canon::canonical_bytes;
use crate::cli::{has_switch, positional, resolve_workspace, CliResult};
use crate::error::Result;
use crate::kinds::ModuleKind;
use crate::lines::BodyLines;
use crate::scrub::{
    spec_config, spec_finding, spec_hits, unallowed_hits, unix_text, unread_finding, veiled,
    SpecHit,
};
use crate::source::{name_faults, parse_source, MINIMAL_PROMPT, SOURCE_EXTENSION};

/// The findings schema version. Bumped only when the shape changes.
pub const CHECK_VERSION: u32 = 1;

pub(crate) fn run_check(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let given = match positional(args, 1) {
        Ok(path) => path,
        Err(_) => return Ok(usage("napl check needs the path of a prompt file")),
    };
    let path = PathBuf::from(&given);
    let absolute = if path.is_absolute() {
        path
    } else {
        cwd.join(&path)
    };
    let text = match std::fs::read_to_string(&absolute) {
        Ok(text) => text,
        Err(err) => return Ok(usage(&format!("{given}: {err}"))),
    };

    let file = displayed_path(cwd, args, &absolute, &given);
    let parsed = parse_source(&file, &text);
    let kind = parsed.as_ref().map(|source| source.kind);
    let mut findings: Vec<Value> = match &parsed {
        Ok(_) => Vec::new(),
        Err(err) => vec![finding(&file, &text, &err.detail)],
    };
    let grammar = module_grammar_findings(&file, &text);
    findings.extend(name_findings(&file, &text, &grammar));
    findings.extend(grammar);
    if let Some(naming) = extension_finding(&file, &absolute) {
        findings.push(naming);
    }
    let workspace = resolve_workspace(cwd, args).unwrap_or_else(|_| cwd.to_path_buf());
    let (config, unread) = spec_config(&workspace);
    let unified = unix_text(text.as_bytes());
    let hits = spec_hits(&unified, &config);
    for found in &mut findings {
        if let Some(detail) = found["detail"].as_str() {
            found["detail"] = json!(veiled(detail.to_string(), &hits));
        }
    }
    let valid = findings.is_empty();
    let exit_code = if valid { 0 } else { 1 };
    findings.extend(unallowed_hits(&file, &unified, &config).iter().map(|hit| {
        let mut warning = spec_finding(&file, hit, "warn");
        warning["file"] = json!(file);
        warning
    }));
    if unread {
        findings.push(unread_finding());
    }
    let mut payload = json!({
        "checkVersion": CHECK_VERSION,
        "contractVersion": crate::version::CONTRACT_VERSION,
        "file": file,
        "findings": findings,
        "valid": valid,
    });
    if let Ok(kind @ (ModuleKind::Anchored | ModuleKind::Spec)) = kind {
        payload["kind"] = json!(kind.as_str());
    }
    if let (true, Ok(source)) = (has_switch(args, "--lines"), &parsed) {
        payload["lines"] = claim_lines(&text, &source.normalized_body, &hits);
    }
    Ok(CliResult {
        stdout: canonical_bytes(&payload),
        exit_code,
    })
}

/// The semantic body as attribution counts it, each line beside its file line.
fn claim_lines(text: &str, body: &str, hits: &[SpecHit]) -> Value {
    let map = BodyLines::of(text);
    body.lines()
        .zip(1u32..)
        .map(|(text, line)| {
            let file_line = map.file_line(line);
            let at = file_line as usize;
            let shown = hits
                .iter()
                .find(|hit| (hit.line..=hit.last_line).contains(&at))
                .map_or_else(
                    || text.to_string(),
                    |hit| format!("[redacted:{}]", hit.class),
                );
            json!({"fileLine": file_line, "line": line, "text": shown})
        })
        .collect()
}

/// The path a finding names: workspace-relative where a workspace contains the
/// file, so no absolute path reaches the output, and the path as given
/// otherwise.
fn displayed_path(cwd: &Path, args: &[String], absolute: &Path, given: &str) -> String {
    if let Ok(workspace) = resolve_workspace(cwd, args) {
        if let Ok(relative) = absolute.strip_prefix(&workspace) {
            return relative.to_string_lossy().replace('\\', "/");
        }
    }
    given.to_string()
}

/// One finding: the file, the file line it sits on, and what failed. The reader
/// reports the highest precedence problem it found, so a prompt with several
/// faults names the one that stops `add` first.
///
/// A refusal is also the best teaching moment there is, so one finding carries
/// more than a complaint: a file with no opening frontmatter fence is almost
/// always a file whose author has not seen the grammar at all, and the finding
/// embeds a complete minimal valid prompt inline. It is the reader's own
/// [`MINIMAL_PROMPT`], so the example passes this very command by construction and
/// cannot drift from what the reader accepts.
fn finding(file: &str, text: &str, detail: &str) -> Value {
    let stripped = detail
        .strip_prefix(&format!("{file}: "))
        .unwrap_or(detail)
        .to_string();
    let mut body = serde_json::Map::new();
    body.insert("detail".into(), json!(stripped));
    body.insert("file".into(), json!(file));
    body.insert("line".into(), json!(locate(text, &stripped)));
    if stripped.contains("missing opening frontmatter fence") {
        body.insert("example".into(), json!(MINIMAL_PROMPT));
        body.insert(
            "teaching".into(),
            json!(
                "a prompt opens with a `---` fence, carries `module`, `deps`, and `targets`, \
                 closes the fence with `---`, and then has its body. The example field is a \
                 complete minimal prompt that passes napl check as written."
            ),
        );
    }
    Value::Object(body)
}

/// The finding a file earns for its name rather than its content: without the
/// `.napl` extension, discovery never walks to it, so no module it declares will
/// ever exist however valid the bytes are.
fn extension_finding(file: &str, absolute: &Path) -> Option<Value> {
    let extension = absolute.extension().and_then(|e| e.to_str());
    if extension == Some(SOURCE_EXTENSION) {
        return None;
    }
    Some(json!({
        "detail": format!(
            "the file name does not end in .{SOURCE_EXTENSION}, so module discovery will never find it: \
             discovery walks the workspace for files with the .{SOURCE_EXTENSION} extension, and nothing \
             else registers a prompt, whatever else is valid about this file's content"
        ),
        "extension": format!(".{SOURCE_EXTENSION}"),
        "file": file,
        "line": 1,
    }))
}

/// The frontmatter keys a diagnostic can be about, each with the words a
/// diagnostic uses when it means that key. A diagnostic naming one of them is
/// located at the key's own physical line, which is where an editor's cursor has
/// to go.
const FRONTMATTER_KEYS: [(&str, [&str; 2]); 6] = [
    ("kind", ["`kind:` value", "duplicate `kind:`"]),
    ("covers", ["`covers:` belongs", "`covers:` glob"]),
    ("satisfies", ["`satisfies:` entry", "satisfies entry"]),
    ("module", ["module name", "`module:`"]),
    ("deps", ["dependency name", "`deps:`"]),
    ("targets", ["targets", "`targets:`"]),
];

/// The file line a diagnostic names, always the physical 1-based line an editor
/// counts, frontmatter included.
///
/// A directive diagnostic names a body-normalized line, which the frontmatter
/// offset turns back into a file line; a diagnostic about a frontmatter key is
/// located at that key's own line; a diagnostic quoting an offending line is
/// searched for verbatim. A diagnostic that names none of these points at the
/// file's first line, which is the only honest answer available.
fn locate(text: &str, detail: &str) -> u32 {
    if let Some(body_line) = number_after(detail, "body line ") {
        return body_offset(text) + body_line;
    }
    if let Some(snippet) = first_quoted(detail) {
        if let Some(line) = line_of(text, &snippet) {
            return line;
        }
    }
    for (key, phrases) in FRONTMATTER_KEYS {
        if phrases.iter().any(|phrase| detail.contains(phrase)) {
            if let Some(line) = frontmatter_key_line(text, key) {
                return line;
            }
        }
    }
    1
}

/// The physical 1-based line a frontmatter key sits on, counted from the top of
/// the file with the opening fence as line 1.
fn frontmatter_key_line(text: &str, key: &str) -> Option<u32> {
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    let prefix = format!("{key}:");
    let mut fences = 0usize;
    for (index, line) in unified.split('\n').enumerate() {
        if line == "---" {
            fences += 1;
            if fences == 2 {
                return None;
            }
            continue;
        }
        if fences == 1 && line.trim_start().starts_with(&prefix) {
            return Some((index + 1) as u32);
        }
    }
    None
}

/// The raw `module:` value exactly as written, with its physical line.
fn frontmatter_module_value(text: &str) -> Option<(u32, String)> {
    let line = frontmatter_key_line(text, "module")?;
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    let raw = unified.split('\n').nth((line - 1) as usize)?;
    let value = raw.trim_start().strip_prefix("module:")?;
    Some((line, value.to_string()))
}

/// Findings for a module name the frontmatter reader accepts as a string but the
/// name grammar can never carry.
///
/// Three shapes earn one: a value that is empty once trimmed, so there is no name
/// at all; a bare `[`, which is a reader writing a sequence it never closed and
/// not a name anybody meant; and a value carrying a path metacharacter or spelled
/// as a relative directory, which is a name that reads as a location. Every
/// finding reports the physical line of the `module:` key.
fn module_grammar_findings(file: &str, text: &str) -> Vec<Value> {
    let Some((line, raw)) = frontmatter_module_value(text) else {
        return Vec::new();
    };
    let name = raw.trim();
    let complain = |detail: String| {
        json!({
            "detail": detail,
            "file": file,
            "line": line,
            "rule": "module-name-grammar",
        })
    };
    if name.is_empty() {
        return vec![complain(
            "the `module:` value is empty once trimmed, so the frontmatter declares no module name; a name is any non-empty single-line scalar".to_string(),
        )];
    }
    if name == "[" || (name.starts_with('[') && !name.ends_with(']')) {
        return vec![complain(format!(
            "the `module:` value {name:?} opens a sequence it never closes, so it is not a module name; write the name as a plain or quoted scalar"
        ))];
    }
    if name == "." || name == ".." {
        return vec![complain(format!(
            "the `module:` value {name:?} is a relative directory, not a module name"
        ))];
    }
    if name.contains('/') || name.contains('\\') {
        return vec![complain(format!(
            "the `module:` value {name:?} carries a path separator, so it reads as a location rather than a module name"
        ))];
    }
    Vec::new()
}

/// Findings for the names that keep a prompt from being recorded, but for a
/// `module:` line the grammar findings already report.
fn name_findings(file: &str, text: &str, reported: &[Value]) -> Vec<Value> {
    name_faults(text)
        .into_iter()
        .filter(|fault| {
            !reported
                .iter()
                .any(|one| one["line"] == fault.line && one["rule"] == fault.rule)
        })
        .map(|fault| {
            json!({
                "detail": fault.detail,
                "file": file,
                "line": fault.line,
                "rule": fault.rule,
            })
        })
        .collect()
}

/// The count of file lines the frontmatter occupies, including both fences, so
/// body line 1 sits at `offset + 1`.
fn body_offset(text: &str) -> u32 {
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut fences = 0usize;
    for (index, line) in unified.split('\n').enumerate() {
        if line == "---" {
            fences += 1;
            if fences == 2 {
                return (index + 1) as u32;
            }
        }
    }
    0
}

fn number_after(detail: &str, marker: &str) -> Option<u32> {
    let rest = detail.split_once(marker)?.1;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// The content of the first double-quoted run in a diagnostic, which is how the
/// reader quotes an offending source line.
fn first_quoted(detail: &str) -> Option<String> {
    let open = detail.find('"')?;
    let rest = &detail[open + 1..];
    let close = rest.find('"')?;
    let inner = &rest[..close];
    if inner.is_empty() {
        return None;
    }
    Some(inner.to_string())
}

fn line_of(text: &str, snippet: &str) -> Option<u32> {
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    unified
        .split('\n')
        .position(|line| line.contains(snippet))
        .map(|index| (index + 1) as u32)
}

/// A usage refusal: canonical JSON on stderr and the pinned exit code 2. An
/// unreadable path is usage, not a finding, because there is no prompt to judge.
fn usage(detail: &str) -> CliResult {
    let payload = json!({
        "checkVersion": CHECK_VERSION,
        "contractVersion": crate::version::CONTRACT_VERSION,
        "detail": detail,
        "outcome": "check-usage",
    });
    let bytes = canonical_bytes(&payload);
    let stderr = std::io::stderr();
    let mut lock = stderr.lock();
    let _ = lock.write_all(&bytes);
    let _ = lock.flush();
    CliResult {
        stdout: Vec::new(),
        exit_code: 2,
    }
}
