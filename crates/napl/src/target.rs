//! Target definitions: placement, owned outputs, surface grammar, projections.
//!
//! A target definition is itself a content-addressed object, and its hash enters
//! every `inputKey`. Changing where a module is placed, or what it is allowed to
//! own, therefore invalidates every outstanding receipt rather than silently
//! reinterpreting one.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use napl_store::store_hash::ObjectKind;
use serde_json::{json, Value};
use tree_sitter::{Node, Parser};

use crate::canon::json_hash;
use crate::error::{error, OutcomeCode, Result};
use crate::paths::{is_under, join_root};
use crate::source::SourceModule;

/// A built-in target definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetDef {
    pub name: String,
    pub entry_point_version: u32,
    /// The user-owned manifest file name. The toolchain never owns, installs,
    /// validates, or records it; it names the file only so a candidate carrying
    /// one can be refused and so `status` can diagnose a missing one.
    pub manifest_file: String,
    pub source_dir: String,
    pub source_extension: String,
}

/// The names of every built-in target, sorted.
pub fn builtin_target_names() -> Vec<String> {
    vec!["rust".to_string(), "typescript".to_string()]
}

/// Look up a built-in target definition by name.
pub fn builtin_target(name: &str) -> Result<TargetDef> {
    match name {
        "rust" => Ok(TargetDef {
            name: "rust".into(),
            entry_point_version: 1,
            manifest_file: "Cargo.toml".into(),
            source_dir: "src".into(),
            source_extension: "rs".into(),
        }),
        "typescript" => Ok(TargetDef {
            name: "typescript".into(),
            entry_point_version: 1,
            manifest_file: "package.json".into(),
            source_dir: "src".into(),
            source_extension: "ts".into(),
        }),
        other => Err(error(
            OutcomeCode::UnsupportedVersion,
            format!(
                "unknown target {other:?}; known targets: {:?}",
                builtin_target_names()
            ),
        )),
    }
}

/// The install root a module occupies: the crate directory its prompt sits in.
///
/// The crate is the folder. A module's `.napl` prompt lives inside the crate
/// directory that receives its code, so the placement root is that prompt's
/// parent directory, workspace-relative. Several prompts sharing one directory
/// therefore share one crate.
///
/// A prompt at the workspace root is legal and means the workspace root is the
/// crate directory, exactly as git treats the directory it was initialized in.
/// Its placement root is the empty workspace-relative path: every
/// workspace-relative path is inside it, and every join against it produces a
/// clean relative path rather than a fabricated leading separator.
pub fn placement_root(source: &SourceModule) -> String {
    match source.path.rsplit_once('/') {
        Some((dir, _)) => dir.to_string(),
        None => String::new(),
    }
}

/// The owned-output constraint for a crate: the source tree alone.
///
/// The manifest is a user-owned glue seam, not a module output, so it is not in
/// the owned globs; a candidate carrying one is refused rather than installed.
pub fn owned_globs(_target: &TargetDef, root: &str) -> Vec<String> {
    vec![join_root(root, &format!("{}/**", _target.source_dir))]
}

/// True when `path` is an output a crate rooted at `root` may own.
///
/// The crate's shared entry files are derived projections owned by no module, so
/// they are never ownable even though they sit under the source tree; the
/// manifest is a user-owned seam and is never ownable either.
pub fn is_owned_path(target: &TargetDef, root: &str, path: &str) -> bool {
    if projection_owned_paths(target, root)
        .iter()
        .any(|p| p == path)
    {
        return false;
    }
    let src = join_root(root, &target.source_dir);
    is_under(path, &src) && path != src
}

/// True when `path` is a manifest the toolchain must never own, install, or
/// record: the workspace-root manifest or any crate's manifest.
pub fn is_manifest_path(target: &TargetDef, path: &str) -> bool {
    path == target.manifest_file || path.ends_with(&format!("/{}", target.manifest_file))
}

