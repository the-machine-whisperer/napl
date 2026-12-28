//! The rest of the porcelain, over a real store: status, log, show, diff,
//! blame, lint, cost, gc, fsck, restore, and crash recovery.

mod common;

use common::{
    commit_ok, commit_receipt, draft, head, napl, napl_json, napl_source, napl_source_with_roots,
    read, rust_candidate, scratch, write, Scratch,
};
use serde_json::json;
use std::path::PathBuf;

const BASE_LIB: &str = "pub fn greet() -> &'static str { \"hi\" }\n";

fn one_module(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let workspace = scratch.root.join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    napl_source(&workspace, "base", &[], "Expose a greeting.");
    (scratch, workspace)
}

fn committed(label: &str) -> (Scratch, PathBuf, serde_json::Value) {
    let (scratch, ws) = one_module(label);
    let candidate = rust_candidate(&scratch, "base", "base", BASE_LIB);
    let payload = commit_ok(&scratch, &ws, "base", "base", &candidate);
    (scratch, ws, payload)
}

#[test]
fn status_classifies_without_mutating() {
    let (_scratch, ws, _) = committed("status");
    let before = head(&ws);
    let report = napl_json(&ws, &["status", "rust"]);
    assert_eq!(report["target"], json!("rust"));
    let module = &report["modules"][0];
    assert_eq!(module["module"], json!("base"));
    assert_eq!(module["pending"], json!(false));
    assert_eq!(head(&ws), before, "status wrote nothing");
}

#[test]
fn status_marks_an_edited_module_pending() {
    let (_scratch, ws, _) = committed("status-pending");
    napl_source(&ws, "base", &[], "Expose a different greeting.");
    let report = napl_json(&ws, &["status", "rust"]);
    assert_eq!(report["pending"], json!(["base"]));
    assert_eq!(report["modules"][0]["pending"], json!(true));
}

