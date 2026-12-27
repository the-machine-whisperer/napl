//! The capture verbs: `napl edit` and `napl write` in front of the same guarded
//! door. These prove the vectors the napl prompt pins for contract 4.

mod common;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{add_then_commit, display, head, napl, napl_json, read, rust_candidate, scratch, write, Scratch};
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_napl");

const BASE_BODY: &str = "Expose a greeting.\nAnd expose one more.\nThe rest is prose.";
const BASE_LIB: &str = "pub fn greet() {}\npub fn other() {}\n";
const CONSUMER_BODY: &str = "Shout the greeting.";
const CONSUMER_LIB: &str = "pub fn shout() {}\n";

const API: &str = "crates/base/src/api.rs";
const PROMPT: &str = "crates/base/base.napl";

/// The attribution the base module commits with: one prompt-to-code entry over
/// the whole file.
fn base_attribution() -> String {
    String::from(
        "module: base\ntarget: rust\nentries:\n  - promptLines:\n      - 1\n      - 3\n    file: crates/base/src/api.rs\n    lines:\n      - 1\n      - 2\n    note: the api\n",
    )
}

fn consumer_attribution() -> String {
    String::from(
        "module: consumer\ntarget: rust\nentries:\n  - promptLines:\n      - 1\n      - 1\n    file: crates/consumer/src/api.rs\n    lines:\n      - 1\n      - 1\n    note: the shout\n",
    )
}

/// Two committed modules with fresh attribution: the fixture every case starts
/// from, built the same way every time so two builds are byte-identical.
fn fixture_two_modules(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).expect("the workspace root exists");
    source(&ws, "base", BASE_BODY);
    source(&ws, "consumer", CONSUMER_BODY);

    let base = rust_candidate(&scratch, &format!("{label}-base"), "base", BASE_LIB);
    let map = scratch.root.join("attribution-base.yaml");
    write(&map, &base_attribution());
    let done = add_then_commit(&ws, "base", &base, Some(&map));
    assert_eq!(done.exit_code, 0, "{}", String::from_utf8_lossy(&done.stdout));

    let consumer = rust_candidate(&scratch, &format!("{label}-consumer"), "consumer", CONSUMER_LIB);
    let map = scratch.root.join("attribution-consumer.yaml");
    write(&map, &consumer_attribution());
    let done = add_then_commit(&ws, "consumer", &consumer, Some(&map));
    assert_eq!(done.exit_code, 0, "{}", String::from_utf8_lossy(&done.stdout));
    (scratch, ws)
}

/// Write a prompt whose body is exactly the text given, with no trailing blank
/// line, so the body line numbers the cases name are stable.
fn source(workspace: &Path, module: &str, body: &str) {
    write(
        &workspace
            .join(format!("crates/{module}"))
            .join(format!("{module}.napl")),
        &format!("---\nmodule: {module}\ndeps: []\ntargets: [rust]\n---\n{body}\n"),
    );
}

/// A reference naming the second generated line and the second prompt line.
fn reference(direction: &str, lines: [u32; 2], prompt_lines: [u32; 2]) -> String {
    json!({
        "direction": direction,
        "file": API,
        "lines": lines,
        "module": "base",
        "note": "the second item",
        "promptLines": prompt_lines,
    })
    .to_string()
}

/// Run `napl edit` in process against a workspace.
fn edit(ws: &Path, args: &[&str]) -> napl::cli::CliResult {
    let mut full: Vec<&str> = vec!["edit"];
    full.extend_from_slice(args);
    napl(ws, &full)
}

fn payload(result: &napl::cli::CliResult) -> Value {
    serde_json::from_slice(&result.stdout).unwrap_or_else(|e| {
        panic!("a verb emits JSON: {e}: {}", String::from_utf8_lossy(&result.stdout))
    })
}