/// The crate-local paths that are derived projections rather than owned outputs.
///
/// The crate root `lib.rs` is recomputed at commit from the union of the crate's
/// committed module file sets, so no module ever owns it and a candidate that
/// writes it is rejected. The crate manifest is deliberately not here: it stays
/// owned and shared, guarded by a byte-identity check rather than derivation.
pub fn projection_owned_paths(target: &TargetDef, root: &str) -> Vec<String> {
    match target.name.as_str() {
        "rust" => vec![join_root(root, &format!("{}/lib.rs", target.source_dir))],
        _ => Vec::new(),
    }
}

/// Every target's entry files of a crate: no module of any target takes one from
/// the working tree by elimination.
pub(crate) fn entry_file_paths(root: &str) -> Vec<String> {
    builtin_target_names()
        .iter()
        .filter_map(|name| builtin_target(name).ok())
        .flat_map(|target| projection_owned_paths(&target, root))
        .collect()
}

/// The crate root a source path sits under, empty for the workspace root.
pub(crate) fn crate_root_of(path: &str, source_dir: &str) -> Option<String> {
    if path
        .strip_prefix(source_dir)
        .is_some_and(|rest| rest.starts_with('/'))
    {
        return Some(String::new());
    }
    path.split_once(&format!("/{source_dir}/"))
        .map(|(root, _)| root.to_string())
}

/// The stem a source file contributes to the crate root module list: its first
/// path segment under `src/`, with a `.rs` file suffix removed. A nested file
/// such as `store_blocks/mod.rs` contributes its top segment `store_blocks`.
fn module_list_stem(target: &TargetDef, root: &str, path: &str) -> Option<String> {
    let src_prefix = format!("{}/", join_root(root, &target.source_dir));
    let rest = path.strip_prefix(&src_prefix)?;
    let ext = format!(".{}", target.source_extension);
    if !rest.ends_with(&ext) {
        return None;
    }
    let segment = rest.split('/').next().unwrap_or(rest);
    let stem = segment.strip_suffix(&ext).unwrap_or(segment);
    if stem.is_empty() || stem == "lib" || stem == "main" {
        return None;
    }
    Some(stem.to_string())
}

/// Recompute a crate root `lib.rs` from its committed module file sets.
///
/// The body is a sorted `pub mod` list over every distinct source stem the
/// crate's modules install, followed, only when at least one module exposes a
/// command table, by a registry aggregator the dispatch loop iterates. It is a
/// pure function of the sorted inputs, so it derives byte-identically regardless
/// of the order the modules landed.
pub fn derive_lib_projection(
    target: &TargetDef,
    root: &str,
    file_paths: &[String],
    command_providers: &[String],
) -> (String, Vec<u8>) {
    let stems = module_stems(target, root, file_paths);
    let providers: BTreeSet<String> = command_providers.iter().cloned().collect();

    let mut out: String = stems.iter().map(|stem| declaration(stem, "\n")).collect();
    if !providers.is_empty() {
        out.push('\n');
        out.push_str(&registry_function(&providers, "\n"));
    }
    (
        join_root(root, &format!("{}/lib.rs", target.source_dir)),
        out.into_bytes(),
    )
}

/// The entry file after a change: the two things napl derives, the `pub mod`
/// lines and `registry()`, written into the bytes that are on disk, with every
/// other line kept where it is.
///
/// `has_source` answers whether a module stem has its source file once the change
/// lands. A `pub mod` line is written only for one that does, and a bare one that
/// is there already for one that does not is dropped. When neither derived thing
/// moves, the bytes come back unchanged. A crate with no entry file yet gets the
/// derived text alone.
pub fn project_lib(
    target: &TargetDef,
    root: &str,
    current: Option<&str>,
    file_paths: &[String],
    command_providers: &[String],
    has_source: &dyn Fn(&str) -> Result<bool>,
) -> Result<(String, Vec<u8>)> {
    let owned = module_stems(target, root, file_paths);
    let mut stems: BTreeSet<String> = BTreeSet::new();
    for stem in &owned {
        if has_source(stem)? {
            stems.insert(stem.clone());
        }
    }
    let path = join_root(root, &format!("{}/lib.rs", target.source_dir));
    let Some(current) = current else {
        let files: Vec<String> = file_paths
            .iter()
            .filter(|file| {
                module_list_stem(target, root, file).is_some_and(|stem| stems.contains(&stem))
            })
            .cloned()
            .collect();
        let providers: Vec<String> = command_providers
            .iter()
            .filter(|provider| stems.contains(first_segment(provider)))
            .cloned()
            .collect();
        return Ok(derive_lib_projection(target, root, &files, &providers));
    };
    let entry = read_entry(current)?;
    let bytes = rewrite_entry(
        current,
        &entry,
        &owned,
        &stems,
        command_providers,
        has_source,
    )?;
    Ok((path, bytes.into_bytes()))
}

