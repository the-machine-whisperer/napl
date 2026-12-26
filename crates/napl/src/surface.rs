//! Recorded public surfaces, extracted syntactically with pinned tree-sitter
//! grammars.
//!
//! Extraction is sound by construction because the surface grammar is narrow: it
//! admits only constructs whose public API can be read off the syntax tree
//! without name resolution. Anything that would need resolution — a glob
//! re-export, a macro that emits `pub`, an inferred TypeScript type — is
//! rejected as `mapping-integrity` rather than approximated.
//!
//! Extraction is a pure function of the file bytes, so re-extracting from
//! committed output reproduces the recorded surface byte for byte.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use napl_store::store_hash::ObjectKind;
use serde_json::{json, Value};
use tree_sitter::{Node, Parser};

use crate::canon::json_hash;
use crate::error::{error, OutcomeCode, Result};
use crate::target::TargetDef;

/// One recorded element of a module's public API.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SurfaceItem {
    /// Sort key first: the statically visible path of the item.
    pub path: String,
    /// The syntactic category, e.g. `fn`, `struct`, `use`, `export-binding`.
    pub kind: String,
    /// The recorded declaration text, normalized to its token sequence.
    pub signature: String,
}

/// Extract the public surface of a crate rooted at `root` from its owned files.
pub fn extract_surface(
    target: &TargetDef,
    root: &str,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<Vec<SurfaceItem>> {
    let sources = collect_sources(target, root, files)?;
    let mut items = match target.name.as_str() {
        "rust" => extract_rust(&sources)?,
        _ => extract_typescript(&sources)?,
    };
    items.sort();
    items.dedup();
    Ok(items)
}

/// The canonical JSON body of a surface object.
pub fn surface_json(module: &str, target: &str, items: &[SurfaceItem]) -> Value {
    let encoded: Vec<Value> = items
        .iter()
        .map(|item| {
            json!({
                "kind": item.kind,
                "path": item.path,
                "signature": item.signature,
            })
        })
        .collect();
    json!({
        "contractVersion": crate::version::DEFINITION_CONTRACT,
        "items": encoded,
        "module": module,
        "target": target,
    })
}

/// Read a recorded surface object's items back out of its JSON body.
pub fn surface_items_from_json(value: &Value) -> Vec<SurfaceItem> {
    let mut items: Vec<SurfaceItem> = value["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|item| SurfaceItem {
            path: item["path"].as_str().unwrap_or_default().to_string(),
            kind: item["kind"].as_str().unwrap_or_default().to_string(),
            signature: item["signature"].as_str().unwrap_or_default().to_string(),
        })
        .collect();
    items.sort();
    items
}

/// The content identity of a recorded surface.
pub fn surface_hash(module: &str, target: &str, items: &[SurfaceItem]) -> String {
    json_hash(ObjectKind::Surface, &surface_json(module, target, items))
}

/// The identity of the empty surface, used for modules with no committed state.
pub fn empty_surface_hash(module: &str, target: &str) -> String {
    surface_hash(module, target, &[])
}

/// A source file paired with the module path it occupies.
struct SourceFile {
    /// Workspace-relative path, used only in diagnostics.
    path: String,
    /// The item-path prefix this file contributes, e.g. `a::b` or `util`.
    prefix: String,
    text: String,
}

/// The path prefix every file the target claims as source sits under.
///
/// It is one function because three seats have to agree on exactly which files
/// they judge: the extractor, the parse gate, and the source-language scan. It
/// joins through the canonical path grammar rather than interpolating a
/// separator, because a prompt at the workspace root has the EMPTY placement
/// root, and `format!("{root}/{dir}/")` would produce a fabricated leading
/// separator that matches nothing. A cold root-level workspace would then have
/// every one of its source files silently invisible to the gate.
fn source_prefix(target: &TargetDef, root: &str) -> String {
    format!("{}/", crate::paths::join_root(root, &target.source_dir))
}