/// The base module's committed state as `napl status` reports it.
fn base_state(ws: &Path) -> Value {
    napl_json(ws, &["status"])["modules"]
        .as_array()
        .and_then(|modules| {
            modules
                .iter()
                .find(|module| module["module"] == json!("base"))
                .cloned()
        })
        .expect("the base module has committed state")
}

/// The document section carrying the reference whose note the verb recorded.
fn recorded_section(ws: &Path) -> Value {
    napl_json(ws, &["q", "."])["modules"]
        .as_array()
        .and_then(|modules| modules.iter().find(|module| module["name"] == json!("base")))
        .and_then(|module| module["sections"].as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .find(|section| section["note"] == json!("the second item"))
        .expect("the recorded reference is served as a section")
}

/// Every object name the store holds, sorted: what "touches no store state"
/// means concretely.
fn store_names(ws: &Path) -> Vec<String> {
    use napl::store_view::ObjectSource;
    let mut names = napl::disk::open(ws).names().expect("the store is readable");
    names.sort();
    names
}

/// Run the built binary, so a case can pin what the environment does.
fn run_binary(
    ws: &Path,
    args: &[&str],
    session: Option<&str>,
    stdin: Option<&str>,
) -> (i32, String) {
    let mut command = Command::new(BIN);
    command.arg("--workspace").arg(display(ws));
    for arg in args {
        command.arg(arg);
    }
    match session {
        Some(id) => command.env("NAPL_SESSION", id),
        None => command.env_remove("NAPL_SESSION"),
    };
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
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
    )
}

/// A usage-proxy log with two lines for session `s1` and one for another
/// session, so a window is a span and not the whole file.
fn proxy_log(ws: &Path) {
    let line = |session: &str, model: &str, stamp: &str, input: u64| {
        json!({
            "endpoint": "/v1/messages",
            "model": model,
            "requestId": "unavailable",
            "session": session,
            "status": 200,
            "timestamp": stamp,
            "usage": { "input_tokens": input, "output_tokens": 7 },
        })
        .to_string()
    };
    write(
        &ws.join(".napl/usage-proxy.jsonl"),
        &format!(
            "{}\n{}\n{}\n",
            line("s0", "claude-opus-4-8", "2026-07-29T10:00:00Z", 11),
            line("s1", "claude-opus-4-8", "2026-07-29T10:01:00Z", 22),
            line("s1", "claude-opus-4-8", "2026-07-29T10:02:00Z", 33),
        ),
    );
}

#[test]
fn an_edit_with_a_valid_code_to_prompt_reference_stages_and_commits_in_one_call() {
    let (_scratch, ws) = fixture_two_modules("capture-installed");
    let before = base_state(&ws);

    let result = edit(
        &ws,
        &[
            API,
            "--old-string",
            "pub fn other() {}",
            "--new-string",
            "pub fn another() {}",
            "--ref",
            &reference("code_to_prompt", [2, 2], [2, 2]),
        ],
    );
    let body = payload(&result);
    assert_eq!(result.exit_code, 0, "{body}");
    assert_eq!(body["outcome"], json!("success"));
    assert_eq!(body["applied"], json!(true));
    assert_eq!(body["recorded"], json!(true));

    let section = recorded_section(&ws);
    assert_eq!(section["direction"], json!("code_to_prompt"));

    let after = base_state(&ws);
    assert_eq!(
        after["outputTree"], before["outputTree"],
        "a reference-only transition changes no output tree"
    );
    assert_eq!(
        after["surfaceHash"], before["surfaceHash"],
        "a reference-only transition changes no surface"
    );
    assert_ne!(
        after["baseStateKey"], before["baseStateKey"],
        "the reference entry moved the module's state"
    );
    assert_eq!(
        read(&ws.join(API)),
        "pub fn greet() {}\npub fn another() {}\n",
        "the edit landed in the working tree"
    );
}