fn module_stems(target: &TargetDef, root: &str, file_paths: &[String]) -> BTreeSet<String> {
    file_paths
        .iter()
        .filter_map(|path| module_list_stem(target, root, path))
        .collect()
}

fn first_segment(provider: &str) -> &str {
    provider.split("::").next().unwrap_or(provider)
}

fn declaration(stem: &str, newline: &str) -> String {
    format!("pub mod {stem};{newline}")
}

fn registry_function(providers: &BTreeSet<String>, newline: &str) -> String {
    let mut lines = vec![
        "pub fn registry() -> Vec<crate::cli::CommandSpec> {".to_string(),
        "    let mut specs: Vec<crate::cli::CommandSpec> = Vec::new();".to_string(),
    ];
    lines.extend(
        providers
            .iter()
            .map(|provider| format!("    specs.extend_from_slice(crate::{provider}::commands());")),
    );
    lines.push("    specs".to_string());
    lines.push("}".to_string());
    lines
        .iter()
        .map(|line| format!("{line}{newline}"))
        .collect()
}

/// One `mod` declaration at the top level of an entry file.
struct Declared {
    name: String,
    /// `pub mod name;` with no `#[path]`, the one form napl writes.
    derived_form: bool,
    item: Range<usize>,
    attached: Vec<Range<usize>>,
}

struct Registry {
    item: Range<usize>,
    attached: Vec<Range<usize>>,
    providers: BTreeSet<String>,
}

/// The parts of an entry file napl has a say in.
#[derive(Default)]
struct Entry {
    mods: Vec<Declared>,
    registry: Option<Registry>,
    first_item: Option<usize>,
    /// The modules a macro call at the top level declares, as `cfg_if!` does.
    in_macros: BTreeSet<String>,
    /// The modules declared by a line of a file that does not parse whole,
    /// where an item may be lost inside the part that does not.
    also_declared: BTreeSet<String>,
    /// Such a file spells a `registry` function that was not read as an item.
    registry_unread: bool,
}

fn read_entry(text: &str) -> Result<Entry> {
    let mut parser = Parser::new();
    let parsed = parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .ok()
        .and_then(|()| parser.parse(text, None));
    let Some(tree) = parsed else {
        return Err(error(
            OutcomeCode::InvalidCandidate,
            "the entry file could not be read as Rust",
        ));
    };
    let mut entry = Entry::default();
    if tree.root_node().has_error() {
        entry.also_declared = text.lines().filter_map(declaring_line).collect();
        entry.registry_unread = text.contains("fn registry(");
    }
    let mut attached: Vec<Range<usize>> = Vec::new();
    let mut hand_placed = false;
    let mut cursor = tree.root_node().walk();
    for node in tree.root_node().children(&mut cursor) {
        let written = &text[node.byte_range()];
        match node.kind() {
            "attribute_item" => {
                let compact: String = written.split_whitespace().collect();
                hand_placed |= compact.contains("path=\"");
                attached.push(node.byte_range());
            }
            "line_comment" | "block_comment" => {
                if is_outer_doc(written) {
                    attached.push(node.byte_range());
                }
            }
            "inner_attribute_item" => {}
            kind => {
                let start = attached
                    .first()
                    .map_or(node.start_byte(), |first| first.start);
                entry.first_item.get_or_insert(start);
                if kind == "mod_item" {
                    entry
                        .mods
                        .extend(declared(text, node, &attached, hand_placed));
                } else if matches!(kind, "macro_invocation" | "expression_statement") {
                    entry.in_macros.extend(declared_in_macro(text, node));
                } else if kind == "function_item" && field(text, node, "name") == Some("registry") {
                    entry.registry = Some(Registry {
                        item: node.byte_range(),
                        attached: attached.clone(),
                        providers: called_providers(text, node),
                    });
                }
                attached.clear();
                hand_placed = false;
            }
        }
    }
    Ok(entry)
}