#[test]
fn log_lists_history_and_narrows_to_one_module() {
    let (scratch, ws, _) = committed("log");
    napl_source(&ws, "other", &[], "Another module.");
    let other = rust_candidate(&scratch, "other", "other", "pub fn other() {}\n");
    commit_ok(&scratch, &ws, "other", "other", &other);

    let all = napl_json(&ws, &["log"]);
    assert_eq!(all["entries"].as_array().unwrap().len(), 2);
    assert_eq!(all["entries"][0]["ordinal"], json!(0));
    assert_eq!(all["entries"][1]["ordinal"], json!(1));

    let narrowed = napl_json(&ws, &["log", "--module", "other"]);
    let entries = narrowed["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["module"], json!("other"));
}

#[test]
fn show_and_cat_file_inspect_one_object() {
    let (_scratch, ws, payload) = committed("show");
    let transition = payload["transition"].as_str().unwrap();
    let described = napl_json(&ws, &["show", transition]);
    assert_eq!(described["kind"], json!("transition"));
    assert_eq!(described["body"]["module"], json!("base"));

    let raw = napl(&ws, &["cat-file", transition]);
    assert_eq!(raw.exit_code, 0);
    let parsed: serde_json::Value = serde_json::from_slice(&raw.stdout).unwrap();
    assert_eq!(parsed["module"], json!("base"));
}

#[test]
fn show_refuses_a_name_that_is_not_an_object() {
    let (_scratch, ws, _) = committed("show-bad");
    let result = napl(&ws, &["show", "not-a-hash"]);
    assert_eq!(result.exit_code, 25, "store-integrity exits 25");
}

#[test]
fn diff_renders_working_tree_drift_as_a_canonical_byte_stable_patch() {
    let (_scratch, ws, _) = committed("diff");
    assert_eq!(napl_json(&ws, &["diff", "rust"])["patch"], json!(""));

    write(
        &ws.join("crates/base/src/api.rs"),
        "pub fn greet() -> &'static str { \"touched\" }\n",
    );
    let first = napl(&ws, &["diff", "rust"]).stdout;
    let second = napl(&ws, &["diff", "rust"]).stdout;
    assert_eq!(first, second, "the patch is byte stable");

    let report: serde_json::Value = serde_json::from_slice(&first).unwrap();
    let patch = report["patch"].as_str().unwrap();
    assert!(!patch.is_empty());
    assert!(patch.contains("--- a/crates/base/src/api.rs"));
    assert!(patch.contains("+pub fn greet() -> &'static str { \"touched\" }"));
}

#[test]
fn blame_traces_patched_lines_and_coarsens_over_a_rewrite() {
    let (scratch, ws) = one_module("blame");
    let first = rust_candidate(
        &scratch,
        "first",
        "base",
        "pub fn one() {}\npub fn two() {}\npub fn three() {}\n",
    );
    let a = commit_ok(&scratch, &ws, "first", "base", &first);

    let second = rust_candidate(
        &scratch,
        "second",
        "base",
        "pub fn one() {}\npub fn two_patched() {}\npub fn three() {}\n",
    );
    let b = commit_ok(&scratch, &ws, "second", "base", &second);

    let report = napl_json(&ws, &["blame", "crates/base/src/api.rs"]);
    let owners: Vec<&str> = report["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line["transition"].as_str().unwrap())
        .collect();
    assert_eq!(
        owners,
        vec![
            a["transition"].as_str().unwrap(),
            b["transition"].as_str().unwrap(),
            a["transition"].as_str().unwrap(),
        ],
        "surviving lines keep their ancestry"
    );

    let rewrite = rust_candidate(
        &scratch,
        "rewrite",
        "base",
        "pub fn alpha() {}\npub fn beta() {}\n",
    );
    let c = commit_ok(&scratch, &ws, "rewrite", "base", &rewrite);
    let after = napl_json(&ws, &["blame", "crates/base/src/api.rs"]);
    assert!(after["lines"]
        .as_array()
        .unwrap()
        .iter()
        .all(|line| line["transition"] == c["transition"]));
}

#[test]
fn lint_refuses_the_unreachable_analysis_without_declared_roots() {
    let (_scratch, ws) = one_module("lint-refuse");
    napl_source(&ws, "orphan", &[], "An orphan.");
    let result = napl(&ws, &["lint", "rust"]);
    assert_eq!(result.exit_code, 2);
    assert!(result.stdout.is_empty(), "a refusal writes no stdout");

    let refusal = napl::lint::refusal_json(json!({ "findings": [], "scope": "source syntax" }));
    assert_eq!(refusal["unreachableAnalysis"], json!("refused"));
    assert_eq!(refusal["scope"], json!("graph"));
    assert_eq!(refusal["sourceSyntax"]["scope"], json!("source syntax"));
    assert_eq!(refusal["missing"], json!("roots"));
    assert!(refusal["declaration"].as_str().unwrap().contains("roots:"));
    assert!(refusal["detail"].as_str().unwrap().contains("roots"));
    assert!(
        refusal.get("findings").is_none(),
        "the findings field is absent on refusal"
    );
}

#[test]
fn lint_with_declared_roots_proposes_removal_and_never_auto_applies() {
    let scratch = scratch("lint-roots");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    napl_source_with_roots(&ws, "main_module", &[], &["main_module"], "The root.");
    napl_source(&ws, "orphan", &[], "An orphan.");

    let report = napl_json(&ws, &["lint", "rust"]);
    assert_eq!(report["unreachableAnalysis"], json!("performed"));
    let finding = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["kind"] == json!("unreachable-module"))
        .expect("the orphan is reported");
    assert_eq!(finding["module"], json!("orphan"));
    assert_eq!(finding["autoFixable"], json!(false));
    assert!(
        finding["cascade"].is_array(),
        "a cascade preview is present"
    );
    assert!(ws.join("crates/orphan/orphan.napl").exists());
}

#[test]
fn lint_fix_drops_an_unreferenced_dependency_through_the_guarded_commit_path() {
    let scratch = scratch("lint-fix");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    napl_source(&ws, "used", &[], "Exposes something.");
    napl_source_with_roots(
        &ws,
        "holder",
        &["used"],
        &["holder"],
        "Declares a dep it never names.",
    );

    let used = rust_candidate(&scratch, "used", "used", "pub fn exported_thing() {}\n");
    commit_ok(&scratch, &ws, "used", "used", &used);
    let holder = rust_candidate(&scratch, "holder", "holder", "pub fn local_only() {}\n");
    commit_ok(&scratch, &ws, "holder", "holder", &holder);

    let before = napl_json(&ws, &["lint", "rust"]);
    assert!(before["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["kind"] == json!("unused-dependency") && f["autoFixable"] == json!(true)));

    let fixed = napl(&ws, &["lint", "rust", "--fix"]);
    assert_eq!(
        fixed.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&fixed.stdout)
    );
    let payload: serde_json::Value = serde_json::from_slice(&fixed.stdout).unwrap();
    let applied = payload["applied"].as_array().unwrap();
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0]["outcome"], json!("success"));
    assert!(
        applied[0]["transition"].is_string(),
        "a transition was recorded"
    );

    let source = read(&ws.join("crates/holder/holder.napl"));
    assert!(source.contains("deps: []"), "{source}");
    assert!(source.contains("module: holder"), "no line was removed");
}

