//! The crate's shared entry files as derived projections: the crate root
//! `lib.rs` module list and command registry, the owned/projection boundary,
//! and the crate manifest byte-identity guard.

mod common;

use common::{commit_receipt, draft, head, napl, read, scratch, write, Scratch};
use napl::target::{builtin_target, derive_lib_projection, is_owned_path, projection_owned_paths};
use serde_json::json;
use std::path::Path;

#[test]
fn the_crate_root_lib_is_a_projection_and_never_owned() {
    let target = builtin_target("rust").unwrap();
    assert_eq!(
        projection_owned_paths(&target, "crates/base"),
        vec!["crates/base/src/lib.rs".to_string()]
    );
    assert!(!is_owned_path(
        &target,
        "crates/base",
        "crates/base/src/lib.rs"
    ));
    assert!(is_owned_path(
        &target,
        "crates/base",
        "crates/base/src/api.rs"
    ));
    assert!(!is_owned_path(
        &target,
        "crates/base",
        "crates/base/Cargo.toml"
    ));
    assert!(is_owned_path(
        &target,
        "crates/base",
        "crates/base/src/nested/mod.rs"
    ));
}

#[test]
fn the_module_list_is_sorted_and_excludes_lib_and_main() {
    let target = builtin_target("rust").unwrap();
    let files = vec![
        "crates/base/Cargo.toml".to_string(),
        "crates/base/src/main.rs".to_string(),
        "crates/base/src/zebra.rs".to_string(),
        "crates/base/src/alpha.rs".to_string(),
        "crates/base/src/nested/mod.rs".to_string(),
        "crates/base/src/nested/inner.rs".to_string(),
    ];
    let (path, bytes) = derive_lib_projection(&target, "crates/base", &files, &[]);
    assert_eq!(path, "crates/base/src/lib.rs");
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        "pub mod alpha;\npub mod nested;\npub mod zebra;\n"
    );
}

#[test]
fn the_registry_aggregates_providers_sorted() {
    let target = builtin_target("rust").unwrap();
    let files = vec![
        "crates/base/Cargo.toml".to_string(),
        "crates/base/src/query.rs".to_string(),
        "crates/base/src/commandset.rs".to_string(),
    ];
    let (_, bytes) = derive_lib_projection(
        &target,
        "crates/base",
        &files,
        &["query".to_string(), "commandset".to_string()],
    );
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        "pub mod commandset;\npub mod query;\n\npub fn registry() -> Vec<crate::cli::CommandSpec> {\n    let mut specs: Vec<crate::cli::CommandSpec> = Vec::new();\n    specs.extend_from_slice(crate::commandset::commands());\n    specs.extend_from_slice(crate::query::commands());\n    specs\n}\n"
    );
}

#[test]
fn the_derivation_is_a_pure_function_of_sorted_inputs() {
    let target = builtin_target("rust").unwrap();
    let forward = vec![
        "crates/base/src/a.rs".to_string(),
        "crates/base/src/b.rs".to_string(),
    ];
    let reversed = vec![
        "crates/base/src/b.rs".to_string(),
        "crates/base/src/a.rs".to_string(),
    ];
    assert_eq!(
        derive_lib_projection(&target, "crates/base", &forward, &[]),
        derive_lib_projection(&target, "crates/base", &reversed, &[])
    );
}

#[test]
fn the_napl_crates_installed_lib_equals_its_derivation() {
    let target = builtin_target("rust").unwrap();
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let src = Path::new(manifest_dir).join("src");
    let mut files: Vec<String> = Vec::new();
    collect_rs(&src, &src, &mut files);
    let (_, bytes) = derive_lib_projection(
        &target,
        "crates/napl",
        &files,
        &[
            "agent".to_string(),
            "ci".to_string(),
            "commandset".to_string(),
            "doctor".to_string(),
            "drift".to_string(),
            "hook".to_string(),
            "init".to_string(),
            "interop".to_string(),
            "mcp".to_string(),
            "merge".to_string(),
            "migrate".to_string(),
            "principal".to_string(),
            "proposals".to_string(),
            "query".to_string(),
            "reanchor".to_string(),
            "review".to_string(),
            "serve".to_string(),
            "stats".to_string(),
        ],
    );
    let on_disk = std::fs::read(src.join("lib.rs")).unwrap();
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        String::from_utf8(on_disk).unwrap(),
        "the working lib.rs must be byte-identical to what the projection installs"
    );
}

fn collect_rs(root: &Path, dir: &Path, out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            collect_rs(root, &path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.push(format!("crates/napl/src/{rel}"));
        }
    }
}

#[test]
fn a_candidate_that_writes_the_projection_lib_is_rejected() {
    let scratch = scratch("proj-reject");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    napl_prompt(&ws, "crates/base", "base");

    let dir = scratch.root.join("candidate");
    write(&dir.join("crates/base/src/lib.rs"), "pub mod api;\n");
    write(&dir.join("crates/base/src/api.rs"), "pub fn a() {}\n");

    let receipt = draft(&scratch, &ws, "base", "base", &dir, None);
    let result = commit_receipt(&ws, &receipt, &dir);
    assert_eq!(result.exit_code, 20, "invalid-candidate exits 20");
    let payload: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(payload["outcome"], json!("invalid-candidate"));
    assert!(payload["detail"]
        .as_str()
        .unwrap()
        .contains("derived projection"));
}