#[test]
fn the_same_edit_call_twice_produces_byte_identical_records() {
    let args = |reference: &str| {
        vec![
            API.to_string(),
            "--old-string".to_string(),
            "pub fn other() {}".to_string(),
            "--new-string".to_string(),
            "pub fn another() {}".to_string(),
            "--ref".to_string(),
            reference.to_string(),
            "--session".to_string(),
            "s1".to_string(),
        ]
    };
    let claim = reference("code_to_prompt", [2, 2], [2, 2]);

    let mut heads: Vec<Option<String>> = Vec::new();
    let mut views: Vec<String> = Vec::new();
    let mut payloads: Vec<Value> = Vec::new();
    let mut kept: Vec<Scratch> = Vec::new();
    for run in 0..2 {
        let (scratch, ws) = fixture_two_modules(&format!("capture-repeat-{run}"));
        proxy_log(&ws);
        let owned = args(&claim);
        let borrowed: Vec<&str> = owned.iter().map(String::as_str).collect();
        let result = edit(&ws, &borrowed);
        assert_eq!(result.exit_code, 0, "{}", payload(&result));
        heads.push(head(&ws));
        views.push(read(&ws.join(".napl/attribution/base.yaml")));
        let mut body = payload(&result);
        if let Some(object) = body.as_object_mut() {
            object.remove("staged");
        }
        payloads.push(body);
        kept.push(scratch);
    }
    assert_eq!(views[0], views[1], "the recorded reference is byte-identical");
    assert_eq!(heads[0], heads[1], "the installed head is byte-identical");
    assert_eq!(payloads[0], payloads[1], "the outcome payload is byte-identical");
}

#[test]
fn a_reference_to_a_missing_line_refuses_as_reference_unresolvable_and_applies_nothing() {
    let (_scratch, ws) = fixture_two_modules("capture-ref-missing");
    let before_code = read(&ws.join(API));
    let before_prompt = read(&ws.join(PROMPT));
    let before_head = head(&ws);

    let result = edit(
        &ws,
        &[
            API,
            "--old-string",
            "pub fn other() {}",
            "--new-string",
            "pub fn another() {}",
            "--ref",
            &reference("code_to_prompt", [2, 99], [2, 2]),
        ],
    );
    let body = payload(&result);
    assert_eq!(result.exit_code, 28, "{body}");
    assert_eq!(body["outcome"], json!("reference-unresolvable"));
    assert_eq!(body["applied"], json!(false));
    assert_eq!(body["semanticStatePublished"], json!(false));
    assert_eq!(read(&ws.join(API)), before_code, "every file is byte-identical");
    assert_eq!(read(&ws.join(PROMPT)), before_prompt);
    assert_eq!(head(&ws), before_head);
}

#[test]
fn a_prompt_edit_that_breaks_the_prompt_refuses_as_prompt_invalid_and_applies_nothing() {
    let (_scratch, ws) = fixture_two_modules("capture-prompt-invalid");
    let before_prompt = read(&ws.join(PROMPT));
    let before_head = head(&ws);

    let result = edit(
        &ws,
        &[
            PROMPT,
            "--old-string",
            "The rest is prose.",
            "--new-string",
            "::: test\nname: unclosed\nexpect: { ok: true }",
        ],
    );
    let body = payload(&result);
    assert_eq!(result.exit_code, 29, "{body}");
    assert_eq!(body["outcome"], json!("prompt-invalid"));
    assert_eq!(body["applied"], json!(false));
    assert_eq!(read(&ws.join(PROMPT)), before_prompt, "the prompt is byte-identical");
    assert_eq!(head(&ws), before_head);
}