fn declared(
    text: &str,
    node: Node,
    attached: &[Range<usize>],
    hand_placed: bool,
) -> Option<Declared> {
    let name = field(text, node, "name")?
        .trim_start_matches("r#")
        .to_string();
    let mut cursor = node.walk();
    let public = node
        .children(&mut cursor)
        .any(|child| child.kind() == "visibility_modifier" && &text[child.byte_range()] == "pub");
    Some(Declared {
        name,
        derived_form: public && !hand_placed && node.child_by_field_name("body").is_none(),
        item: node.byte_range(),
        attached: attached.to_vec(),
    })
}

/// Every `mod name` a macro call holds among its tokens, outside comments,
/// strings and the body of an inline module.
fn declared_in_macro(text: &str, node: Node) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    let mut waiting = vec![node];
    while let Some(next) = waiting.pop() {
        let mut cursor = next.walk();
        let tokens: Vec<Node> = next
            .children(&mut cursor)
            .filter(|child| !matches!(child.kind(), "line_comment" | "block_comment"))
            .collect();
        let mut bodies: Vec<usize> = Vec::new();
        for window in tokens.windows(3) {
            let [keyword, name, end] = window else {
                continue;
            };
            let closes = &text[end.byte_range()];
            if next.kind() == "token_tree"
                && &text[keyword.byte_range()] == "mod"
                && name.kind() == "identifier"
                && (closes == ";" || closes.starts_with('{'))
            {
                out.insert(text[name.byte_range()].trim_start_matches("r#").to_string());
                bodies.push(end.id());
            }
        }
        waiting.extend(
            tokens
                .into_iter()
                .filter(|token| !bodies.contains(&token.id())),
        );
    }
    out
}

fn declaring_line(line: &str) -> Option<String> {
    let mut words = line.trim().strip_suffix(';')?.rsplit(' ');
    let name = words.next()?;
    (words.next()? == "mod").then(|| name.trim_start_matches("r#").to_string())
}

fn field<'a>(text: &'a str, node: Node, name: &str) -> Option<&'a str> {
    node.child_by_field_name(name)
        .map(|child| &text[child.byte_range()])
}

fn is_outer_doc(comment: &str) -> bool {
    (comment.starts_with("///") && !comment.starts_with("////"))
        || (comment.starts_with("/**") && !comment.starts_with("/***") && comment != "/**/")
}

/// The modules whose command table a `registry()` body calls.
fn called_providers(text: &str, node: Node) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    let mut waiting = vec![node];
    while let Some(next) = waiting.pop() {
        if next.kind() == "call_expression" {
            let called = field(text, next, "function").unwrap_or_default();
            if let Some(provider) = called
                .strip_prefix("crate::")
                .and_then(|path| path.strip_suffix("::commands"))
            {
                out.insert(provider.to_string());
            }
        }
        let mut cursor = next.walk();
        waiting.extend(next.children(&mut cursor));
    }
    out
}