#[test]
fn cost_is_byte_identical_across_runs_and_unknown_for_an_unknown_model() {
    let (scratch, ws) = one_module("cost");
    let candidate = rust_candidate(&scratch, "base", "base", BASE_LIB);
    let receipt = draft(
        &scratch,
        &ws,
        "base",
        "base",
        &candidate,
        Some(json!({
            "usage": { "input": 1_000_000, "model": "totally-unknown-model", "output": 1000 }
        })),
    );
    let result = commit_receipt(&ws, &receipt, &candidate);
    assert_eq!(result.exit_code, 0);
    let payload: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    let receipt_name = payload["receipt"].as_str().unwrap().to_string();

    // The commit repacked, and the repack subsumes the sweep. The receipt object
    // that carries the reported telemetry survives it: no reachable object spells
    // its name, but a reachable transition names its semantic identity, and that
    // is an edge.
    assert_eq!(
        napl(&ws, &["show", &receipt_name]).exit_code,
        0,
        "the commit's own receipt is still readable after the repack"
    );

    let first = napl(&ws, &["cost", &receipt_name]).stdout;
    let second = napl(&ws, &["cost", &receipt_name]).stdout;
    assert_eq!(first, second, "cost reports are byte identical");

    let report: serde_json::Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(report["lines"][0]["costUsd"], json!("unknown"));
    assert_eq!(report["totals"]["unknownModelLines"], json!(1));
    assert_eq!(report["pricing"]["version"], json!(1));
}

#[test]
fn gc_never_deletes_anything_reachable_from_the_head() {
    let (scratch, ws, payload) = committed("gc");
    let store = napl::disk::open(&ws);
    let unreachable = napl::disk::publish(
        &store,
        napl_store::store_hash::ObjectKind::Blob,
        b"nobody references me",
        "test",
    )
    .unwrap();

    let planned = napl_json(&ws, &["gc"]);
    let swept: Vec<&str> = planned["swept"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect();
    assert!(swept.contains(&unreachable.as_str()));
    assert!(!swept.contains(&payload["transition"].as_str().unwrap()));
    assert!(!swept.contains(&payload["surfaceHash"].as_str().unwrap()));

    napl_json(&ws, &["gc", "--apply"]);
    assert_eq!(napl(&ws, &["show", &unreachable]).exit_code, 25);
    assert_eq!(
        napl(&ws, &["show", payload["transition"].as_str().unwrap()]).exit_code,
        0
    );
    assert_eq!(
        napl(&ws, &["fsck"]).exit_code,
        0,
        "the store is still healthy"
    );
    let _ = scratch;
}

#[test]
fn fsck_is_clean_on_a_healthy_store_and_loud_on_a_corrupted_one() {
    let (_scratch, ws, payload) = committed("fsck");
    let clean = napl(&ws, &["fsck"]);
    assert_eq!(clean.exit_code, 0);
    let report: serde_json::Value = serde_json::from_slice(&clean.stdout).unwrap();
    assert_eq!(report["healthy"], json!(true));

    // The commit packed the transition, so the corruption goes in as the loose
    // file that shadows it: a store is the sum of its packs and its loose files,
    // and a loose file whose bytes miss its name is exactly the damage fsck is
    // for.
    let transition = payload["transition"].as_str().unwrap();
    let path = ws
        .join(".napl/store/objects")
        .join(&transition[..2])
        .join(&transition[2..]);
    let store = napl::disk::open(&ws);
    let mut bytes = napl::store_view::ObjectSource::envelope(&store, transition)
        .unwrap()
        .expect("the transition is in the store");
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, &bytes).unwrap();

    let dirty = napl(&ws, &["fsck"]);
    assert_eq!(dirty.exit_code, 25, "fsck exits non-zero on corruption");
    let report: serde_json::Value = serde_json::from_slice(&dirty.stdout).unwrap();
    assert_eq!(report["healthy"], json!(false));
    assert!(report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["kind"] == json!("hash-mismatch")));
}

