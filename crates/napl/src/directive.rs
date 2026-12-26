//! Body directive blocks: `directiveVersion 1`.
//!
//! A prompt body may pin exact corners next to the prose that sharpens them with
//! `::: test` blocks. Recognizing them is part of the identity contract: text an
//! older binary read as inert prose can be a compile error here, which is why
//! this recognition rides a CONTRACT_VERSION bump. The block content is an exact
//! value grammar that maps 1:1 onto canonical JSON, so two binaries cannot
//! disagree on a value. Extraction is a pure function of the normalized body
//! bytes and the directive version: the same bytes always yield the same cases.

use serde_json::{Map, Value};
use unicode_normalization::UnicodeNormalization;

use crate::error::{error, CompilerError, OutcomeCode, Result};

/// The docs-family directive names the language owns outright.
pub const DOCS_DIRECTIVES: [&str; 4] = ["docs", "example", "note", "warning"];

/// The prefix that opens the extension namespace: carried verbatim, never
/// validated, a renderer's private experiment.
pub const EXTENSION_PREFIX: &str = "x-";

/// True for a directive name the docs family owns, including the extension
/// namespace.
pub fn is_docs_directive(name: &str) -> bool {
    DOCS_DIRECTIVES.contains(&name) || name.starts_with(EXTENSION_PREFIX)
}

/// One top-level docs fence, the display payload a renderer is served.
///
/// `line_start` and `line_end` are PHYSICAL prompt-body lines, 1-based and
/// inclusive: docs fences are cut out of the semantic body, so they have no
/// semantic coordinate of their own. `anchor` is the semantic line the fence
/// follows, which is how a payload finds the section it sits in, and is zero for
/// a fence standing before any semantic line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocsFence {
    pub directive: String,
    pub attrs: Value,
    pub line_start: u32,
    pub line_end: u32,
    pub body: String,
    pub anchor: u32,
}

/// A prompt body split into the semantic bytes every identity derivation
/// consumes and the display payloads that were cut out of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodySplit {
    pub semantic: String,
    pub docs: Vec<DocsFence>,
    /// The physical body line each semantic line was, in semantic order.
    pub kept: Vec<u32>,
}

/// One directive case, with its block range in body-normalized 1-based inclusive
/// lines. `given` is `null` when the block omits it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectiveCase {
    pub name: String,
    pub given: Value,
    pub expect: Value,
    pub line_start: u32,
    pub line_end: u32,
}

/// A candidate diagnostic, ranked by the precedence the grammar pins.
struct Diag {
    rank: u8,
    line: u32,
    msg: String,
}

/// The precedence ranks, lowest number wins:
/// 1 unclosed, 2 unknown name, 3 nested, 4 grammar, 5 name, 6 expect, 7 duplicate.
fn worst(diags: Vec<Diag>) -> Option<Diag> {
    diags
        .into_iter()
        .min_by(|a, b| (a.rank, a.line).cmp(&(b.rank, b.line)))
}

fn compile_error(diag: &Diag) -> CompilerError {
    error(
        OutcomeCode::MappingIntegrity,
        format!("body line {}: {}", diag.line, diag.msg),
    )
}

/// A normalized line of the body with its 1-based number, its leading-space
/// indent, and the text with that indent stripped.
struct Line {
    no: u32,
    indent: usize,
    text: String,
}

/// Extract every `::: test` case from a normalized body, or the highest
/// precedence compile error naming the exact body line.
pub fn extract_cases(normalized_body: &str) -> Result<Vec<DirectiveCase>> {
    cases_of(normalized_body).map_err(|diag| compile_error(&diag))
}