fn rewrite_entry(
    text: &str,
    entry: &Entry,
    owned: &BTreeSet<String>,
    stems: &BTreeSet<String>,
    command_providers: &[String],
    has_source: &dyn Fn(&str) -> Result<bool>,
) -> Result<String> {
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    let mut live: BTreeSet<&str> = stems.iter().map(String::as_str).collect();
    for module in &entry.mods {
        if module.derived_form && !has_source(&module.name)? {
            edits.extend(
                leaving(text, &module.attached, &module.item)
                    .into_iter()
                    .map(|range| (range, String::new())),
            );
        } else {
            live.insert(&module.name);
        }
    }

    for name in &entry.in_macros {
        if has_source(name)? {
            live.insert(name);
        }
    }

    let mut added: BTreeMap<usize, String> = BTreeMap::new();
    for stem in stems {
        if entry.also_declared.contains(stem)
            || entry.in_macros.contains(stem)
            || entry.mods.iter().any(|module| &module.name == stem)
        {
            continue;
        }
        added
            .entry(place_of(text, entry, stem))
            .or_default()
            .push_str(&declaration(stem, newline));
    }
    let bare = !entry.mods.iter().any(|module| module.derived_form);
    for (at, mut lines) in added {
        if at == text.len() && !text.is_empty() && !text.ends_with('\n') {
            lines.insert_str(0, newline);
        }
        if bare && at < text.len() && !text[at..].starts_with(['\n', '\r']) {
            lines.push_str(newline);
        }
        edits.push((at..at, lines));
    }

    let mut providers: BTreeSet<String> = command_providers
        .iter()
        .filter(|provider| live.contains(first_segment(provider)))
        .cloned()
        .collect();
    if let Some(registry) = &entry.registry {
        providers.extend(
            registry
                .providers
                .iter()
                .filter(|provider| {
                    let stem = first_segment(provider);
                    !owned.contains(stem) && live.contains(stem)
                })
                .cloned(),
        );
    }
    let mut appended = None;
    match &entry.registry {
        Some(registry) if registry.providers == providers => {}
        Some(registry) if providers.is_empty() => edits.extend(removed(text, registry)),
        Some(registry) => edits.push((
            registry.item.clone(),
            registry_function(&providers, newline)
                .trim_end()
                .to_string(),
        )),
        None if providers.is_empty() || entry.registry_unread => {}
        None => appended = Some(registry_function(&providers, newline)),
    }

    edits.sort_by_key(|(range, _)| (range.start, range.end));
    let mut out = String::new();
    let mut done = 0;
    for (range, replacement) in edits {
        if range.start > done {
            out.push_str(&text[done..range.start]);
        }
        out.push_str(&replacement);
        done = done.max(range.end);
    }
    out.push_str(&text[done..]);
    if let Some(function) = appended {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(newline);
        }
        if !out.is_empty() && !out.ends_with(&newline.repeat(2)) {
            out.push_str(newline);
        }
        out.push_str(&function);
    }
    Ok(out)
}

/// What leaves with an item: it and its attributes and doc comments, each with
/// its lines when nothing but a trailing comment shares them.
fn leaving(text: &str, attached: &[Range<usize>], item: &Range<usize>) -> Vec<Range<usize>> {
    let mut spans: Vec<Range<usize>> = Vec::new();
    for range in attached.iter().chain([item]) {
        match spans.last_mut() {
            Some(last)
                if text[last.end.min(range.start)..range.start]
                    .trim_matches([' ', '\t'])
                    .is_empty() =>
            {
                last.end = range.end;
            }
            _ => spans.push(range.clone()),
        }
    }
    spans
        .into_iter()
        .map(|span| {
            let start = text[..span.start].rfind('\n').map_or(0, |at| at + 1);
            let end = if text[..span.end].ends_with('\n') {
                span.end
            } else {
                line_end(text, span.end)
            };
            let after = text[span.end..end].trim();
            if text[start..span.start].trim().is_empty()
                && (after.is_empty() || after.starts_with("//"))
            {
                start..end
            } else {
                let spaces = text[span.end..]
                    .len()
                    .saturating_sub(text[span.end..].trim_start_matches([' ', '\t']).len());
                span.start..span.end + spaces
            }
        })
        .collect()
}

/// Where the line holding `at` ends, its newline included.
fn line_end(text: &str, at: usize) -> usize {
    text[at..]
        .find('\n')
        .map_or(text.len(), |found| at + found + 1)
}

/// Where a new declaration goes: after the last one that sorts before it, else
/// before the first, else before the first item.
fn place_of(text: &str, entry: &Entry, stem: &str) -> usize {
    let written = || entry.mods.iter().filter(|module| module.derived_form);
    if let Some(before) = written().rfind(|module| module.name.as_str() < stem) {
        return line_end(text, before.item.end);
    }
    let start = written()
        .next()
        .map(|first| first.attached.first().unwrap_or(&first.item).start)
        .or(entry.first_item);
    start.map_or(text.len(), |at| {
        text[..at].rfind('\n').map_or(0, |line| line + 1)
    })
}