#[test]
fn restore_installs_an_unambiguous_move_and_blocks_on_ambiguity() {
    let (scratch, ws) = one_module("restore");
    let candidate = rust_candidate(&scratch, "base", "base", BASE_LIB);
    commit_ok(&scratch, &ws, "base", "base", &candidate);

    std::fs::rename(
        ws.join("crates/base/src/api.rs"),
        ws.join("crates/base/src/moved.rs"),
    )
    .unwrap();
    let plan = napl_json(&ws, &["restore", "rust"]);
    assert_eq!(plan["outcome"], json!("plan"));
    let step = &plan["steps"][0];
    assert_eq!(step["op"], json!("move"));
    assert_eq!(step["from"], json!("crates/base/src/moved.rs"));
    assert_eq!(step["to"], json!("crates/base/src/api.rs"));

    napl_json(&ws, &["restore", "rust", "--apply"]);
    assert_eq!(read(&ws.join("crates/base/src/api.rs")), BASE_LIB);
    assert!(!ws.join("crates/base/src/moved.rs").exists());

    std::fs::rename(
        ws.join("crates/base/src/api.rs"),
        ws.join("crates/base/src/one.rs"),
    )
    .unwrap();
    write(&ws.join("crates/base/src/two.rs"), BASE_LIB);
    let blocked = napl_json(&ws, &["restore", "rust"]);
    assert_eq!(blocked["outcome"], json!("blocked"));
    assert_eq!(blocked["path"], json!("crates/base/src/api.rs"));
    assert_eq!(
        blocked["candidates"],
        json!(["crates/base/src/one.rs", "crates/base/src/two.rs"])
    );
}

#[test]
fn a_crash_between_the_pointer_swap_and_the_install_leaves_a_deterministic_plan() {
    let (scratch, ws, payload) = committed("recover");
    let snapshot = head(&ws).expect("head exists");
    let installed = read(&ws.join("crates/base/src/api.rs"));

    let store = napl::disk::open(&ws);
    let blob = napl_store::store_hash::object_name(
        napl_store::store_hash::ObjectKind::Blob,
        installed.as_bytes(),
    );
    let marker = napl_store::store_txn_core::CommitMarker {
        domain: "base".to_string(),
        owner: payload["transition"].as_str().unwrap().to_string(),
        snapshot: snapshot.clone(),
        steps: vec![napl_store::store_txn_core::InstallStep::WriteFile {
            path: "crates/base/src/api.rs".to_string(),
            hash: blob,
            mode: napl_store::store_tree::FILE_MODE,
        }],
    };
    napl::disk::write_marker(&store, &marker).unwrap();
    std::fs::remove_file(ws.join("crates/base/src/api.rs")).unwrap();

    let first = napl_json(&ws, &["recover"]);
    assert_eq!(first["applied"], json!([snapshot]));
    assert_eq!(read(&ws.join("crates/base/src/api.rs")), installed);
    assert_eq!(head(&ws), Some(snapshot), "semantic state is unchanged");

    let second = napl_json(&ws, &["recover"]);
    assert_eq!(second["applied"], json!([]));
    assert_eq!(
        napl(&ws, &["fsck"]).exit_code,
        0,
        "the store stayed readable"
    );
    let _ = scratch;
}

#[test]
fn a_successful_commit_leaves_no_marker_behind() {
    let (_scratch, ws, _) = committed("no-marker");
    let store = napl::disk::open(&ws);
    assert_eq!(
        napl::disk::marker_snapshots(&store).unwrap(),
        Vec::<String>::new()
    );
}

#[test]
fn gc_takes_no_lock_and_never_blocks_a_writer() {
    let (scratch, ws, _) = committed("gc-concurrent");
    let store = napl::disk::open(&ws);

    let held = napl::disk::take_lock(&store, napl::disk::POINTER_LOCK).unwrap();
    let planned = napl(&ws, &["gc"]);
    assert_eq!(
        planned.exit_code, 0,
        "gc runs while a writer holds the lock"
    );
    let applied = napl(&ws, &["gc", "--apply"]);
    assert_eq!(applied.exit_code, 0, "the sweep runs too");
    napl::disk::release_lock(held).unwrap();

    napl_source(&ws, "other", &[], "Another module.");
    let other = rust_candidate(&scratch, "other", "other", "pub fn other() {}\n");
    commit_ok(&scratch, &ws, "other", "other", &other);
    assert_eq!(napl(&ws, &["fsck"]).exit_code, 0);
}