fn cases_of(normalized_body: &str) -> std::result::Result<Vec<DirectiveCase>, Diag> {
    let lines: Vec<&str> = normalized_body.lines().collect();
    let mut diags: Vec<Diag> = Vec::new();
    let mut cases: Vec<DirectiveCase> = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let lineno = (i + 1) as u32;
        let line = lines[i];
        let Some(rest) = line.strip_prefix(":::") else {
            i += 1;
            continue;
        };
        if rest.is_empty() {
            diags.push(Diag {
                rank: 2,
                line: lineno,
                msg: "closer `:::` has no matching `::: test` opener".into(),
            });
            i += 1;
            continue;
        }
        if rest != " test" {
            diags.push(Diag {
                rank: 2,
                line: lineno,
                msg: format!("unknown directive opener {line:?}; only `::: test` is defined"),
            });
            i += 1;
            continue;
        }
        let opener = lineno;
        let mut j = i + 1;
        let mut nested: Option<u32> = None;
        let mut content: Vec<(u32, &str)> = Vec::new();
        let mut closed_at: Option<u32> = None;
        while j < lines.len() {
            let l = lines[j];
            if l == ":::" {
                closed_at = Some((j + 1) as u32);
                break;
            }
            if l.starts_with(":::") {
                if nested.is_none() {
                    nested = Some((j + 1) as u32);
                }
            } else {
                content.push(((j + 1) as u32, l));
            }
            j += 1;
        }
        let Some(closer) = closed_at else {
            diags.push(Diag {
                rank: 1,
                line: opener,
                msg: "`::: test` block is never closed by a `:::` line".into(),
            });
            break;
        };
        if let Some(nested_line) = nested {
            diags.push(Diag {
                rank: 3,
                line: nested_line,
                msg: "a `:::` opener is nested inside a `::: test` block".into(),
            });
            i = closer as usize;
            continue;
        }
        match parse_case(&content, opener, closer) {
            Ok(case) => cases.push(case),
            Err(diag) => diags.push(diag),
        }
        i = closer as usize;
    }
    if let Some(diag) = worst(diags) {
        return Err(diag);
    }
    Ok(cases)
}

/// Extract the cases and prove no case name collides, across the frontmatter
/// `tests:` names and the body cases, after NFC normalization and whitespace
/// trim. A duplicate is the lowest precedence compile error.
pub fn extract_validated(
    normalized_body: &str,
    frontmatter_names: &[String],
) -> Result<Vec<DirectiveCase>> {
    validated(normalized_body, frontmatter_names).map_err(|diag| compile_error(&diag))
}

/// [`extract_validated`] over a split body, with a failure naming the physical
/// body line, the one an editor counts, rather than the semantic one.
pub fn extract_from_split(
    split: &BodySplit,
    frontmatter_names: &[String],
) -> Result<Vec<DirectiveCase>> {
    validated(&split.semantic, frontmatter_names).map_err(|mut diag| {
        if let Some(physical) = split.kept.get((diag.line as usize).wrapping_sub(1)) {
            diag.line = *physical;
        }
        compile_error(&diag)
    })
}

fn validated(
    normalized_body: &str,
    frontmatter_names: &[String],
) -> std::result::Result<Vec<DirectiveCase>, Diag> {
    let cases = cases_of(normalized_body)?;
    let mut seen: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    for name in frontmatter_names {
        seen.entry(normalize_case_name(name)).or_insert(0);
    }
    for case in &cases {
        let key = normalize_case_name(&case.name);
        if seen.contains_key(&key) {
            return Err(Diag {
                rank: 7,
                line: case.line_start,
                msg: format!("duplicate case name {:?} within the module", case.name),
            });
        }
        seen.insert(key, case.line_start);
    }
    Ok(cases)
}

/// The comparison key for a case name: NFC normalized and whitespace trimmed.
pub fn normalize_case_name(name: &str) -> String {
    name.trim().nfc().collect::<String>()
}

/// Parse a single inline value in the directive value grammar (a scalar or a
/// flow mapping or sequence), returning `None` when it is not well-formed. Used
/// to read the `given`/`expect` flow values of frontmatter `tests:` cases with
/// the same grammar the body directives use.
pub fn parse_inline_value(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    parse_flow_full(trimmed, 0).ok()
}