#[test]
fn an_unknown_command_names_itself_and_a_known_command_dispatches() {
    let scratch = scratch("dispatch");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    napl_prompt(&ws, "crates/base", "base");

    let unknown = napl(&ws, &["frobnicate"]);
    assert_eq!(unknown.exit_code, 2);
    assert!(unknown.stdout.is_empty());

    let reported = napl(&ws, &["status", "rust"]);
    assert_eq!(reported.exit_code, 0);
}

#[test]
fn a_candidate_containing_a_manifest_path_is_rejected() {
    let scratch = scratch("manifest-rejected");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    napl_prompt(&ws, "crates/base", "base");

    let dir = scratch.root.join("candidate");
    write(
        &dir.join("crates/base/Cargo.toml"),
        "[package]\nname = \"base\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&dir.join("crates/base/src/api.rs"), "pub fn a() {}\n");

    let receipt = draft(&scratch, &ws, "base", "base", &dir, None);
    let result = commit_receipt(&ws, &receipt, &dir);
    assert_eq!(
        result.exit_code,
        20,
        "invalid-candidate exits 20: {}",
        String::from_utf8_lossy(&result.stdout)
    );
    let payload: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(payload["outcome"], json!("invalid-candidate"));
    assert!(payload["detail"]
        .as_str()
        .unwrap()
        .contains("user-owned manifest"));
    assert_eq!(head(&ws), None, "nothing installs");
}

#[test]
fn co_located_modules_share_a_crate_without_manifest_agreement() {
    let scratch = scratch("co-located");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    napl_prompt(&ws, "crates/shared", "left");
    napl_prompt(&ws, "crates/shared", "right");

    let left = commit_shared(&scratch, &ws, "left", "pub fn left() {}\n");
    assert_eq!(
        left.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&left.stdout)
    );
    let right = commit_shared(&scratch, &ws, "right", "pub fn right() {}\n");
    assert_eq!(
        right.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&right.stdout)
    );

    let lib = read(&ws.join("crates/shared/src/lib.rs"));
    assert!(
        lib.contains("pub mod left;") && lib.contains("pub mod right;"),
        "{lib}"
    );
    assert!(!ws.join("crates/shared/Cargo.toml").exists());
}

fn napl_prompt(ws: &Path, root: &str, module: &str) {
    write(
        &ws.join(root).join(format!("{module}.napl")),
        &format!("---\nmodule: {module}\ndeps: []\ntargets: [rust]\n---\nThe {module} module.\n"),
    );
}

fn commit_shared(scratch: &Scratch, ws: &Path, module: &str, body: &str) -> napl::cli::CliResult {
    let dir = scratch.root.join(format!("cand-{module}"));
    let _ = std::fs::remove_dir_all(&dir);
    write(
        &dir.join("crates/shared/src").join(format!("{module}.rs")),
        body,
    );
    let receipt = draft(scratch, ws, module, module, &dir, None);
    commit_receipt(ws, &receipt, &dir)
}

#[test]
fn a_commit_keeps_the_declarations_of_modules_whose_prompt_is_not_recorded_yet() {
    let scratch = scratch("projection-unrecorded");
    let ws = scratch.root.join("ws");
    let prompt = |module: &str, prose: &str| {
        format!("---\nmodule: {module}\ndeps: []\ntargets: [rust]\n---\n# {module}\n\n{prose}\n")
    };
    let land = |ws: &Path| {
        let staged = napl(ws, &["add", "--module", "alpha"]);
        let staged: serde_json::Value = serde_json::from_slice(&staged.stdout).unwrap();
        let record = staged["record"]
            .as_str()
            .expect("add stages a record")
            .to_string();
        let done = napl(ws, &["commit", "--staged", &record]);
        assert_eq!(
            done.exit_code,
            0,
            "{}",
            String::from_utf8_lossy(&done.stdout)
        );
    };
    write(
        &ws.join("crates/base/alpha.napl"),
        &prompt("alpha", "The first."),
    );
    write(&ws.join("crates/base/src/alpha.rs"), "pub fn one() {}\n");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    land(&ws);

    write(
        &ws.join("crates/base/beta.napl"),
        &prompt("beta", "The second."),
    );
    write(
        &ws.join("crates/base/src/beta.rs"),
        "pub fn commands() {}\n",
    );
    let entry = ws.join("crates/base/src/lib.rs");
    write(
        &entry,
        "pub mod alpha;\npub mod beta;\npub mod ghost;\n\npub fn registry() {\n    specs.extend_from_slice(crate::beta::commands());\n}\n",
    );
    write(
        &ws.join("crates/base/alpha.napl"),
        &prompt("alpha", "The first, again."),
    );
    land(&ws);

    let text = read(&entry);
    assert!(
        text.starts_with("pub mod alpha;\npub mod beta;\n"),
        "{text}"
    );
    assert!(text.contains("crate::beta::commands()"), "{text}");
    assert!(!text.contains("ghost"), "{text}");
}