#[test]
fn a_contended_module_lock_is_reported_as_lock_contended() {
    let (scratch, ws) = one_module("contended");
    let store = napl::disk::init(&ws).unwrap();
    let held = napl::disk::take_lock(&store, &napl::commit::lock_key("rust", "base")).unwrap();

    let candidate = rust_candidate(&scratch, "base", "base", BASE_LIB);
    let receipt = draft(&scratch, &ws, "base", "base", &candidate, None);
    let result = commit_receipt(&ws, &receipt, &candidate);
    assert_eq!(result.exit_code, 13, "lock-contended exits 13");
    let payload: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(payload["outcome"], json!("lock-contended"));
    assert_eq!(payload["retryable"], json!(true));
    assert_eq!(head(&ws), None);

    napl::disk::release_lock(held).unwrap();
    let retried = commit_receipt(&ws, &receipt, &candidate);
    assert_eq!(retried.exit_code, 0);
}

#[test]
fn evidence_verdicts_are_reported_without_changing_what_installs() {
    let (scratch, ws) = one_module("evidence-report");
    let candidate = rust_candidate(&scratch, "base", "base", BASE_LIB);
    let reported = json!({
        "evidence": [
            { "body": "{\"type\":\"result\",\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}",
              "mediaType": "application/vnd.claude-cli+json" },
            { "body": "{malformed", "mediaType": "application/vnd.claude-cli+json" },
            { "body": "{}", "mediaType": "application/x-unknown" },
        ]
    });
    let receipt = draft(&scratch, &ws, "base", "base", &candidate, Some(reported));
    let result = commit_receipt(&ws, &receipt, &candidate);
    assert_eq!(
        result.exit_code, 0,
        "invalid evidence stays visible rather than blocking the commit"
    );
    let payload: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    let outcomes: Vec<&str> = payload["evidence"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, vec!["validated", "invalid", "unsupported"]);
    assert_eq!(read(&ws.join("crates/base/src/api.rs")), BASE_LIB);
}

#[test]
fn the_binaries_spawn_no_process_and_name_no_provider() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    let mut sources: Vec<PathBuf> = Vec::new();
    collect_rust_files(std::path::Path::new(root), &mut sources);
    assert!(sources.len() > 10, "the scan found the crate sources");

    for path in sources {
        let text = std::fs::read_to_string(&path).unwrap();
        let file = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let spawns_by_contract = file == "agent.rs";
        let clock_by_contract = file == "clock.rs"
            && path.parent().and_then(|dir| dir.file_name())
                == Some(std::ffi::OsStr::new("event_store"));
        let env_by_contract = file == "hook.rs";
        let installer_env_by_contract = file == "env.rs"
            && path.parent().and_then(|dir| dir.file_name())
                == Some(std::ffi::OsStr::new("installers"));
        let environ_by_contract = file == "presence.rs"
            && path.parent().and_then(|dir| dir.file_name())
                == Some(std::ffi::OsStr::new("review"));
        let gate_env_by_contract = file == "precommit.rs"
            && path.parent().and_then(|dir| dir.file_name())
                == Some(std::ffi::OsStr::new("review"));
        for forbidden in [
            "SystemTime::now",
            "Instant::now",
            "anthropic",
            "openai",
            "api_key",
            "apiKey",
        ] {
            if clock_by_contract && forbidden == "SystemTime::now" {
                continue;
            }
            assert!(
                !text.contains(forbidden),
                "{} names {forbidden}",
                path.display()
            );
        }
        if !spawns_by_contract {
            assert_eq!(
                process_spawn_spelling(&text),
                None,
                "{} spawns a process",
                path.display()
            );
        }
        if environ_by_contract {
            assert_eq!(
                proc_environ_reads(&text),
                1,
                "{} reads a process environment other than the one /proc/self/environ lookup the harness probe allows",
                path.display()
            );
            assert!(
                text.contains("std::fs::read(\"/proc/self/environ\")"),
                "{} reads a process environment other than /proc/self/environ",
                path.display()
            );
            assert_eq!(
                declared_harness_markers(&text),
                Some((
                    HARNESS_MARKER_COUNT,
                    HARNESS_MARKERS.map(str::to_string).to_vec()
                )),
                "{} changed the closed harness marker list the probe pins",
                path.display()
            );
        } else {
            assert_eq!(
                proc_environ_reads(&text),
                0,
                "{} reads a process environment through /proc",
                path.display()
            );
        }
        let procargs_by_contract = file == "darwin_sys.rs"
            && path.parent().and_then(|dir| dir.file_name())
                == Some(std::ffi::OsStr::new("review"));
        assert_eq!(
            text.contains("KERN_PROCARGS2"),
            procargs_by_contract,
            "{}: only the macOS presence probe reads process arguments and environments through sysctl",
            path.display()
        );
        let reads = text.matches("std::env::var").count();
        if file == "capture.rs" {
            assert_eq!(
                reads,
                1,
                "{} reads the environment more than the one session lookup the contract allows",
                path.display()
            );
            assert!(
                text.contains("std::env::var(SESSION_VARIABLE)"),
                "{} reads an environment variable other than the session window",
                path.display()
            );
        } else if env_by_contract {
            assert_eq!(
                reads, 3,
                "{} reads the environment more than the three data-home lookups the hook contract allows",
                path.display()
            );
            assert!(
                text.contains("std::env::var_os(\"XDG_DATA_HOME\")")
                    && text.contains("std::env::var_os(\"HOME\")")
                    && text.contains("std::env::var_os(\"LOCALAPPDATA\")"),
                "{} reads an environment variable other than the data home",
                path.display()
            );
        } else if file == "principal.rs" {
            assert_eq!(
                reads, 3,
                "{} reads the environment more than the two lookups that place git's own config files and the one that spells the working directory as git does",
                path.display()
            );
            assert!(
                text.contains("std::env::var_os(\"XDG_CONFIG_HOME\")")
                    && text.contains("std::env::var_os(\"HOME\")")
                    && text.contains("std::env::var_os(\"PWD\")"),
                "{} reads an environment variable other than the config home and PWD",
                path.display()
            );
        } else if gate_env_by_contract {
            assert_eq!(
                reads,
                GATE_VARIABLES.len(),
                "{} reads the environment more than the index git names and the two session ids",
                path.display()
            );
            for variable in GATE_VARIABLES {
                assert!(
                    text.contains(&format!("std::env::var_os(\"{variable}\")")),
                    "{} no longer reads exactly {GATE_VARIABLES:?}",
                    path.display()
                );
            }
        } else if installer_env_by_contract {
            assert_eq!(
                reads,
                INSTALLER_VARIABLES.len(),
                "{} reads the environment more than the lookups the installers and doctor allow",
                path.display()
            );
            for variable in INSTALLER_VARIABLES {
                assert!(
                    text.contains(&format!("std::env::var_os(\"{variable}\")")),
                    "{} no longer reads exactly {INSTALLER_VARIABLES:?}",
                    path.display()
                );
            }
        } else {
            assert_eq!(reads, 0, "{} reads the environment", path.display());
        }
    }
}