fn parse_case(content: &[(u32, &str)], opener: u32, closer: u32) -> std::result::Result<DirectiveCase, Diag> {
    let mut ls: Vec<Line> = Vec::new();
    for (no, text) in content {
        if text.trim().is_empty() {
            continue;
        }
        let indent = leading_spaces(text, *no)?;
        ls.push(Line {
            no: *no,
            indent,
            text: text[indent..].to_string(),
        });
    }
    if ls.is_empty() {
        return Err(Diag {
            rank: 4,
            line: opener,
            msg: "`::: test` block has no case mapping".into(),
        });
    }
    let value = parse_block(&ls, 0)?;
    let obj = value.as_object().ok_or(Diag {
        rank: 4,
        line: opener,
        msg: "case content is not a mapping".into(),
    })?;
    let mut diags: Vec<Diag> = Vec::new();
    for key in obj.keys() {
        if key != "name" && key != "given" && key != "expect" {
            diags.push(Diag {
                rank: 4,
                line: opener,
                msg: format!("case mapping has an unknown key {key:?}"),
            });
        }
    }
    let name = match obj.get("name") {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(_) => {
            diags.push(Diag {
                rank: 5,
                line: opener,
                msg: "case `name` must be a non-empty single-line string".into(),
            });
            None
        }
        None => {
            diags.push(Diag {
                rank: 5,
                line: opener,
                msg: "case is missing its `name`".into(),
            });
            None
        }
    };
    let expect = match obj.get("expect") {
        Some(v @ Value::Object(_)) => Some(v.clone()),
        Some(_) => {
            diags.push(Diag {
                rank: 4,
                line: opener,
                msg: "case `expect` must be a mapping".into(),
            });
            None
        }
        None => {
            diags.push(Diag {
                rank: 6,
                line: opener,
                msg: "case is missing its `expect`".into(),
            });
            None
        }
    };
    let given = match obj.get("given") {
        Some(v @ Value::Object(_)) => v.clone(),
        None => Value::Null,
        Some(_) => {
            diags.push(Diag {
                rank: 4,
                line: opener,
                msg: "case `given` must be a mapping".into(),
            });
            Value::Null
        }
    };
    if let Some(diag) = worst(diags) {
        return Err(diag);
    }
    Ok(DirectiveCase {
        name: name.expect("name is present when no diagnostic outranks it"),
        given,
        expect: expect.expect("expect is present when no diagnostic outranks it"),
        line_start: opener,
        line_end: closer,
    })
}

fn leading_spaces(text: &str, no: u32) -> std::result::Result<usize, Diag> {
    let mut count = 0usize;
    for ch in text.chars() {
        match ch {
            ' ' => count += 1,
            '\t' => {
                return Err(Diag {
                    rank: 4,
                    line: no,
                    msg: "indentation uses a tab; the grammar indents by two spaces".into(),
                })
            }
            _ => break,
        }
    }
    Ok(count)
}

fn parse_block(lines: &[Line], base: usize) -> std::result::Result<Value, Diag> {
    let first = &lines[0];
    if first.indent != base {
        return Err(Diag {
            rank: 4,
            line: first.no,
            msg: "unexpected indentation".into(),
        });
    }
    if first.text == "-" || first.text.starts_with("- ") {
        parse_seq(lines, base)
    } else {
        parse_map(lines, base)
    }
}

fn parse_map(lines: &[Line], base: usize) -> std::result::Result<Value, Diag> {
    let mut map = Map::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line = &lines[i];
        if line.indent != base {
            return Err(Diag {
                rank: 4,
                line: line.no,
                msg: "unexpected indentation in mapping".into(),
            });
        }
        let colon = line.text.find(':').ok_or(Diag {
            rank: 4,
            line: line.no,
            msg: "mapping entry has no `:`".into(),
        })?;
        let key = line.text[..colon].trim().to_string();
        if key.is_empty() {
            return Err(Diag {
                rank: 4,
                line: line.no,
                msg: "mapping key is empty".into(),
            });
        }
        if map.contains_key(&key) {
            return Err(Diag {
                rank: 4,
                line: line.no,
                msg: format!("duplicate mapping key {key:?}"),
            });
        }
        let rest = line.text[colon + 1..].trim();
        if rest.is_empty() {
            let mut k = i + 1;
            while k < lines.len() && lines[k].indent > base {
                k += 1;
            }
            let sub = &lines[i + 1..k];
            if sub.is_empty() {
                return Err(Diag {
                    rank: 4,
                    line: line.no,
                    msg: format!("key {key:?} has no value"),
                });
            }
            if sub[0].indent != base + 2 {
                return Err(Diag {
                    rank: 4,
                    line: sub[0].no,
                    msg: "a block value must indent by exactly two spaces".into(),
                });
            }
            map.insert(key, parse_block(sub, base + 2)?);
            i = k;
        } else {
            map.insert(key, parse_flow_full(rest, line.no)?);
            i += 1;
        }
    }
    Ok(Value::Object(map))
}

