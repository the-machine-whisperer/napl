//! The query surface: the canonical document, `napl q`, and `napl prompt`.
//! These prove the vectors the query prompt pins.

mod common;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{commit_with_attribution, display, napl_source, rust_candidate, scratch, Scratch};
use napl::document::build_document;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_napl");

/// Run the built binary against a workspace with optional stdin, returning
/// (exit code, stdout, stderr).
fn run(ws: &Path, args: &[&str], stdin: Option<&str>) -> (i32, String, String) {
    let mut command = Command::new(BIN);
    command.arg("--workspace").arg(display(ws));
    for arg in args {
        command.arg(arg);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("the napl binary spawns");
    {
        let mut sink = child.stdin.take().expect("stdin is piped");
        if let Some(text) = stdin {
            let written = sink.write_all(text.as_bytes());
            let refused_unread =
                |err: &std::io::Error| err.kind() == std::io::ErrorKind::BrokenPipe;
            assert!(
                written.as_ref().err().is_none_or(refused_unread),
                "{written:?}"
            );
        }
    }
    let out = child.wait_with_output().expect("the binary runs to completion");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn attribution(module: &str, prompt_end: u32, file_end: u32) -> String {
    format!(
        "module: {module}\ntarget: rust\nentries:\n  - promptLines:\n      - 1\n      - {prompt_end}\n    file: crates/{module}/src/api.rs\n    lines:\n      - 1\n      - {file_end}\n    note: the api\n"
    )
}

/// Two committed modules with fresh attribution, so the document has content.
fn two_committed(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    napl_source(&ws, "base", &[], "Expose a greeting.");
    napl_source(&ws, "consumer", &[], "Shout the greeting.");
    let base = rust_candidate(&scratch, "base", "base", "pub fn greet() {}\n");
    let consumer = rust_candidate(&scratch, "consumer", "consumer", "pub fn shout() {}\n");
    let ok = commit_with_attribution(&scratch, &ws, "base", "base", &base, &attribution("base", 1, 1));
    assert_eq!(ok.exit_code, 0, "{}", String::from_utf8_lossy(&ok.stdout));
    let ok = commit_with_attribution(&scratch, &ws, "consumer", "consumer", &consumer, &attribution("consumer", 1, 1));
    assert_eq!(ok.exit_code, 0, "{}", String::from_utf8_lossy(&ok.stdout));
    (scratch, ws)
}

/// The pinned document case, spelled the only way the amended grammar allows:
/// identity is explicit, so the whole document comes from `napl q .`.
#[test]
fn q_with_the_identity_expression_emits_the_document_byte_stably() {
    let (_s, ws) = two_committed("q-doc");
    let (c1, first, _) = run(&ws, &["q", "."], None);
    let (_c2, second, _) = run(&ws, &["q", "."], None);
    assert_eq!(c1, 0);
    assert_eq!(first, second, "the document is byte stable");
    let doc: Value = serde_json::from_str(&first).unwrap();
    let mut keys: Vec<&str> = doc.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, vec!["docVersion", "head", "history", "modules", "state"]);
    assert_eq!(doc["docVersion"], json!(1));
}

#[test]
fn q_evaluates_an_expression_over_the_document() {
    let (_s, ws) = two_committed("q-expr");
    let (code, out, _) = run(&ws, &["q", ".modules[].name"], None);
    assert_eq!(code, 0);
    let names: Vec<&str> = out.lines().collect();
    assert_eq!(names, vec!["\"base\"", "\"consumer\""]);
}

#[test]
fn q_accepts_the_compact_flag_as_a_synonym_of_the_default_output() {
    let (_s, ws) = two_committed("q-compact");
    let (plain_code, plain, _) = run(&ws, &["q", ".pending"], None);
    let (short_code, short, _) = run(&ws, &["q", "-c", ".pending"], None);
    let (long_code, long, _) = run(&ws, &["q", "--compact-output", ".pending"], None);
    assert_eq!(
        vec![plain_code, short_code, long_code],
        vec![0, 0, 0],
        "the compact flag never errors"
    );
    assert_eq!(plain, short, "-c leaves the default output unchanged");
    assert_eq!(plain, long, "--compact-output leaves the default output unchanged");
}

#[test]
fn q_without_an_expression_is_a_usage_error_teaching_the_explicit_dot() {
    let (_s, ws) = two_committed("q-bare");
    for args in [vec!["q"], vec!["q", "-c"], vec!["q", "-r"]] {
        let (code, out, err) = run(&ws, &args, None);
        assert_eq!(code, 2, "a bare {args:?} is a usage error: {err}");
        assert!(out.is_empty(), "nothing is dumped for {args:?}: {out}");
        let payload: Value = serde_json::from_str(&err).expect("the error is canonical JSON");
        assert_eq!(payload["kind"], json!("usage"));
        let detail = payload["detail"].as_str().expect("the detail is a string");
        assert!(
            detail.contains("napl q '.'"),
            "the error teaches the explicit dot: {detail}"
        );
        assert!(
            !err.contains("docVersion"),
            "the document never leaks into the refusal: {err}"
        );
    }
}

#[test]
fn q_compact_composes_with_raw_output_changing_nothing() {
    let (_s, ws) = two_committed("q-compact-raw");
    let (raw_code, raw, _) = run(&ws, &["q", "-r", ".a", "-"], Some("{\"a\":\"x\"}"));
    let (both_code, both, _) = run(&ws, &["q", "-c", "-r", ".a", "-"], Some("{\"a\":\"x\"}"));
    assert_eq!(raw_code, 0);
    assert_eq!(both_code, 0);
    assert_eq!(raw, "x\n", "raw string output is unquoted");
    assert_eq!(raw, both, "raw output ignores the compact flag exactly as jq does");
}

#[test]
fn q_evaluates_an_expression_over_stdin_dash() {
    let (_s, ws) = two_committed("q-stdin");
    let (code, out, _) = run(&ws, &["q", ".pending", "-"], Some("{\"pending\":[\"m\"]}"));
    assert_eq!(code, 0);
    assert_eq!(out.trim(), "[\"m\"]");
}

#[test]
fn q_rejects_an_invalid_expression_without_touching_the_store() {
    let (_s, ws) = two_committed("q-bad");
    let before = std::fs::read(ws.join(".napl/store/HEAD")).unwrap();
    let (code, out, err) = run(&ws, &["q", ".[unclosed"], None);
    assert_eq!(code, 3, "expression parse exits 3");
    assert!(out.is_empty(), "no stdout on error");
    assert!(err.contains("expression"), "{err}");
    assert_eq!(std::fs::read(ws.join(".napl/store/HEAD")).unwrap(), before);
}

#[test]
fn q_refuses_impure_builtins() {
    let (_s, ws) = two_committed("q-impure");
    let (code, _out, err) = run(&ws, &["q", "now"], None);
    assert_eq!(code, 3);
    assert!(err.contains("now"), "the error names the builtin: {err}");
}

#[test]
fn q_refuses_every_clock_timezone_env_and_io_builtin() {
    let (_s, ws) = two_committed("q-impure-all");
    let refused = [
        "now",
        "env",
        "input",
        "inputs",
        "debug",
        "stderr",
        "input_line_number",
        "0 | localtime",
        "0 | strflocaltime(\"%s\")",
        "$ENV",
    ];
    for expr in refused {
        let (code, out, err) = run(&ws, &["q", expr], None);
        assert_eq!(code, 3, "expression {expr:?} must be refused with exit 3: {err}");
        assert!(out.is_empty(), "no stdout for a refused expression {expr:?}");
    }
}

#[test]
fn q_refuses_import_and_include_and_reads_no_file() {
    let (_s, ws) = two_committed("q-modules");
    std::fs::write(ws.join("secret.json"), "\"CANARYFILE\"\n").unwrap();
    std::fs::write(ws.join("secret.jq"), "def leak: \"CANARYFILE\";\n").unwrap();
    for expr in [
        "import \"secret\" as $data; $data",
        "import \"secret\" as $data; .",
        "import \"secret\" as s; s::leak",
        "include \"secret\"; leak",
        "include \"secret\" {search: \"./\"}; leak",
    ] {
        let (code, out, err) = run(&ws, &["q", expr], None);
        assert_eq!(code, 3, "{expr:?}: {err}");
        assert!(out.is_empty(), "{expr:?}: {out}");
        assert!(err.contains("import and include"), "{expr:?}: {err}");
        assert!(!err.contains("CANARYFILE"), "{expr:?}: {err}");
    }
}

/// Assert no string value anywhere in the tree begins with `/`, walking every
/// nested value so an absolute path cannot hide inside an array or object.
fn assert_no_absolute_string_value(value: &Value) {
    match value {
        Value::String(s) => assert!(
            !s.starts_with('/'),
            "a string value is an absolute path: {s:?}"
        ),
        Value::Array(items) => items.iter().for_each(assert_no_absolute_string_value),
        Value::Object(map) => map.values().for_each(assert_no_absolute_string_value),
        _ => {}
    }
}

#[test]
fn the_document_contains_no_absolute_paths() {
    let (_s, ws) = two_committed("q-abs");
    let doc = build_document(&ws).unwrap();
    let text = String::from_utf8(napl::canon::canonical_bytes(&doc)).unwrap();
    assert!(!text.contains(&display(&ws)), "no absolute workspace path leaks");
    assert_no_absolute_string_value(&doc);
}

/// A module whose body carries one `::: test` block, committed fresh with an
/// attribution entry covering the block.
fn directive_fixture(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    let body = "Prose about greeting.\n\n::: test\nname: alpha\ngiven: { x: 1 }\nexpect: { y: 2 }\n:::";
    napl_source(&ws, "base", &[], body);
    let candidate = rust_candidate(&scratch, "base", "base", "pub fn greet() {}\n");
    let attr = "module: base\ntarget: rust\nentries:\n  - promptLines:\n      - 1\n      - 7\n    file: crates/base/src/api.rs\n    lines:\n      - 1\n      - 1\n    note: greeting\n";
    let ok = commit_with_attribution(&scratch, &ws, "base", "base", &candidate, attr);
    assert_eq!(ok.exit_code, 0, "{}", String::from_utf8_lossy(&ok.stdout));
    (scratch, ws)
}

#[test]
fn directive_cases_appear_inside_their_owning_section() {
    let (_s, ws) = directive_fixture("q-case");
    let doc = build_document(&ws).unwrap();
    let base = doc["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == json!("base"))
        .unwrap();
    let section = &base["sections"][0];
    let cases = section["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 1, "one case in the section: {section}");
    let mut fields: Vec<&str> = cases[0].as_object().unwrap().keys().map(String::as_str).collect();
    fields.sort();
    assert_eq!(fields, vec!["expect", "given", "lines", "name"]);
    assert_eq!(cases[0]["name"], json!("alpha"));
    assert_eq!(cases[0]["given"], json!({ "x": 1 }));
    assert_eq!(cases[0]["expect"], json!({ "y": 2 }));
}

#[test]
fn stale_attribution_keeps_cases_and_marks_the_association_stale() {
    let (_s, ws) = directive_fixture("q-stale");
    let body = "Prose about greeting, now edited.\nAnother line.\n\n::: test\nname: alpha\ngiven: { x: 1 }\nexpect: { y: 2 }\n:::";
    napl_source(&ws, "base", &[], body);
    let doc = build_document(&ws).unwrap();
    let base = doc["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == json!("base"))
        .unwrap();
    assert_eq!(base["attribution"]["status"], json!("stale"));
    let section = &base["sections"][0];
    assert_eq!(section["associationStale"], json!(true));
    assert_eq!(section["cases"].as_array().unwrap().len(), 1, "cases survive staleness");
}

#[test]
fn section_refs_are_self_contained() {
    let (_s, ws) = two_committed("q-refs");
    let doc = build_document(&ws).unwrap();
    let section = &doc["modules"][0]["sections"][0];
    for field in [
        "direction",
        "head",
        "lines",
        "module",
        "promptPath",
        "provenance",
        "referenceStatus",
        "staleEndpoints",
    ] {
        assert!(section.get(field).is_some(), "section carries {field}: {section}");
    }
}

/// One committed module whose section maps to a generated file, for prompt refs.
fn section_ref(ws: &Path, module: &str) -> String {
    let doc = build_document(ws).unwrap();
    let m = doc["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == json!(module))
        .unwrap();
    serde_json::to_string(&m["sections"][0]).unwrap()
}

fn file_ref(ws: &Path, module: &str) -> String {
    let doc = build_document(ws).unwrap();
    let m = doc["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == json!(module))
        .unwrap();
    serde_json::to_string(&m["sections"][0]["files"][0]).unwrap()
}

#[test]
fn prompt_materializes_a_prompt_ref_with_a_provenance_header() {
    let (_s, ws) = two_committed("p-prompt");
    let ref_line = section_ref(&ws, "base");
    let (code, out, err) = run(&ws, &["prompt"], Some(&ref_line));
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("crates/base/base.napl:1-1"), "provenance header: {out}");
    assert!(out.contains("Expose a greeting."), "prose is materialized: {out}");
}

#[test]
fn prompt_materializes_a_generated_file_ref() {
    let (_s, ws) = two_committed("p-file");
    let ref_line = file_ref(&ws, "base");
    let (code, out, err) = run(&ws, &["prompt", "--no-laws"], Some(&ref_line));
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("crates/base/src/api.rs:1-1"), "file header: {out}");
    assert!(out.contains("pub fn greet"), "code is materialized: {out}");
}

#[test]
fn prompt_appends_law_sections_by_default_and_omits_them_under_no_laws() {
    let scratch = scratch("p-law");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    napl_source(&ws, "base", &[], "Prose line.\nA law about determinism.");
    let candidate = rust_candidate(&scratch, "base", "base", "pub fn greet() {}\n");
    let attr = "module: base\ntarget: rust\nentries:\n  - promptLines:\n      - 1\n      - 1\n    file: crates/base/src/api.rs\n    lines:\n      - 1\n      - 1\n    note: prose\n  - promptLines:\n      - 2\n      - 2\n    law: true\n    note: the determinism law\n";
    let ok = commit_with_attribution(&scratch, &ws, "base", "base", &candidate, attr);
    assert_eq!(ok.exit_code, 0, "{}", String::from_utf8_lossy(&ok.stdout));

    let ref_line = section_ref(&ws, "base");
    let (code, with_laws, err) = run(&ws, &["prompt"], Some(&ref_line));
    assert_eq!(code, 0, "{err}");
    assert!(with_laws.contains("## Laws"), "laws appended by default: {with_laws}");
    assert!(with_laws.contains("A law about determinism."), "law prose present");

    let (code, without, _) = run(&ws, &["prompt", "--no-laws"], Some(&ref_line));
    assert_eq!(code, 0);
    assert!(!without.contains("## Laws"), "no laws under --no-laws: {without}");
}

#[test]
fn prompt_refuses_refs_into_a_stale_module_by_default() {
    let (_s, ws) = directive_fixture("p-stale");
    let ref_line = section_ref(&ws, "base");
    napl_source(&ws, "base", &[], "Edited prose.\nMore.\n\n::: test\nname: alpha\ngiven: { x: 1 }\nexpect: { y: 2 }\n:::");
    let (code, _out, err) = run(&ws, &["prompt"], Some(&ref_line));
    assert_ne!(code, 0, "stale refs refuse by default");
    assert!(err.contains("fresh attribution"), "the fix directive is present: {err}");
    let (code, out, _) = run(&ws, &["prompt", "--allow-stale"], Some(&ref_line));
    assert_eq!(code, 0, "--allow-stale overrides");
    assert!(out.contains("(stale)"), "the header is stamped stale: {out}");
}

#[test]
fn prompt_errors_on_a_malformed_stdin_line_naming_its_number() {
    let (_s, ws) = two_committed("p-malformed");
    let valid = section_ref(&ws, "base");
    let stdin = format!("{valid}\nnot json\n");
    let (code, _out, err) = run(&ws, &["prompt"], Some(&stdin));
    assert_ne!(code, 0);
    assert!(err.contains("line 2"), "names the offending input line: {err}");
}

#[test]
fn prompt_errors_on_empty_stdin() {
    let (_s, ws) = two_committed("p-empty");
    let (code, _out, err) = run(&ws, &["prompt"], Some(""));
    assert_ne!(code, 0);
    assert!(err.contains("nothing selected"), "{err}");
}

#[test]
fn prompt_deduplicates_identical_refs_and_preserves_order() {
    let (_s, ws) = two_committed("p-dedup");
    let a = section_ref(&ws, "base");
    let b = section_ref(&ws, "consumer");
    let stdin = format!("{a}\n{b}\n{a}\n");
    let (code, out, err) = run(&ws, &["prompt", "--no-laws"], Some(&stdin));
    assert_eq!(code, 0, "{err}");
    let base_headers = out.matches("crates/base/base.napl:1-1").count();
    assert_eq!(base_headers, 1, "the duplicate base ref is emitted once: {out}");
    let base_pos = out.find("crates/base/base.napl").unwrap();
    let consumer_pos = out.find("crates/consumer/consumer.napl").unwrap();
    assert!(base_pos < consumer_pos, "input order is preserved");
}

#[test]
fn prompt_resolves_refs_against_their_snapshot_not_current_head() {
    let scratch = scratch("p-snapshot");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    napl_source(&ws, "base", &[], "Original prose.");
    let candidate = rust_candidate(&scratch, "base", "base", "pub fn greet() {}\n");
    let ok = commit_with_attribution(&scratch, &ws, "base", "base", &candidate, &attribution("base", 1, 1));
    assert_eq!(ok.exit_code, 0);
    let ref_line = section_ref(&ws, "base");

    napl_source(&ws, "base", &[], "Rewritten prose entirely.");
    let candidate2 = rust_candidate(&scratch, "base2", "base", "pub fn greet() -> u8 { 1 }\n");
    let ok = commit_with_attribution(&scratch, &ws, "base", "base", &candidate2, &attribution("base", 1, 1));
    assert_eq!(ok.exit_code, 0, "{}", String::from_utf8_lossy(&ok.stdout));

    let (code, out, err) = run(&ws, &["prompt", "--no-laws", "--allow-stale"], Some(&ref_line));
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Original prose."), "old snapshot bytes: {out}");
    assert!(!out.contains("Rewritten prose"), "not the current head bytes");
}

#[test]
fn usage_from_staged_evidence_appears_in_history_entries() {
    let scratch = scratch("hist-usage");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    napl_source(&ws, "base", &[], "Expose a greeting.");
    let candidate = rust_candidate(&scratch, "base", "base", "pub fn greet() {}\n");
    let reported = json!({
        "usage": { "cacheRead": 7, "input": 100, "model": "claude-opus-4-8", "output": 50 }
    });
    let receipt = common::draft(&scratch, &ws, "base", "base", &candidate, Some(reported));
    let result = common::commit_receipt(&ws, &receipt, &candidate);
    assert_eq!(result.exit_code, 0, "{}", String::from_utf8_lossy(&result.stdout));

    let doc = build_document(&ws).unwrap();
    let history = doc["history"].as_array().unwrap();
    assert_eq!(history.len(), 1);
    let usage = &history[0]["usage"];
    let mut fields: Vec<&str> = usage.as_object().unwrap().keys().map(String::as_str).collect();
    fields.sort();
    assert_eq!(fields, vec!["cacheRead", "input", "model", "output"]);
    assert_eq!(usage["model"], json!("claude-opus-4-8"));
    assert_eq!(usage["input"], json!(100));
}

/// A commit with no usage reads back as null usage, never a fabricated zero.
#[test]
fn absent_usage_reads_as_null_in_history() {
    let (_s, ws) = two_committed("hist-null");
    let doc = build_document(&ws).unwrap();
    let history = doc["history"].as_array().unwrap();
    assert!(!history.is_empty());
    assert!(history.iter().all(|e| e["usage"] == Value::Null), "no usage is null");
}

/// A present usage object missing a sub-field reads that sub-field as null, not
/// a fabricated zero.
#[test]
fn usage_missing_a_subfield_reads_as_null_not_zero() {
    let scratch = scratch("hist-partial");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    napl_source(&ws, "base", &[], "Expose a greeting.");
    let candidate = rust_candidate(&scratch, "base", "base", "pub fn greet() {}\n");
    let reported = json!({ "usage": { "input": 100, "model": "claude-opus-4-8", "output": 50 } });
    let receipt = common::draft(&scratch, &ws, "base", "base", &candidate, Some(reported));
    let result = common::commit_receipt(&ws, &receipt, &candidate);
    assert_eq!(result.exit_code, 0, "{}", String::from_utf8_lossy(&result.stdout));

    let doc = build_document(&ws).unwrap();
    let usage = &doc["history"][0]["usage"];
    assert_eq!(usage["cacheRead"], Value::Null, "missing cacheRead is null, not zero");
    assert_eq!(usage["input"], json!(100));
    assert_eq!(usage["output"], json!(50));
    assert_eq!(usage["model"], json!("claude-opus-4-8"));
}

/// Frontmatter cases sort by name in the document, not declared order.
#[test]
fn frontmatter_cases_are_ordered_by_name() {
    let scratch = scratch("q-fm-order");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    common::write(
        &ws.join("crates/fm/fm.napl"),
        "---\nmodule: fm\ndeps: []\ntargets: [rust]\ntests:\n  - name: zebra\n  - name: alpha\n  - name: mango\n---\nBody prose.\n",
    );
    let doc = build_document(&ws).unwrap();
    let fm = doc["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == json!("fm"))
        .unwrap();
    let names: Vec<&str> = fm["frontmatterCases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["alpha", "mango", "zebra"], "frontmatter cases sort by name");
}

/// An out-of-range line range names the stdin input line it came from.
#[test]
fn prompt_out_of_range_ref_names_the_input_line() {
    let (_s, ws) = two_committed("p-oor");
    let valid = section_ref(&ws, "consumer");
    let mut bad: Value = serde_json::from_str(&section_ref(&ws, "base")).unwrap();
    bad["lines"] = json!([1, 9]);
    let bad = serde_json::to_string(&bad).unwrap();
    let stdin = format!("{valid}\n{bad}\n");
    let (code, _out, err) = run(&ws, &["prompt", "--no-laws"], Some(&stdin));
    assert_ne!(code, 0);
    assert!(err.contains("line 2"), "out-of-range error names the input line: {err}");
    assert!(err.contains("out of range"), "{err}");
}

/// A line range beyond `u32::MAX` is rejected, never silently truncated.
#[test]
fn prompt_rejects_a_line_range_exceeding_u32() {
    let (_s, ws) = two_committed("p-u32");
    let mut bad: Value = serde_json::from_str(&section_ref(&ws, "base")).unwrap();
    bad["lines"] = json!([1_u64, 5_000_000_000_u64]);
    let bad = serde_json::to_string(&bad).unwrap();
    let (code, _out, err) = run(&ws, &["prompt"], Some(&bad));
    assert_ne!(code, 0);
    assert!(err.contains("line 1"), "{err}");
    assert!(err.contains("out of range"), "{err}");
}

/// A module whose prompt carries a preamble fence and two section fences, so the
/// docs payloads have somewhere to land.
fn documented(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    common::write(
        &ws.join("crates/base/base.napl"),
        concat!(
            "---\nmodule: base\ndeps: []\ntargets: [rust]\n---\n",
            "::: docs\n",
            "# Greeting\n",
            "\n",
            "How the greeting works.\n",
            "\n",
            "The module a reader meets first.\n",
            ":::\n",
            "\n",
            "# base\n",
            "\n",
            "Expose a greeting.\n",
            "\n",
            "::: docs\nFirst, the prose.\n:::\n",
            "\n",
            "::: warning\nThen, the caveat.\n:::\n",
        ),
    );
    let candidate = rust_candidate(&scratch, label, "base", "pub fn greet() {}\n");
    let map = "module: base\ntarget: rust\nentries:\n  - promptLines:\n      - 1\n      - 3\n    file: crates/base/src/api.rs\n    lines:\n      - 1\n      - 1\n    note: the api\n";
    let ok = commit_with_attribution(&scratch, &ws, label, "base", &candidate, map);
    assert_eq!(ok.exit_code, 0, "{}", String::from_utf8_lossy(&ok.stdout));
    (scratch, ws)
}

fn module_named<'a>(document: &'a Value, name: &str) -> &'a Value {
    document["modules"]
        .as_array()
        .expect("modules is a list")
        .iter()
        .find(|module| module["name"] == json!(name))
        .expect("the module is served")
}

#[test]
fn a_sections_docs_payloads_arrive_in_order_with_their_bodies_verbatim() {
    let (_s, ws) = documented("doc-docs-order");
    let document = build_document(&ws).expect("the document builds");
    let base = module_named(&document, "base");
    let payloads: Vec<Value> = base["sections"]
        .as_array()
        .expect("sections is a list")
        .iter()
        .flat_map(|section| section["docs"].as_array().cloned().unwrap_or_default())
        .collect();
    assert_eq!(payloads.len(), 2, "both section fences are served: {base}");
    assert_eq!(payloads[0]["directive"], json!("docs"), "in physical order");
    assert_eq!(payloads[1]["directive"], json!("warning"));
    assert_eq!(payloads[0]["body"], json!("First, the prose.\n"), "bodies are verbatim");
    assert_eq!(payloads[1]["body"], json!("Then, the caveat.\n"));
    for payload in &payloads {
        for key in ["attrs", "body", "directive", "lines"] {
            assert!(payload.get(key).is_some(), "{key} is served: {payload}");
        }
    }
    assert_eq!(payloads[0]["lines"], json!([13, 15]));
    assert_eq!(payloads[1]["lines"], json!([17, 19]));
}

#[test]
fn a_module_preamble_fence_serves_its_markdown_and_carries_no_metadata_attributes() {
    let (_s, ws) = documented("doc-preamble");
    let document = build_document(&ws).expect("the document builds");
    let docs = module_named(&document, "base")["docs"]
        .as_array()
        .cloned()
        .expect("module docs is a list");
    assert_eq!(docs.len(), 1, "the preamble fence is served beside the sections");
    assert_eq!(docs[0]["attrs"], json!({}), "metadata is never spelled outside the prose");
    assert_eq!(
        docs[0]["body"],
        json!("# Greeting\n\nHow the greeting works.\n\nThe module a reader meets first.\n"),
        "the heading and the paragraph under it are the title and the description"
    );
}

#[test]
fn a_module_with_no_docs_fences_serves_empty_docs_lists() {
    let (_s, ws) = two_committed("doc-no-docs");
    let document = build_document(&ws).expect("the document builds");
    let base = module_named(&document, "base");
    assert_eq!(base["docs"], json!([]), "never null");
    for section in base["sections"].as_array().expect("sections is a list") {
        assert_eq!(section["docs"], json!([]), "never null: {section}");
    }
    assert_eq!(
        serde_json::to_string(&document)
            .expect("the document serializes")
            .matches("\"docs\":null")
            .count(),
        0,
        "no docs list is ever served as null"
    );
}

#[test]
fn file_refs_carry_the_claim_discriminator() {
    let (_s, ws) = two_committed("doc-claim");
    let document = build_document(&ws).expect("the document builds");
    let mut seen = 0usize;
    for module in document["modules"].as_array().expect("modules is a list") {
        for section in module["sections"].as_array().expect("sections is a list") {
            for file in section["files"].as_array().expect("files is a list") {
                let claim = file["claim"].as_str().expect("every file ref carries a claim");
                assert!(
                    claim == "whole" || claim == "range",
                    "the claim is one of the two words: {file}"
                );
                seen += 1;
            }
        }
    }
    assert!(seen > 0, "the fixture serves file refs at all");
}