/// `napl init` and `napl doctor` are host setup, not semantic paths: they find
/// the git config, the event store and the napl the harness hooks will run.
const INSTALLER_VARIABLES: [&str; 4] = ["HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "PATH"];

/// What `napl precommit` asks git and the harness: which index is being
/// committed, and whose running turn is committing it.
const GATE_VARIABLES: [&str; 3] = [
    "GIT_INDEX_FILE",
    "CLAUDE_CODE_SESSION_ID",
    "CODEX_THREAD_ID",
];

const HARNESS_MARKER_COUNT: usize = 11;

const HARNESS_MARKERS: [&str; HARNESS_MARKER_COUNT] = [
    "AI_AGENT",
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CODEX_MANAGED_BY_NPM",
    "CODEX_SANDBOX",
    "COPILOT_AGENT",
    "CURSOR_AGENT",
    "CURSOR_TRACE_ID",
    "GITHUB_COPILOT_CLI",
    "NAPL_HARNESS",
    "OPENCODE",
];

fn proc_environ_reads(text: &str) -> usize {
    if text.contains("/proc/") {
        text.matches("/environ").count()
    } else {
        0
    }
}

fn declared_harness_markers(text: &str) -> Option<(usize, Vec<String>)> {
    let declaration = text.split("HARNESS_MARKERS: [&str; ").nth(1)?;
    let (length, rest) = declaration.split_once("] = [")?;
    let (body, _) = rest.split_once("];")?;
    let entries = body
        .split(',')
        .map(|entry| entry.trim().trim_matches('"').to_string())
        .filter(|entry| !entry.is_empty())
        .collect();
    Some((length.trim().parse().ok()?, entries))
}

/// Every spelling that reaches the one type able to spawn a child process.
///
/// A `use` line, a partially qualified path through the `process` module, and the
/// fully qualified path all pass through `process::Command`, so that substring is
/// the whole detector, plus the `Command as Alias` rename which still has to name
/// the path to rename it. The bare token `Command::new` is deliberately absent:
/// `clap::Command` builds a grammar, not a child, and banning the token rather
/// than the type forced the parser to hide behind an alias, which traded a real
/// guarantee for a name collision.
const PROCESS_SPAWN_SPELLINGS: [&str; 1] = ["process::Command"];

/// The first process-spawn spelling a source text names, or `None`.
fn process_spawn_spelling(text: &str) -> Option<&'static str> {
    PROCESS_SPAWN_SPELLINGS
        .into_iter()
        .find(|spelling| text.contains(spelling))
}