fn parse_seq(lines: &[Line], base: usize) -> std::result::Result<Value, Diag> {
    let mut arr: Vec<Value> = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line = &lines[i];
        if line.indent != base {
            return Err(Diag {
                rank: 4,
                line: line.no,
                msg: "unexpected indentation in sequence".into(),
            });
        }
        if line.text != "-" && !line.text.starts_with("- ") {
            return Err(Diag {
                rank: 4,
                line: line.no,
                msg: "sequence entry does not begin with `- `".into(),
            });
        }
        let rest = if line.text == "-" {
            ""
        } else {
            line.text[2..].trim()
        };
        if rest.is_empty() {
            let mut k = i + 1;
            while k < lines.len() && lines[k].indent > base {
                k += 1;
            }
            let sub = &lines[i + 1..k];
            if sub.is_empty() {
                return Err(Diag {
                    rank: 4,
                    line: line.no,
                    msg: "sequence entry has no value".into(),
                });
            }
            if sub[0].indent != base + 2 {
                return Err(Diag {
                    rank: 4,
                    line: sub[0].no,
                    msg: "a block value must indent by exactly two spaces".into(),
                });
            }
            arr.push(parse_block(sub, base + 2)?);
            i = k;
        } else {
            arr.push(parse_flow_full(rest, line.no)?);
            i += 1;
        }
    }
    Ok(Value::Array(arr))
}

fn parse_flow_full(text: &str, no: u32) -> std::result::Result<Value, Diag> {
    let chars: Vec<char> = text.chars().collect();
    let (value, pos) = parse_flow(&chars, 0, no)?;
    let mut end = pos;
    while end < chars.len() && chars[end] == ' ' {
        end += 1;
    }
    if end != chars.len() {
        return Err(Diag {
            rank: 4,
            line: no,
            msg: "trailing content after a value".into(),
        });
    }
    Ok(value)
}

fn parse_flow(chars: &[char], mut pos: usize, no: u32) -> std::result::Result<(Value, usize), Diag> {
    while pos < chars.len() && chars[pos] == ' ' {
        pos += 1;
    }
    if pos >= chars.len() {
        return Err(Diag {
            rank: 4,
            line: no,
            msg: "expected a value".into(),
        });
    }
    match chars[pos] {
        '{' => parse_flow_map(chars, pos + 1, no),
        '[' => parse_flow_seq(chars, pos + 1, no),
        '"' => parse_quoted(chars, pos, no),
        _ => parse_plain(chars, pos, no),
    }
}

fn parse_flow_map(chars: &[char], mut pos: usize, no: u32) -> std::result::Result<(Value, usize), Diag> {
    let mut map = Map::new();
    loop {
        while pos < chars.len() && chars[pos] == ' ' {
            pos += 1;
        }
        if pos >= chars.len() {
            return Err(Diag { rank: 4, line: no, msg: "unterminated flow mapping".into() });
        }
        if chars[pos] == '}' {
            return Ok((Value::Object(map), pos + 1));
        }
        let (key, next) = parse_flow_key(chars, pos, no)?;
        pos = next;
        while pos < chars.len() && chars[pos] == ' ' {
            pos += 1;
        }
        if pos >= chars.len() || chars[pos] != ':' {
            return Err(Diag { rank: 4, line: no, msg: "flow mapping entry has no `:`".into() });
        }
        pos += 1;
        let (value, next) = parse_flow(chars, pos, no)?;
        pos = next;
        if map.contains_key(&key) {
            return Err(Diag { rank: 4, line: no, msg: format!("duplicate mapping key {key:?}") });
        }
        map.insert(key, value);
        while pos < chars.len() && chars[pos] == ' ' {
            pos += 1;
        }
        if pos >= chars.len() {
            return Err(Diag { rank: 4, line: no, msg: "unterminated flow mapping".into() });
        }
        match chars[pos] {
            ',' => pos += 1,
            '}' => return Ok((Value::Object(map), pos + 1)),
            _ => return Err(Diag { rank: 4, line: no, msg: "expected `,` or `}` in flow mapping".into() }),
        }
    }
}