fn collect_sources(
    target: &TargetDef,
    root: &str,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<Vec<SourceFile>> {
    let src_root = source_prefix(target, root);
    let ext = format!(".{}", target.source_extension);
    let mut out: Vec<SourceFile> = Vec::new();
    for (path, bytes) in files {
        let Some(rest) = path.strip_prefix(&src_root) else {
            continue;
        };
        let Some(stem) = rest.strip_suffix(&ext) else {
            continue;
        };
        if target.name == "rust" && (stem == "main" || stem.ends_with("/main")) {
            continue;
        }
        let text = String::from_utf8(bytes.clone()).map_err(|_| {
            error(
                OutcomeCode::MappingIntegrity,
                format!("{path}: source file is not valid UTF-8"),
            )
        })?;
        let prefix = if target.name == "rust" {
            rust_prefix(stem)
        } else {
            stem.to_string()
        };
        out.push(SourceFile {
            path: path.clone(),
            prefix,
            text,
        });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn rust_prefix(stem: &str) -> String {
    let trimmed = stem.strip_suffix("/mod").unwrap_or(stem);
    if trimmed == "lib" {
        String::new()
    } else {
        trimmed.replace('/', "::")
    }
}

/// A file the pinned grammar could not parse: which file, where the first error
/// is, and the region that is malformed.
///
/// This is the shape both the parse gate and every extracting seat answer with.
/// An extractor that returned an empty item list over bytes that do not parse
/// would publish a lie the store then pins, so the failure is loud and carries
/// the line a reader needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseFailure {
    pub path: String,
    /// One-based line of the first error node.
    pub line: u32,
    /// One-based column of the first error node.
    pub column: u32,
    /// One-based inclusive line span of the malformed region.
    pub region_start: u32,
    pub region_end: u32,
    /// The malformed region's own bytes, truncated so a payload stays readable.
    pub region: String,
}

/// How much of a malformed region a payload carries before it is truncated.
const MAX_REGION_BYTES: usize = 240;

impl ParseFailure {
    /// The one sentence a refusal states.
    pub fn detail(&self) -> String {
        format!(
            "{}: the pinned grammar reports a parse error at line {}, column {}; the malformed region is lines {}-{}",
            self.path, self.line, self.column, self.region_start, self.region_end
        )
    }

    /// The structured facts beside that sentence.
    pub fn as_json(&self) -> Value {
        json!({
            "column": self.column,
            "file": self.path,
            "line": self.line,
            "malformedRegion": {
                "lineEnd": self.region_end,
                "lineStart": self.region_start,
                "text": self.region,
            },
        })
    }
}

/// The refusal a parse failure earns under one outcome code.
///
/// The gate refuses a candidate as `invalid-candidate`; the extractor refuses a
/// recorded surface as `mapping-integrity`. The payload is identical either way,
/// because the fact is identical: these bytes do not parse, here.
pub fn parse_failure_error(
    code: OutcomeCode,
    failure: &ParseFailure,
) -> crate::error::CompilerError {
    crate::error::error_with(
        code,
        failure.detail(),
        json!({
            "parseFailure": failure.as_json(),
            "scope": "source syntax",
        }),
    )
}

/// Parse one file with a pinned grammar, or describe the first error.
fn parse_tree(
    language: &tree_sitter::Language,
    path: &str,
    text: &str,
) -> Result<std::result::Result<tree_sitter::Tree, ParseFailure>> {
    let mut parser = Parser::new();
    parser.set_language(language).map_err(|e| {
        error(
            OutcomeCode::StoreIntegrity,
            format!("pinned grammar rejected: {e}"),
        )
    })?;
    let tree = parser.parse(text.as_bytes(), None).ok_or_else(|| {
        error(
            OutcomeCode::MappingIntegrity,
            format!("{path}: parser produced no tree"),
        )
    })?;
    if !tree.root_node().has_error() {
        return Ok(Ok(tree));
    }
    let node = first_error_node(tree.root_node()).unwrap_or_else(|| tree.root_node());
    let start = node.start_position();
    let end = node.end_position();
    let raw = &text[node.byte_range()];
    let region = if raw.len() > MAX_REGION_BYTES {
        let mut cut = MAX_REGION_BYTES;
        while cut > 0 && !raw.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}...", &raw[..cut])
    } else {
        raw.to_string()
    };
    Ok(Err(ParseFailure {
        path: path.to_string(),
        line: start.row as u32 + 1,
        column: start.column as u32 + 1,
        region_start: start.row as u32 + 1,
        region_end: end.row as u32 + 1,
        region,
    }))
}

/// The first node the grammar marks erroneous or missing, in source order.
fn first_error_node(node: Node) -> Option<Node> {
    if node.is_error() || node.is_missing() {
        return Some(node);
    }
    if !node.has_error() {
        return None;
    }
    let mut cursor = node.walk();
    let children: Vec<Node> = node.children(&mut cursor).collect();
    for child in children {
        if let Some(found) = first_error_node(child) {
            return Some(found);
        }
    }
    Some(node)
}

/// The parse gate: every staged file the target claims as source must parse
/// under the target's pinned grammar.
///
/// This is syntax and nothing else, judged by the same grammar the surface
/// extractor uses, because a surface extracted from a broken tree is not a fact
/// worth recording. Everything past syntax, types, borrows, semantics, stays the
/// acceptance battery's job, and the gate says so rather than implying it judged
/// more than it did.
pub fn parse_gate(
    target: &TargetDef,
    root: &str,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<()> {
    let language: tree_sitter::Language = match target.name.as_str() {
        "rust" => tree_sitter_rust::LANGUAGE.into(),
        _ => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
    };
    for (path, bytes) in files {
        if !is_target_source(target, root, path) {
            continue;
        }
        let text = String::from_utf8(bytes.clone()).map_err(|_| {
            error(
                OutcomeCode::InvalidCandidate,
                format!("{path}: source file is not valid UTF-8"),
            )
        })?;
        if let Err(failure) = parse_tree(&language, path, &text)? {
            return Err(parse_failure_error(OutcomeCode::InvalidCandidate, &failure));
        }
    }
    Ok(())
}

/// The scope word every parse-gate payload names, so a verdict is never read
/// wider than the scan that produced it.
pub const SOURCE_SYNTAX_SCOPE: &str = "source syntax";

/// True when this path is one the target claims as source, so the gate and the
/// source-language scan agree on exactly which files they judge.
pub fn is_target_source(target: &TargetDef, root: &str, path: &str) -> bool {
    path.starts_with(&source_prefix(target, root))
        && path.ends_with(&format!(".{}", target.source_extension))
}

/// Parse one file with the target's pinned grammar and report the failure rather
/// than raising it: the seat a scan uses, where one bad file is a finding and not
/// the end of the scan.
pub fn parse_check(
    target: &TargetDef,
    path: &str,
    bytes: &[u8],
) -> Result<Option<ParseFailure>> {
    let language: tree_sitter::Language = match target.name.as_str() {
        "rust" => tree_sitter_rust::LANGUAGE.into(),
        _ => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
    };
    let Ok(text) = String::from_utf8(bytes.to_vec()) else {
        return Ok(Some(ParseFailure {
            path: path.to_string(),
            line: 1,
            column: 1,
            region_start: 1,
            region_end: 1,
            region: "the file is not valid UTF-8".to_string(),
        }));
    };
    Ok(parse_tree(&language, path, &text)?.err())
}

fn parse(language: &tree_sitter::Language, file: &SourceFile) -> Result<tree_sitter::Tree> {
    match parse_tree(language, &file.path, &file.text)? {
        Ok(tree) => Ok(tree),
        Err(failure) => Err(parse_failure_error(
            OutcomeCode::MappingIntegrity,
            &failure,
        )),
    }
}

/// The declaration text of a node, normalized to its token sequence.
///
/// Recording tokens rather than raw bytes makes the surface independent of
/// formatting and of comments: reformatting a signature must not move a
/// dependent's `inputKey`, because nothing a dependent can observe has changed.
fn text_of(node: Node, src: &str) -> String {
    token_text(node, src, node.end_byte())
}

fn token_text(node: Node, src: &str, end: usize) -> String {
    let mut tokens: Vec<String> = Vec::new();
    collect_tokens(node, src, end, &mut tokens);
    drop_trailing_separators(&mut tokens);
    tokens.join(" ")
}

/// Drop a separator that only a formatter put there.
///
/// A trailing comma before a closing delimiter is a line-wrapping artifact, and
/// nothing a dependent can observe changes when one appears. Leaving it in the
/// token stream would let `cargo fmt` move a dependent's `inputKey`.
fn drop_trailing_separators(tokens: &mut Vec<String>) {
    let mut index = 0;
    while index + 1 < tokens.len() {
        if tokens[index] == "," && matches!(tokens[index + 1].as_str(), ")" | "]" | ">" | "}") {
            tokens.remove(index);
        } else {
            index += 1;
        }
    }
}

fn collect_tokens(node: Node, src: &str, end: usize, out: &mut Vec<String>) {
    if node.start_byte() >= end {
        return;
    }
    if node.kind().contains("comment") {
        return;
    }
    if node.child_count() == 0 {
        let text = src[node.byte_range()].trim();
        if !text.is_empty() {
            out.push(text.to_string());
        }
        return;
    }
    for index in 0..node.child_count() {
        if let Some(child) = node.child(index) {
            collect_tokens(child, src, end, out);
        }
    }
}

fn normalize_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<&str>>().join(" ")
}

fn join_path(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}::{name}")
    }
}