/// The edits that take `registry()` out, with the blank line that set it apart.
fn removed(text: &str, registry: &Registry) -> Vec<(Range<usize>, String)> {
    let mut ranges = leaving(text, &registry.attached, &registry.item);
    let after = &text[ranges.last().map_or(0, |last| last.end)..];
    if let Some(first) = ranges.first_mut() {
        let before = &text[..first.start];
        let blank = before.ends_with("\n\n") || before.ends_with("\n\r\n");
        if blank && (after.is_empty() || after.starts_with(['\n', '\r'])) {
            first.start -= if before.ends_with("\r\n") { 2 } else { 1 };
        }
    }
    ranges
        .into_iter()
        .map(|range| (range, String::new()))
        .collect()
}

/// Each line of an entry file that still names one of these modules, with its
/// one-based number: a `mod` declaration, a path in a `use` or in code, the same
/// among the tokens of a macro call, or a `#[path]` naming one of these files.
/// Comments and strings name nothing.
pub(crate) fn lines_naming(
    text: &str,
    modules: &BTreeSet<String>,
    files: &BTreeSet<String>,
) -> Vec<(u32, String)> {
    let mut parser = Parser::new();
    let parsed = parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .ok()
        .and_then(|()| parser.parse(text, None));
    let Some(tree) = parsed else {
        return Vec::new();
    };
    let mut rows: BTreeSet<usize> = BTreeSet::new();
    let mut waiting = vec![tree.root_node()];
    while let Some(node) = waiting.pop() {
        match node.kind() {
            "line_comment" | "block_comment" | "string_literal" | "raw_string_literal" => {}
            "attribute_item" => {
                let compact: String = text[node.byte_range()].split_whitespace().collect();
                if files
                    .iter()
                    .any(|file| compact.contains(&format!("path=\"{file}\"")))
                {
                    rows.insert(node.start_position().row);
                }
                let mut cursor = node.walk();
                waiting.extend(node.children(&mut cursor));
            }
            "mod_item" if node.child_by_field_name("body").is_none() => {
                if field(text, node, "name")
                    .is_some_and(|name| modules.contains(name.trim_start_matches("r#")))
                {
                    let row = node
                        .child_by_field_name("name")
                        .map_or(node.start_position().row, |name| name.start_position().row);
                    rows.insert(row);
                }
            }
            "use_declaration" => {
                if let Some(argument) = node.child_by_field_name("argument") {
                    let mut used = Vec::new();
                    used_paths(text, argument, &[], &mut used);
                    rows.extend(
                        used.into_iter()
                            .filter(|(path, _)| names(path, modules))
                            .map(|(_, row)| row),
                    );
                }
            }
            "scoped_identifier" | "scoped_type_identifier"
                if names(&path_segments(text, node), modules) =>
            {
                rows.insert(node.start_position().row);
            }
            "token_tree" => {
                rows.extend(named_in_tokens(text, node, modules));
                let mut cursor = node.walk();
                waiting.extend(
                    node.children(&mut cursor)
                        .filter(|child| child.kind() == "token_tree"),
                );
            }
            _ => {
                let mut cursor = node.walk();
                waiting.extend(node.children(&mut cursor));
            }
        }
    }
    let lines: Vec<&str> = text.lines().collect();
    rows.into_iter()
        .filter_map(|row| {
            let line = lines.get(row)?;
            Some((row as u32 + 1, line.trim_end().to_string()))
        })
        .collect()
}

/// Whether a path starts at one of these modules of its own crate.
fn names(path: &[String], modules: &BTreeSet<String>) -> bool {
    let own: Vec<&str> = path
        .iter()
        .map(|segment| segment.trim_start_matches("r#"))
        .skip_while(|segment| matches!(*segment, "crate" | "self" | "super" | "$crate"))
        .collect();
    (1..=own.len()).any(|taken| modules.contains(&own[..taken].join("::")))
}

fn path_segments(text: &str, node: Node) -> Vec<String> {
    let Some(name) = node.child_by_field_name("name") else {
        return vec![text[node.byte_range()].to_string()];
    };
    let mut out = node
        .child_by_field_name("path")
        .map(|path| path_segments(text, path))
        .unwrap_or_default();
    out.push(text[name.byte_range()].to_string());
    out
}