fn parse_flow_seq(chars: &[char], mut pos: usize, no: u32) -> std::result::Result<(Value, usize), Diag> {
    let mut arr: Vec<Value> = Vec::new();
    loop {
        while pos < chars.len() && chars[pos] == ' ' {
            pos += 1;
        }
        if pos >= chars.len() {
            return Err(Diag { rank: 4, line: no, msg: "unterminated flow sequence".into() });
        }
        if chars[pos] == ']' {
            return Ok((Value::Array(arr), pos + 1));
        }
        let (value, next) = parse_flow(chars, pos, no)?;
        arr.push(value);
        pos = next;
        while pos < chars.len() && chars[pos] == ' ' {
            pos += 1;
        }
        if pos >= chars.len() {
            return Err(Diag { rank: 4, line: no, msg: "unterminated flow sequence".into() });
        }
        match chars[pos] {
            ',' => pos += 1,
            ']' => return Ok((Value::Array(arr), pos + 1)),
            _ => return Err(Diag { rank: 4, line: no, msg: "expected `,` or `]` in flow sequence".into() }),
        }
    }
}

fn parse_flow_key(chars: &[char], pos: usize, no: u32) -> std::result::Result<(String, usize), Diag> {
    if pos < chars.len() && chars[pos] == '"' {
        let (value, next) = parse_quoted(chars, pos, no)?;
        match value {
            Value::String(s) => Ok((s, next)),
            _ => Err(Diag { rank: 4, line: no, msg: "flow mapping key is not a string".into() }),
        }
    } else {
        let mut end = pos;
        while end < chars.len() && !matches!(chars[end], ':' | ',' | '{' | '}' | '[' | ']' | '#') {
            end += 1;
        }
        let key: String = chars[pos..end].iter().collect();
        let key = key.trim().to_string();
        if key.is_empty() {
            return Err(Diag { rank: 4, line: no, msg: "flow mapping key is empty".into() });
        }
        Ok((key, end))
    }
}

fn parse_quoted(chars: &[char], pos: usize, no: u32) -> std::result::Result<(Value, usize), Diag> {
    let mut end = pos + 1;
    while end < chars.len() {
        match chars[end] {
            '\\' => end += 2,
            '"' => {
                end += 1;
                let raw: String = chars[pos..end].iter().collect();
                let decoded: String = serde_json::from_str(&raw).map_err(|_| Diag {
                    rank: 4,
                    line: no,
                    msg: "string is not valid JSON with JSON escapes".into(),
                })?;
                return Ok((Value::String(decoded), end));
            }
            _ => end += 1,
        }
    }
    Err(Diag { rank: 4, line: no, msg: "unterminated string".into() })
}

fn parse_plain(chars: &[char], pos: usize, no: u32) -> std::result::Result<(Value, usize), Diag> {
    let mut end = pos;
    while end < chars.len() && !matches!(chars[end], ',' | '{' | '}' | '[' | ']' | ':' | '#') {
        end += 1;
    }
    let token: String = chars[pos..end].iter().collect();
    let token = token.trim().to_string();
    if token.is_empty() {
        return Err(Diag { rank: 4, line: no, msg: "empty scalar".into() });
    }
    let value = classify_scalar(&token);
    Ok((value, end))
}

fn classify_scalar(token: &str) -> Value {
    match token {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        "null" => Value::Null,
        _ => match serde_json::from_str::<Value>(token) {
            Ok(v) if v.is_number() => v,
            _ => Value::String(token.to_string()),
        },
    }
}

/// One open fence on the parser's stack.
struct Frame {
    name: String,
    attrs: Value,
    count: usize,
    line: u32,
}