#[test]
fn an_ambiguous_old_string_without_replace_all_refuses_as_edit_mismatch() {
    let (_scratch, ws) = fixture_two_modules("capture-ambiguous");
    let before_code = read(&ws.join(API));

    let result = edit(
        &ws,
        &[API, "--old-string", "pub fn ", "--new-string", "pub const "],
    );
    let body = payload(&result);
    assert_eq!(result.exit_code, 27, "{body}");
    assert_eq!(body["outcome"], json!("edit-mismatch"));
    assert_eq!(body["applied"], json!(false));
    assert_eq!(read(&ws.join(API)), before_code, "every file is byte-identical");

    let allowed = edit(
        &ws,
        &[
            API,
            "--old-string",
            "pub fn ",
            "--new-string",
            "pub const ",
            "--replace-all",
        ],
    );
    assert_eq!(allowed.exit_code, 0, "{}", payload(&allowed));
    assert_eq!(read(&ws.join(API)), "pub const greet() {}\npub const other() {}\n");
}

#[test]
fn a_no_op_edit_can_never_mint_a_record() {
    let (_scratch, ws) = fixture_two_modules("capture-noop");
    let before = store_names(&ws);
    let result = edit(
        &ws,
        &[
            API,
            "--old-string",
            "pub fn other() {}",
            "--new-string",
            "pub fn other() {}",
            "--ref",
            &reference("code_to_prompt", [2, 2], [2, 2]),
        ],
    );
    let body = payload(&result);
    assert_eq!(result.exit_code, 27, "{body}");
    assert_eq!(body["outcome"], json!("edit-mismatch"));
    assert_eq!(store_names(&ws), before, "no record was minted");
}

#[test]
fn a_prose_only_edit_needs_no_reference_and_touches_no_store_state() {
    let (_scratch, ws) = fixture_two_modules("capture-prose");
    let before_head = head(&ws);
    let before_names = store_names(&ws);

    let result = edit(
        &ws,
        &[
            PROMPT,
            "--old-string",
            "The rest is prose.",
            "--new-string",
            "The rest is prose, restated.",
        ],
    );
    let body = payload(&result);
    assert_eq!(result.exit_code, 0, "{body}");
    assert_eq!(body["applied"], json!(true));
    assert_eq!(body["recorded"], json!(false));
    assert_eq!(body["semanticStatePublished"], json!(false));
    assert!(
        read(&ws.join(PROMPT)).contains("The rest is prose, restated."),
        "the prose edit landed"
    );
    assert_eq!(head(&ws), before_head, "no transition was recorded");
    assert_eq!(store_names(&ws), before_names, "no store bytes changed");
}

#[test]
fn an_edit_touching_a_referenced_line_reads_stale_on_both_endpoints_afterward() {
    let (_scratch, ws) = fixture_two_modules("capture-stale");
    let recorded = edit(
        &ws,
        &[
            API,
            "--old-string",
            "pub fn other() {}",
            "--new-string",
            "pub fn another() {}",
            "--ref",
            &reference("code_to_prompt", [2, 2], [2, 2]),
        ],
    );
    assert_eq!(recorded.exit_code, 0, "{}", payload(&recorded));

    let after = recorded_section(&ws);
    assert_eq!(after["referenceStatus"], json!("fresh"));
    assert_eq!(after["staleEndpoints"], json!([]));

    let before_head = head(&ws);
    let plain = edit(
        &ws,
        &[
            API,
            "--old-string",
            "pub fn another() {}",
            "--new-string",
            "pub fn another() { }",
        ],
    );
    assert_eq!(plain.exit_code, 0, "{}", payload(&plain));
    let later = recorded_section(&ws);
    assert_eq!(later["referenceStatus"], json!("stale"));
    assert_eq!(later["staleEndpoints"], json!(["code", "prompt"]));
    assert_eq!(head(&ws), before_head, "drift records no transition");
}