#[test]
fn the_spawn_gate_catches_a_real_process_command_in_every_spelling() {
    for spelling in [
        "use std::process::Command;",
        "use std::process::Command as Child;",
        "let _ = std::process::Command::new(\"sh\").status();",
        "use std::process; let _ = process::Command::new(\"sh\").status();",
    ] {
        assert_eq!(
            process_spawn_spelling(spelling),
            Some("process::Command"),
            "the gate missed {spelling:?}"
        );
    }
    for innocent in [
        "let command = clap::Command::new(spec.name);",
        "use clap::Command; let c = Command::new(\"napl\");",
        "pub struct CommandSpec { pub name: &'static str }",
    ] {
        assert_eq!(
            process_spawn_spelling(innocent),
            None,
            "the gate false-positived on {innocent:?}"
        );
    }
}

fn collect_rust_files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn a_head_that_is_not_a_snapshot_name_is_refused_and_teaches_the_merge_that_wrote_it() {
    let (_scratch, ws, _) = committed("head-conflicted");
    let pointer = ws.join(".napl/store/HEAD");
    let snapshot = std::fs::read_to_string(&pointer).unwrap();
    write(
        &pointer,
        "<<<<<<< HEAD\nabc123\n=======\ndef456\n>>>>>>> other\n",
    );

    let status = napl(&ws, &["status"]);
    assert_ne!(
        status.exit_code, 0,
        "a pointer full of markers is not a head"
    );
    let payload: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(payload["outcome"], json!("store-integrity"));
    let detail = payload["detail"].as_str().expect("the refusal explains");
    assert!(
        detail.contains("merge"),
        "and it names the merge that most likely wrote it: {detail}"
    );
    assert!(
        detail.contains("both sides"),
        "teaching that either side resolves, because a merge's store holds both: {detail}"
    );

    write(&pointer, &snapshot);
    assert_eq!(
        napl(&ws, &["status"]).exit_code,
        0,
        "and choosing a side is the whole resolution"
    );
}

#[test]
fn restore_leaves_a_healthy_workspace_alone_and_re_derives_the_entry_projection() {
    let (scratch, ws) = one_module("restore-projection");
    let candidate = rust_candidate(&scratch, "base", "base", BASE_LIB);
    commit_ok(&scratch, &ws, "base", "base", &candidate);
    write(
        &ws.join("crates/base/Cargo.toml"),
        "[package]\nname = \"base\"\n",
    );
    write(
        &ws.join("crates/base/src/uncommitted.rs"),
        "pub fn wip() {}\n",
    );
    let entry = ws.join("crates/base/src/lib.rs");
    let derived = read(&entry);
    let prompt = read(&ws.join("crates/base/base.napl"));

    let plan = napl_json(&ws, &["restore", "rust"]);
    assert_eq!(plan["outcome"], json!("plan"));
    assert_eq!(plan["steps"], json!([]));
    let idle = napl_json(&ws, &["restore", "rust", "--apply"]);
    assert_eq!(idle["outcome"], json!("applied"));
    assert_eq!(idle["steps"], json!([]));

    for damaged in [None, Some("pub mod nothing;\n")] {
        match damaged {
            None => std::fs::remove_file(&entry).unwrap(),
            Some(text) => write(&entry, text),
        }
        let applied = napl_json(&ws, &["restore", "rust", "--apply"]);
        assert_eq!(applied["outcome"], json!("applied"));
        assert_eq!(applied["steps"].as_array().unwrap().len(), 1);
        assert_eq!(applied["steps"][0]["op"], json!("write"));
        assert_eq!(applied["steps"][0]["path"], json!("crates/base/src/lib.rs"));
        assert_eq!(read(&entry), derived);
    }

    assert_eq!(read(&ws.join("crates/base/base.napl")), prompt);
    assert!(ws.join("crates/base/Cargo.toml").exists());
    assert!(ws.join("crates/base/src/uncommitted.rs").exists());
}