/// Split a normalized prompt body into its semantic bytes and its docs payloads.
///
/// Docs fences are display content, not contract: the semantic body is the body
/// with every top-level docs-family fence removed, and that is the byte string
/// inputKey, attribution prompt hashes, and every freshness derivation consume. A
/// prompt whose only change is inside a docs fence therefore produces the same
/// semantic body, the same key, and the same endpoints.
///
/// Fence lines are unambiguous by shape: an opening line names its directive, a
/// closing line is bare colons. A closing line of N colons closes the innermost
/// open fence whose opening count is at most N, and fences opened above it close
/// with it. Code blocks suspend the stack, both fenced and indented, so a block
/// may show `:::` lines freely. Only top-level fences carry payloads; an inner
/// fence rides verbatim inside the outer body, unparsed.
///
/// An unclosed fence is refused naming its opening line. Where that strictness
/// trips differs by fence kind: a heading inside an open example fence refuses on
/// sight, while inside an open prose fence, docs, note, or warning, it is prose
/// and the refusal waits for the end of the body, which is where a prose fence
/// provably cannot close.
pub fn split_docs(normalized_body: &str) -> Result<BodySplit> {
    split_body(normalized_body).map_err(|diag| compile_error(&diag))
}

fn split_body(body: &str) -> std::result::Result<BodySplit, Diag> {
    let lines: Vec<&str> = body.lines().collect();
    let mut removed: Vec<bool> = vec![false; lines.len()];
    let mut docs: Vec<DocsFence> = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut code: Option<(char, usize)> = None;
    let mut i = 0usize;
    while i < lines.len() {
        let raw = lines[i];
        let lineno = (i + 1) as u32;
        let indent = raw.chars().take_while(|c| *c == ' ').count();
        let trimmed = &raw[indent.min(raw.len())..];
        if let Some((open_char, open_len)) = code {
            if let Some((fence_char, fence_len, info)) = code_fence(trimmed) {
                if fence_char == open_char && fence_len >= open_len && info.is_empty() {
                    code = None;
                }
            }
            i += 1;
            continue;
        }
        if indent >= 4 {
            i += 1;
            continue;
        }
        if let Some((fence_char, fence_len, _)) = code_fence(trimmed) {
            code = Some((fence_char, fence_len));
            i += 1;
            continue;
        }
        if let Some(frame) = stack.last() {
            if section_heading(trimmed) && !holds_prose(&frame.name) {
                return Err(Diag {
                    rank: 1,
                    line: frame.line,
                    msg: format!(
                        "the `{}` fence opened here is never closed before the section ends",
                        frame.name
                    ),
                });
            }
        }
        let Some((count, rest)) = colon_run(trimmed) else {
            i += 1;
            continue;
        };
        if rest.trim().is_empty() {
            let Some(matched) = stack.iter().rposition(|frame| frame.count <= count) else {
                return Err(Diag {
                    rank: 2,
                    line: lineno,
                    msg: "closer `:::` has no matching directive opener".into(),
                });
            };
            let closing: Vec<Frame> = stack.split_off(matched);
            let frame = closing
                .into_iter()
                .next()
                .expect("the split always yields the matched frame");
            if stack.is_empty() && is_docs_directive(&frame.name) {
                for line in removed.iter_mut().take(i + 1).skip(frame.line as usize - 1) {
                    *line = true;
                }
                let opener = frame.line as usize - 1;
                let standalone = opener == 0
                    || removed[opener - 1]
                    || lines[opener - 1].trim().is_empty();
                if standalone {
                    let mut after = i + 1;
                    while after < lines.len() && lines[after].trim().is_empty() {
                        removed[after] = true;
                        after += 1;
                    }
                }
                docs.push(DocsFence {
                    directive: frame.name,
                    attrs: frame.attrs,
                    line_start: frame.line,
                    line_end: lineno,
                    body: fence_body(&lines[frame.line as usize..i]),
                    anchor: 0,
                });
            }
            i += 1;
            continue;
        }
        let top = stack.is_empty();
        if top && raw == "::: test" {
            let mut j = i + 1;
            while j < lines.len() && lines[j] != ":::" {
                j += 1;
            }
            i = if j < lines.len() { j + 1 } else { lines.len() };
            continue;
        }
        let parsed = parse_opener(rest, lineno);
        if !top {
            let Ok((name, _)) = parsed else {
                i += 1;
                continue;
            };
            let open = stack.last().expect("a line below the top always has an open frame");
            return Err(Diag {
                rank: 3,
                line: lineno,
                msg: format!(
                    "the `{name}` fence opened here nests inside the `{}` fence opened at body line {}, and directive fences do not nest",
                    open.name, open.line
                ),
            });
        }
        let (name, attrs) = parsed?;
        if !is_docs_directive(&name) {
            return Err(Diag {
                rank: 2,
                line: lineno,
                msg: format!(
                    "unknown directive opener {raw:?}; only `::: test` and the docs family are defined"
                ),
            });
        }
        stack.push(Frame { name, attrs, count, line: lineno });
        i += 1;
    }
    if let Some(frame) = stack.last() {
        return Err(Diag {
            rank: 1,
            line: frame.line,
            msg: format!(
                "the `{}` fence opened here is never closed before the section ends",
                frame.name
            ),
        });
    }
    let kept: Vec<&str> = lines
        .iter()
        .enumerate()
        .filter(|(index, _)| !removed[*index])
        .map(|(_, line)| *line)
        .collect();
    let semantic = crate::source::normalize_body(&kept.join("\n"));
    let mut seen = 0u32;
    let mut anchors: Vec<u32> = Vec::with_capacity(lines.len() + 1);
    anchors.push(0);
    for (index, _) in lines.iter().enumerate() {
        if !removed[index] {
            seen += 1;
        }
        anchors.push(seen);
    }
    let semantic_lines = semantic.lines().count() as u32;
    for fence in &mut docs {
        fence.anchor = anchors[fence.line_start as usize - 1].min(semantic_lines);
    }
    let physical: Vec<u32> = (1..=lines.len() as u32)
        .filter(|line| !removed[*line as usize - 1])
        .take(semantic_lines as usize)
        .collect();
    Ok(BodySplit {
        semantic,
        docs,
        kept: physical,
    })
}

