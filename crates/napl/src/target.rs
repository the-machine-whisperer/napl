//! Target definitions: placement, owned outputs, surface grammar, projections.
//!
//! A target definition is itself a content-addressed object, and its hash enters
//! every `inputKey`. Changing where a module is placed, or what it is allowed to
//! own, therefore invalidates every outstanding receipt rather than silently
//! reinterpreting one.

use napl_store::store_hash::ObjectKind;
use serde_json::{json, Value};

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
    if projection_owned_paths(target, root).iter().any(|p| p == path) {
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
    let mut stems: Vec<String> = file_paths
        .iter()
        .filter_map(|path| module_list_stem(target, root, path))
        .collect();
    stems.sort();
    stems.dedup();
    let mut providers: Vec<String> = command_providers.to_vec();
    providers.sort();
    providers.dedup();

    let mut out = String::new();
    for stem in &stems {
        out.push_str("pub mod ");
        out.push_str(stem);
        out.push_str(";\n");
    }
    if !providers.is_empty() {
        out.push('\n');
        out.push_str("pub fn registry() -> Vec<crate::cli::CommandSpec> {\n");
        out.push_str("    let mut specs: Vec<crate::cli::CommandSpec> = Vec::new();\n");
        for provider in &providers {
            out.push_str("    specs.extend_from_slice(crate::");
            out.push_str(provider);
            out.push_str("::commands());\n");
        }
        out.push_str("    specs\n");
        out.push_str("}\n");
    }
    (
        join_root(root, &format!("{}/lib.rs", target.source_dir)),
        out.into_bytes(),
    )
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