/// Every path a `use` tree brings in, with the row its last part stands on.
fn used_paths(text: &str, node: Node, prefix: &[String], out: &mut Vec<(Vec<String>, usize)>) {
    let below = |path: Option<Node>| {
        let mut all = prefix.to_vec();
        all.extend(
            path.map(|path| path_segments(text, path))
                .unwrap_or_default(),
        );
        all
    };
    match node.kind() {
        "use_list" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                used_paths(text, child, prefix, out);
            }
        }
        "scoped_use_list" => {
            if let Some(list) = node.child_by_field_name("list") {
                used_paths(text, list, &below(node.child_by_field_name("path")), out);
            }
        }
        "use_as_clause" => {
            if let Some(path) = node.child_by_field_name("path") {
                used_paths(text, path, prefix, out);
            }
        }
        "use_wildcard" => out.push((below(node.named_child(0)), node.start_position().row)),
        "line_comment" | "block_comment" => {}
        _ => out.push((below(Some(node)), node.start_position().row)),
    }
}

/// The rows of a macro call's tokens that declare one of these modules or start a
/// path at one.
fn named_in_tokens(text: &str, node: Node, modules: &BTreeSet<String>) -> Vec<usize> {
    let mut cursor = node.walk();
    let tokens: Vec<(&str, usize)> = node
        .children(&mut cursor)
        .filter(|child| !matches!(child.kind(), "line_comment" | "block_comment"))
        .map(|child| (&text[child.byte_range()], child.start_position().row))
        .collect();
    let at = |index: usize| tokens.get(index).map(|(token, _)| *token);
    let mut out = Vec::new();
    for (index, (token, row)) in tokens.iter().enumerate() {
        if *token == "mod" && at(index + 2) == Some(";") {
            if at(index + 1).is_some_and(|name| modules.contains(name)) {
                out.push(*row);
            }
            continue;
        }
        let starts = index == 0 || at(index - 1) != Some("::");
        if starts && at(index + 1) == Some("::") {
            let mut path = vec![token.to_string()];
            let mut next = index + 1;
            while at(next) == Some("::") {
                let Some(segment) = at(next + 1) else {
                    break;
                };
                path.push(segment.to_string());
                next += 2;
            }
            if names(&path, modules) {
                out.push(*row);
            }
        }
    }
    out
}

/// The surface grammar that makes extraction sound by construction.
pub fn surface_grammar(target: &TargetDef) -> Value {
    match target.name.as_str() {
        "rust" => json!({
            "globReexports": "rejected",
            "language": "rust",
            "macroGeneratedPublicItems": "rejected",
            "namedReexports": "recorded as the unresolved written binding",
            "parseErrors": "reject the candidate",
            "publicItems": "named pub declarations at statically visible paths",
        }),
        _ => json!({
            "defaultExports": "rejected",
            "inferredPublicTypes": "rejected",
            "language": "typescript",
            "parseErrors": "reject the candidate",
            "publicItems": "explicit named exports only",
            "starExports": "rejected",
        }),
    }
}

/// The canonical JSON body of a target definition object.
pub fn target_def_json(target: &TargetDef) -> Value {
    json!({
        "contractVersion": crate::version::DEFINITION_CONTRACT,
        "entryPointVersion": target.entry_point_version,
        "manifestFile": target.manifest_file,
        "name": target.name,
        "ownedGlobs": ["<crate>/{sourceDir}/**"],
        "placement": "<crate>/",
        "sourceDir": target.source_dir,
        "sourceExtension": target.source_extension,
        "surfaceGrammar": surface_grammar(target),
    })
}

/// The content identity of a target definition.
pub fn target_def_hash(target: &TargetDef) -> String {
    json_hash(ObjectKind::TargetDef, &target_def_json(target))
}

/// The placement facts that enter a module's `inputKey`.
pub fn placement_facts(target: &TargetDef, root: &str) -> Value {
    json!({
        "ownedGlobs": owned_globs(target, root),
        "root": root,
    })
}