/// The verbatim body of one fence: every line between the opener and the closer,
/// inner fences included exactly as written.
fn fence_body(lines: &[&str]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// A markdown code fence: its character, its length, and its info string.
fn code_fence(text: &str) -> Option<(char, usize, &str)> {
    let fence_char = text.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let len = text.chars().take_while(|c| *c == fence_char).count();
    if len < 3 {
        return None;
    }
    let info = text[len..].trim();
    if fence_char == '`' && info.contains('`') {
        return None;
    }
    Some((fence_char, len, info))
}

/// True for the heading that ends a section, which is where an open fence that
/// holds no prose has run out of room.
fn section_heading(text: &str) -> bool {
    text.starts_with("# ") || text.starts_with("## ")
}

/// True for the prose fences, docs, note, and warning, the family whose whole
/// purpose is prose, and where a heading is therefore a heading rather than the
/// proof that a fence was left open.
///
/// Where strictness trips differs by fence kind. A `# ` or `## ` line inside an
/// open example or test fence still refuses immediately, because nothing but
/// directive content belongs there. Inside an open prose fence the same line is
/// markdown the document renders, so the unclosed refusal fires where the fence
/// provably cannot close: at the end of the body, naming the opening line.
fn holds_prose(name: &str) -> bool {
    matches!(name, "docs" | "note" | "warning")
}

/// The leading colon run of a fence line and the text after it.
fn colon_run(text: &str) -> Option<(usize, &str)> {
    let count = text.chars().take_while(|c| *c == ':').count();
    if count < 3 {
        return None;
    }
    Some((count, &text[count..]))
}

/// Parse an opening fence line's directive name and attributes.
fn parse_opener(rest: &str, line: u32) -> std::result::Result<(String, Value), Diag> {
    let text = rest.trim_start_matches(' ');
    let name_len = text
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .count();
    let name = &text[..name_len];
    let invalid = |msg: String| Diag { rank: 2, line, msg };
    if name.is_empty()
        || !name.starts_with(|c: char| c.is_ascii_alphanumeric())
        || name.ends_with('-')
        || name.ends_with('_')
    {
        return Err(invalid(format!(
            "directive name {name:?} is not a name: alphanumeric plus `-` and `_`, never ending in `-` or `_`"
        )));
    }
    let after = text[name_len..].trim();
    let attrs = if after.is_empty() {
        Value::Object(Map::new())
    } else if after.starts_with('{') && after.ends_with('}') {
        parse_attributes(&after[1..after.len() - 1], line)?
    } else {
        return Err(invalid(format!(
            "directive opener carries {after:?} where only an HTML-like `{{...}}` attribute block is allowed"
        )));
    };
    Ok((name.to_string(), attrs))
}

/// Parse an HTML-like attribute block: `{a}`, `{a=b}`, `{a="b"}`, and `{a='b'}`
/// are equivalent, `.class` shorthands accumulate, and a later `#id` overrides an
/// earlier one.
fn parse_attributes(text: &str, line: u32) -> std::result::Result<Value, Diag> {
    let chars: Vec<char> = text.chars().collect();
    let mut map = Map::new();
    let mut classes: Vec<String> = Vec::new();
    let mut pos = 0usize;
    let malformed = |msg: &str| Diag { rank: 2, line, msg: msg.to_string() };
    while pos < chars.len() {
        if chars[pos].is_whitespace() {
            pos += 1;
            continue;
        }
        if chars[pos] == '.' || chars[pos] == '#' {
            let kind = chars[pos];
            pos += 1;
            let start = pos;
            while pos < chars.len() && !chars[pos].is_whitespace() {
                pos += 1;
            }
            let value: String = chars[start..pos].iter().collect();
            if value.is_empty() {
                return Err(malformed("attribute shorthand carries no value"));
            }
            if kind == '.' {
                classes.push(value);
            } else {
                map.insert("id".to_string(), Value::String(value));
            }
            continue;
        }
        let start = pos;
        while pos < chars.len() && !chars[pos].is_whitespace() && chars[pos] != '=' {
            pos += 1;
        }
        let key: String = chars[start..pos].iter().collect();
        if key.is_empty() {
            return Err(malformed("attribute name is empty"));
        }
        if pos >= chars.len() || chars[pos] != '=' {
            map.insert(key, Value::String(String::new()));
            continue;
        }
        pos += 1;
        let value = if pos < chars.len() && (chars[pos] == '"' || chars[pos] == '\'') {
            let quote = chars[pos];
            pos += 1;
            let start = pos;
            while pos < chars.len() && chars[pos] != quote {
                pos += 1;
            }
            if pos >= chars.len() {
                return Err(malformed("attribute value is not closed by its quote"));
            }
            let value: String = chars[start..pos].iter().collect();
            pos += 1;
            value
        } else {
            let start = pos;
            while pos < chars.len() && !chars[pos].is_whitespace() {
                pos += 1;
            }
            chars[start..pos].iter().collect()
        };
        map.insert(key, Value::String(value));
    }
    if !classes.is_empty() {
        map.insert("class".to_string(), Value::String(classes.join(" ")));
    }
    Ok(Value::Object(map))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_scalar_preserves_an_embedded_double_quote() {
        let body = "::: test\nname: quote case\nexpect: { note: ab\"cd }\n:::";
        let cases = extract_cases(body).expect("the block parses");
        assert_eq!(cases.len(), 1);
        assert_eq!(cases[0].expect["note"], serde_json::json!("ab\"cd"));
    }

    #[test]
    fn a_block_reports_the_rank_four_grammar_error_over_a_missing_expect() {
        let body = "::: test\nname: both wrong\ngiven: 5\n:::";
        let err = extract_cases(body).expect_err("the block is invalid");
        assert!(
            err.detail.contains("given"),
            "reports the rank-4 given grammar error: {}",
            err.detail
        );
        assert!(
            !err.detail.contains("expect"),
            "not the rank-6 missing-expect error: {}",
            err.detail
        );
    }
}