fn extract_rust(sources: &[SourceFile]) -> Result<Vec<SurfaceItem>> {
    let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
    let mut trees: Vec<(usize, tree_sitter::Tree)> = Vec::new();
    for (index, file) in sources.iter().enumerate() {
        trees.push((index, parse(&language, file)?));
    }

    let mut declared: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (index, tree) in &trees {
        let file = &sources[*index];
        let mut names: BTreeSet<String> = BTreeSet::new();
        let mut cursor = tree.root_node().walk();
        for child in tree.root_node().named_children(&mut cursor) {
            if child.kind() == "mod_item"
                && child.child_by_field_name("body").is_none()
                && is_pub(child, &file.text)
            {
                if let Some(name) = child.child_by_field_name("name") {
                    names.insert(file.text[name.byte_range()].to_string());
                }
            }
        }
        declared.insert(file.prefix.clone(), names);
    }

    let mut reachable: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    if declared.contains_key("") {
        reachable.insert(String::new());
        queue.push_back(String::new());
    } else {
        for file in sources {
            if !file.prefix.is_empty() && !file.prefix.contains("::") && reachable.insert(file.prefix.clone()) {
                queue.push_back(file.prefix.clone());
            }
        }
    }
    while let Some(prefix) = queue.pop_front() {
        let Some(children) = declared.get(&prefix) else {
            continue;
        };
        for name in children.clone() {
            let child = join_path(&prefix, &name);
            if declared.contains_key(&child) && reachable.insert(child.clone()) {
                queue.push_back(child);
            }
        }
    }

    let mut items: Vec<SurfaceItem> = Vec::new();
    for (index, tree) in &trees {
        let file = &sources[*index];
        reject_public_macros(tree.root_node(), file)?;
        if !reachable.contains(&file.prefix) {
            continue;
        }
        walk_rust_items(tree.root_node(), file, &file.prefix, &mut items)?;
    }
    Ok(items)
}