#[test]
fn restore_keeps_the_entry_projection_of_a_crate_at_the_workspace_root() {
    let scratch = scratch("restore-root");
    let ws = scratch.root.join("ws");
    write(
        &ws.join("greeting.napl"),
        "---\nmodule: greeting\ndeps: []\ntargets: [rust]\n---\nExpose a greeting.\n",
    );
    let candidate = scratch.root.join("candidate-greeting");
    write(&candidate.join("src/greeting.rs"), BASE_LIB);
    commit_ok(&scratch, &ws, "greeting", "greeting", &candidate);

    let applied = napl_json(&ws, &["restore", "rust", "--apply"]);
    assert_eq!(applied["steps"], json!([]));
    assert_eq!(read(&ws.join("src/lib.rs")), "pub mod greeting;\n");
}

fn second_module(scratch: &Scratch, ws: &std::path::Path) -> serde_json::Value {
    napl_source(ws, "other", &[], "Another module.");
    let other = rust_candidate(scratch, "other", "other", "pub fn other() {}\n");
    commit_ok(scratch, ws, "other", "other", &other)
}

fn notes_of(ws: &std::path::Path, transition: &str) -> Vec<String> {
    napl_json(ws, &["show", transition])["notes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|note| note["note"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn a_note_survives_commits_gc_and_a_head_that_moves_back() {
    let (scratch, ws, first) = committed("notes-survive");
    let first_head = head(&ws).unwrap();
    let first_transition = first["transition"].as_str().unwrap();
    napl_json(
        &ws,
        &["notes", "add", "--to", first_transition, "--note", "early"],
    );
    let second = second_module(&scratch, &ws);
    let second_transition = second["transition"].as_str().unwrap();
    napl_json(
        &ws,
        &["notes", "add", "--to", second_transition, "--note", "late"],
    );
    assert_eq!(
        napl_json(&ws, &["log"])["entries"][0]["noteCount"],
        json!(1)
    );
    napl_json(&ws, &["gc", "--apply"]);
    assert_eq!(notes_of(&ws, second_transition), ["late"]);

    write(&ws.join(".napl/store/HEAD"), &format!("{first_head}\n"));
    napl_json(&ws, &["gc", "--apply"]);
    assert_eq!(notes_of(&ws, first_transition), ["early"]);
    assert_eq!(notes_of(&ws, second_transition), ["late"]);
    assert_eq!(napl_json(&ws, &["fsck"])["healthy"], json!(true));

    let absent = "0".repeat(64);
    write(
        &ws.join(".napl/store/notes")
            .join(format!("{first_transition}.json")),
        &format!("[\"{absent}\"]"),
    );
    let report = napl(&ws, &["fsck"]);
    assert_eq!(report.exit_code, 25);
    let report: serde_json::Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(
        report["findings"],
        json!([{ "from": first_transition, "kind": "missing-object", "missing": absent }])
    );
}

fn loose_path(ws: &std::path::Path, name: &str) -> PathBuf {
    ws.join(".napl/store/objects")
        .join(&name[..2])
        .join(&name[2..])
}

fn only_pack(ws: &std::path::Path) -> PathBuf {
    std::fs::read_dir(ws.join(".napl/store/objects/pack"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "naplpack"))
        .expect("the commit packed the store")
}

#[test]
fn a_staging_file_a_crash_left_linked_is_never_written_through_and_is_swept() {
    let (scratch, ws, payload) = committed("stale-staging");
    let transition = payload["transition"].as_str().unwrap();
    let tmp = ws.join(".napl/store/tmp");
    std::fs::create_dir_all(&tmp).unwrap();

    let note = napl_json(&ws, &["notes", "add", "--to", transition, "--note", "one"]);
    std::fs::hard_link(
        loose_path(&ws, note["note"].as_str().unwrap()),
        tmp.join(format!("{transition}.object")),
    )
    .unwrap();
    napl_json(&ws, &["notes", "add", "--to", transition, "--note", "two"]);
    assert_eq!(napl_json(&ws, &["fsck"])["healthy"], json!(true));

    let pack = only_pack(&ws);
    let packed = std::fs::read(&pack).unwrap();
    let witness = scratch.root.join("witness");
    std::fs::hard_link(&pack, &witness).unwrap();
    std::fs::hard_link(&pack, tmp.join("gc.naplpack")).unwrap();
    second_module(&scratch, &ws);
    assert_eq!(std::fs::read(&witness).unwrap(), packed);

    napl_json(&ws, &["gc", "--apply"]);
    assert_eq!(std::fs::read_dir(&tmp).unwrap().count(), 0);
    let mut notes = notes_of(&ws, transition);
    notes.sort();
    assert_eq!(notes, ["one", "two"]);
}