#[test]
fn a_session_window_from_the_environment_is_recorded_as_the_usage_reference() {
    let (_scratch, ws) = fixture_two_modules("capture-session-env");
    proxy_log(&ws);

    let claim = reference("code_to_prompt", [2, 2], [2, 2]);
    let (code, stdout) = run_binary(
        &ws,
        &[
            "edit",
            API,
            "--old-string",
            "pub fn other() {}",
            "--new-string",
            "pub fn another() {}",
            "--ref",
            &claim,
        ],
        Some("s1"),
        None,
    );
    assert_eq!(code, 0, "{stdout}");

    let usage = recorded_section(&ws)["provenance"]["usage"].clone();
    assert_eq!(usage["session"], json!("s1"), "the window's session is recorded");
    assert_eq!(
        usage["mediaType"],
        json!("application/x-napl-usage-proxy-jsonl-v1")
    );
    assert_eq!(usage["logPath"], json!(".napl/usage-proxy.jsonl"));
    assert_eq!(usage["lineStart"], json!(2), "the span is the observed lines");
    assert_eq!(usage["lineEnd"], json!(3));
    assert!(
        usage.get("input").is_none() && usage.get("tokens").is_none(),
        "the window is a reference, never an aggregate: {usage}"
    );

    let provenance = recorded_section(&ws)["provenance"].clone();
    assert_eq!(provenance["model"], json!("claude-opus-4-8"));
    assert_eq!(provenance["timestamp"], json!("2026-07-29T10:02:00Z"));

    let priced = napl_json(&ws, &["cost", "--session", "s1"]);
    assert_eq!(
        priced["lines"].as_array().map(Vec::len),
        Some(2),
        "cost prices the window's lines: {priced}"
    );
}

#[test]
fn an_edit_with_no_session_window_records_provenance_unavailable() {
    let (_scratch, ws) = fixture_two_modules("capture-session-none");

    let claim = reference("code_to_prompt", [2, 2], [2, 2]);
    let (code, stdout) = run_binary(
        &ws,
        &[
            "edit",
            API,
            "--old-string",
            "pub fn other() {}",
            "--new-string",
            "pub fn another() {}",
            "--ref",
            &claim,
        ],
        None,
        None,
    );
    assert_eq!(code, 0, "{stdout}");

    let provenance = recorded_section(&ws)["provenance"].clone();
    assert_eq!(provenance["model"], json!("unavailable"));
    assert_eq!(provenance["timestamp"], json!("unavailable"));
    assert_eq!(provenance["usage"], json!("unavailable"));
    assert_eq!(provenance["toolVersion"], json!("unavailable"));
}

#[test]
fn write_replaces_a_files_full_content_from_stdin_and_captures_the_same_way() {
    let (_scratch, ws) = fixture_two_modules("capture-write");
    let claim = reference("prompt_to_code", [1, 3], [1, 3]);
    let (code, stdout) = run_binary(
        &ws,
        &["write", API, "--ref", &claim],
        None,
        Some("pub fn greet() {}\npub fn other() {}\npub fn third() {}\n"),
    );
    assert_eq!(code, 0, "{stdout}");
    assert_eq!(
        read(&ws.join(API)),
        "pub fn greet() {}\npub fn other() {}\npub fn third() {}\n"
    );
    assert_eq!(recorded_section(&ws)["direction"], json!("prompt_to_code"));
}

#[test]
fn a_reference_to_a_path_outside_the_owning_modules_placement_is_unresolvable() {
    let (_scratch, ws) = fixture_two_modules("capture-outside");
    let before = read(&ws.join(API));
    let claim = json!({
        "direction": "code_to_prompt",
        "file": "crates/consumer/src/api.rs",
        "lines": [1, 1],
        "module": "base",
        "note": "a path base does not place",
        "promptLines": [1, 1],
    })
    .to_string();
    let result = edit(
        &ws,
        &[
            API,
            "--old-string",
            "pub fn other() {}",
            "--new-string",
            "pub fn another() {}",
            "--ref",
            &claim,
        ],
    );
    let body = payload(&result);
    assert_eq!(result.exit_code, 28, "{body}");
    assert_eq!(body["outcome"], json!("reference-unresolvable"));
    assert_eq!(read(&ws.join(API)), before, "every file is byte-identical");
}