fn reject_public_macros(node: Node, file: &SourceFile) -> Result<()> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "macro_definition" {
            let body = &file.text[child.byte_range()];
            if body
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|token| token == "pub")
            {
                return Err(error(
                    OutcomeCode::MappingIntegrity,
                    format!("{}: macro_rules! emits `pub` items", file.path),
                ));
            }
        }
        reject_public_macros(child, file)?;
    }
    Ok(())
}

fn walk_rust_items(
    parent: Node,
    file: &SourceFile,
    prefix: &str,
    items: &mut Vec<SurfaceItem>,
) -> Result<()> {
    let mut cursor = parent.walk();
    for node in parent.named_children(&mut cursor) {
        match node.kind() {
            "mod_item" => {
                if !is_pub(node, &file.text) {
                    continue;
                }
                let name = required_name(node, file)?;
                items.push(SurfaceItem {
                    path: join_path(prefix, &name),
                    kind: "mod".into(),
                    signature: format!("pub mod {name}"),
                });
                if let Some(body) = node.child_by_field_name("body") {
                    walk_rust_items(body, file, &join_path(prefix, &name), items)?;
                }
            }
            "use_declaration" => {
                if !is_pub(node, &file.text) {
                    continue;
                }
                collect_use_bindings(node, file, prefix, items)?;
            }
            "function_item" => {
                if !is_pub(node, &file.text) {
                    continue;
                }
                let name = required_name(node, file)?;
                items.push(SurfaceItem {
                    path: join_path(prefix, &name),
                    kind: "fn".into(),
                    signature: signature_without_body(node, file),
                });
            }
            "struct_item" | "union_item" => {
                if !is_pub(node, &file.text) {
                    continue;
                }
                let name = required_name(node, file)?;
                let path = join_path(prefix, &name);
                let kind = if node.kind() == "struct_item" {
                    "struct"
                } else {
                    "union"
                };
                items.push(SurfaceItem {
                    path: path.clone(),
                    kind: kind.into(),
                    signature: signature_without_body(node, file),
                });
                collect_public_fields(node, file, &path, items);
            }
            "enum_item" | "trait_item" | "const_item" | "static_item" | "type_item" => {
                if !is_pub(node, &file.text) {
                    continue;
                }
                let name = required_name(node, file)?;
                let kind = match node.kind() {
                    "enum_item" => "enum",
                    "trait_item" => "trait",
                    "const_item" => "const",
                    "static_item" => "static",
                    _ => "type",
                };
                items.push(SurfaceItem {
                    path: join_path(prefix, &name),
                    kind: kind.into(),
                    signature: text_of(node, &file.text),
                });
            }
            "impl_item" => {
                if node.child_by_field_name("trait").is_some() {
                    continue;
                }
                let Some(type_node) = node.child_by_field_name("type") else {
                    continue;
                };
                let type_path = join_path(prefix, &text_of(type_node, &file.text));
                let Some(body) = node.child_by_field_name("body") else {
                    continue;
                };
                let mut body_cursor = body.walk();
                for member in body.named_children(&mut body_cursor) {
                    if member.kind() != "function_item" || !is_pub(member, &file.text) {
                        continue;
                    }
                    let name = required_name(member, file)?;
                    items.push(SurfaceItem {
                        path: format!("{type_path}::{name}"),
                        kind: "method".into(),
                        signature: signature_without_body(member, file),
                    });
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn collect_public_fields(node: Node, file: &SourceFile, path: &str, items: &mut Vec<SurfaceItem>) {
    let Some(body) = node.child_by_field_name("body") else {
        return;
    };
    let mut cursor = body.walk();
    for field in body.named_children(&mut cursor) {
        if field.kind() != "field_declaration" || !is_pub(field, &file.text) {
            continue;
        }
        let Some(name) = field.child_by_field_name("name") else {
            continue;
        };
        items.push(SurfaceItem {
            path: format!("{path}.{}", &file.text[name.byte_range()]),
            kind: "field".into(),
            signature: text_of(field, &file.text),
        });
    }
}

fn collect_use_bindings(
    node: Node,
    file: &SourceFile,
    prefix: &str,
    items: &mut Vec<SurfaceItem>,
) -> Result<()> {
    if contains_kind(node, "use_wildcard") {
        return Err(error(
            OutcomeCode::MappingIntegrity,
            format!("{}: glob re-export is outside the surface grammar", file.path),
        ));
    }
    let Some(argument) = node.child_by_field_name("argument") else {
        return Ok(());
    };
    let written = text_of(node, &file.text);
    let mut names: Vec<String> = Vec::new();
    collect_use_names(argument, &file.text, &mut names);
    for name in names {
        items.push(SurfaceItem {
            path: join_path(prefix, &name),
            kind: "use".into(),
            signature: written.clone(),
        });
    }
    Ok(())
}

fn collect_use_names(node: Node, src: &str, out: &mut Vec<String>) {
    match node.kind() {
        "use_as_clause" => {
            if let Some(alias) = node.child_by_field_name("alias") {
                out.push(src[alias.byte_range()].to_string());
            }
        }
        "use_list" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                collect_use_names(child, src, out);
            }
        }
        "scoped_use_list" => {
            if let Some(list) = node.child_by_field_name("list") {
                collect_use_names(list, src, out);
            }
        }
        "scoped_identifier" => {
            if let Some(name) = node.child_by_field_name("name") {
                out.push(src[name.byte_range()].to_string());
            }
        }
        "identifier" | "type_identifier" => out.push(src[node.byte_range()].to_string()),
        _ => {}
    }
}

fn contains_kind(node: Node, kind: &str) -> bool {
    if node.kind() == kind {
        return true;
    }
    (0..node.child_count()).any(|i| node.child(i).is_some_and(|child| contains_kind(child, kind)))
}

fn is_pub(node: Node, src: &str) -> bool {
    (0..node.child_count()).any(|i| {
        node.child(i).is_some_and(|child| {
            child.kind() == "visibility_modifier" && &src[child.byte_range()] == "pub"
        })
    })
}

fn required_name(node: Node, file: &SourceFile) -> Result<String> {
    let name = node.child_by_field_name("name").ok_or_else(|| {
        error(
            OutcomeCode::MappingIntegrity,
            format!(
                "{}: unnamed public {} is outside the surface grammar",
                file.path,
                node.kind()
            ),
        )
    })?;
    Ok(file.text[name.byte_range()].to_string())
}

fn signature_without_body(node: Node, file: &SourceFile) -> String {
    let end = node
        .child_by_field_name("body")
        .map(|body| body.start_byte())
        .unwrap_or_else(|| node.end_byte());
    token_text(node, &file.text, end)
        .trim_end_matches([' ', ';'])
        .to_string()
}

fn extract_typescript(sources: &[SourceFile]) -> Result<Vec<SurfaceItem>> {
    let language: tree_sitter::Language = tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into();
    let mut items: Vec<SurfaceItem> = Vec::new();
    for file in sources {
        let tree = parse(&language, file)?;
        let root = tree.root_node();
        let mut cursor = root.walk();
        for node in root.named_children(&mut cursor) {
            if node.kind() != "export_statement" {
                continue;
            }
            extract_ts_export(node, file, &mut items)?;
        }
    }
    Ok(items)
}

fn extract_ts_export(node: Node, file: &SourceFile, items: &mut Vec<SurfaceItem>) -> Result<()> {
    let raw = &file.text[node.byte_range()];
    if contains_kind(node, "export_clause") {
        let written = normalize_ws(raw);
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.kind() != "export_clause" {
                continue;
            }
            let mut clause_cursor = child.walk();
            for spec in child.named_children(&mut clause_cursor) {
                if spec.kind() != "export_specifier" {
                    continue;
                }
                let bound = spec
                    .child_by_field_name("alias")
                    .or_else(|| spec.child_by_field_name("name"));
                if let Some(bound) = bound {
                    items.push(SurfaceItem {
                        path: join_path(&file.prefix, &file.text[bound.byte_range()]),
                        kind: "export-binding".into(),
                        signature: written.clone(),
                    });
                }
            }
        }
        return Ok(());
    }
    if node.child_by_field_name("declaration").is_none()
        && node.child_by_field_name("value").is_none()
    {
        return Err(error(
            OutcomeCode::MappingIntegrity,
            format!("{}: `export *` is outside the surface grammar", file.path),
        ));
    }
    if node.child_by_field_name("value").is_some() {
        return Err(error(
            OutcomeCode::MappingIntegrity,
            format!("{}: default export is outside the surface grammar", file.path),
        ));
    }
    let declaration = node
        .child_by_field_name("declaration")
        .expect("checked above");
    match declaration.kind() {
        "function_declaration" | "generator_function_declaration" => {
            if declaration.child_by_field_name("return_type").is_none() {
                return Err(error(
                    OutcomeCode::MappingIntegrity,
                    format!("{}: exported function has an inferred return type", file.path),
                ));
            }
            let name = required_name(declaration, file)?;
            items.push(SurfaceItem {
                path: join_path(&file.prefix, &name),
                kind: "function".into(),
                signature: signature_without_body(declaration, file),
            });
        }
        "lexical_declaration" | "variable_declaration" => {
            let mut cursor = declaration.walk();
            for declarator in declaration.named_children(&mut cursor) {
                if declarator.kind() != "variable_declarator" {
                    continue;
                }
                let Some(type_node) = declarator.child_by_field_name("type") else {
                    return Err(error(
                        OutcomeCode::MappingIntegrity,
                        format!("{}: exported binding has an inferred type", file.path),
                    ));
                };
                let Some(name) = declarator.child_by_field_name("name") else {
                    continue;
                };
                items.push(SurfaceItem {
                    path: join_path(&file.prefix, &file.text[name.byte_range()]),
                    kind: "const".into(),
                    signature: normalize_ws(&format!(
                        "export {}",
                        &file.text[name.start_byte()..type_node.end_byte()]
                    )),
                });
            }
        }
        "class_declaration" | "abstract_class_declaration" => {
            let name = required_name(declaration, file)?;
            items.push(SurfaceItem {
                path: join_path(&file.prefix, &name),
                kind: "class".into(),
                signature: signature_without_body(declaration, file),
            });
        }
        "interface_declaration" | "type_alias_declaration" | "enum_declaration" => {
            let name = required_name(declaration, file)?;
            let kind = match declaration.kind() {
                "interface_declaration" => "interface",
                "type_alias_declaration" => "type",
                _ => "enum",
            };
            items.push(SurfaceItem {
                path: join_path(&file.prefix, &name),
                kind: kind.into(),
                signature: text_of(declaration, &file.text),
            });
        }
        other => {
            return Err(error(
                OutcomeCode::MappingIntegrity,
                format!("{}: exported {other} is outside the surface grammar", file.path),
            ));
        }
    }
    Ok(())
}
