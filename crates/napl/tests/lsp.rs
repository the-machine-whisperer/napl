mod common;

use std::io::Cursor;

use napl::lsp::serve;
use serde_json::{json, Value};

use common::{scratch, write, Scratch};

fn frame(value: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(value).expect("request serializes");
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(&body);
    out
}

fn decode(bytes: &[u8]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut rest = bytes;
    while let Some(position) = find(rest, b"\r\n\r\n") {
        let header = std::str::from_utf8(&rest[..position]).unwrap_or("");
        let length = header
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .expect("framed response carries a length");
        let start = position + 4;
        let body = &rest[start..start + length];
        out.push(serde_json::from_slice(body).expect("response body is JSON"));
        rest = &rest[start + length..];
    }
    out
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn prompt_fixture() -> String {
    let frontmatter = "---\nmodule: sample\ndeps: []\ntargets: [rust]\n---\n";
    let body = "# Sample\n\n## Identity\n\nThe contract version constant.\n\n## Commit\n\nThe guarded commit path.\n";
    format!("{frontmatter}{body}")
}

fn attribution_fixture() -> String {
    let mut out = String::from("module: sample\ntarget: rust\nentries:\n");
    out.push_str("  - promptLines:\n      - 3\n      - 3\n");
    out.push_str("    file: sample/src/lib.rs\n    lines:\n      - 10\n      - 14\n");
    out.push_str("    note: contract version constant\n");
    out.push_str("  - promptLines:\n      - 7\n      - 7\n");
    out.push_str("    file: sample/src/commit.rs\n    lines:\n      - 40\n      - 60\n");
    out.push_str("    note: \"guarded commit: pipeline\"\n");
    out.push_str("generatedBy:\n  requestedModel: opus\n  attempts: 1\n");
    out
}

fn workspace(scratch: &Scratch, attribution: Option<&str>) -> std::path::PathBuf {
    let root = scratch.root.join("ws");
    write(&root.join("sample.napl"), &prompt_fixture());
    if let Some(text) = attribution {
        write(&root.join(".napl").join("attribution").join("sample.yaml"), text);
    }
    root
}

fn prompt_uri(root: &std::path::Path) -> String {
    format!("file://{}", root.join("sample.napl").to_string_lossy())
}

fn generated_uri(root: &std::path::Path) -> String {
    format!("file://{}", root.join("sample/src/lib.rs").to_string_lossy())
}

fn session(_root: &std::path::Path, uri: &str, text: &str, tail: Vec<Value>) -> Vec<u8> {
    let mut input: Vec<u8> = Vec::new();
    input.extend(frame(&json!({
        "id": 1,
        "jsonrpc": "2.0",
        "method": "initialize",
        "params": {}
    })));
    input.extend(frame(&json!({
        "jsonrpc": "2.0",
        "method": "initialized",
        "params": {}
    })));
    input.extend(frame(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": { "textDocument": { "uri": uri, "text": text } }
    })));
    for message in tail {
        input.extend(frame(&message));
    }
    input.extend(frame(&json!({ "jsonrpc": "2.0", "method": "exit" })));

    let mut reader = Cursor::new(input);
    let mut output: Vec<u8> = Vec::new();
    serve(&mut reader, &mut output);
    output
}

fn hover_request(id: u64, uri: &str, line: u64) -> Value {
    json!({
        "id": id,
        "jsonrpc": "2.0",
        "method": "textDocument/hover",
        "params": {
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": 0 }
        }
    })
}

#[test]
fn hover_on_an_attributed_prompt_line_resolves_its_generated_spans() {
    let scratch = scratch("lsp-hover-prompt");
    let root = workspace(&scratch, Some(&attribution_fixture()));
    let uri = prompt_uri(&root);
    let output = session(
        &root,
        &uri,
        &prompt_fixture(),
        vec![hover_request(2, &uri, 7)],
    );
    let responses = decode(&output);
    let hover = responses
        .iter()
        .find(|value| value["id"] == json!(2))
        .expect("hover response is present");
    let text = hover["result"]["contents"]["value"]
        .as_str()
        .expect("hover carries markdown");
    assert!(text.contains("sample/src/lib.rs"), "span resolved: {text}");
    assert!(
        text.contains("contract version constant"),
        "note included: {text}"
    );
}

fn referenced_fixture() -> String {
    let mut out = String::from("module: sample\ntarget: rust\nentries:\n");
    out.push_str("  - promptLines:\n      - 3\n      - 3\n");
    out.push_str("    file: sample/src/lib.rs\n    lines:\n      - 10\n      - 14\n");
    out.push_str("    note: contract version constant\n");
    out.push_str("    direction: code_to_prompt\n");
    out.push_str("    provenance:\n      model: claude-opus-4-8\n");
    out
}

#[test]
fn provenance_is_served_with_the_entry_and_absent_fields_read_unavailable_on_hover() {
    let scratch = scratch("lsp-hover-provenance");
    let root = workspace(&scratch, Some(&referenced_fixture()));
    let uri = prompt_uri(&root);
    let output = session(
        &root,
        &uri,
        &prompt_fixture(),
        vec![hover_request(2, &uri, 7)],
    );
    let responses = decode(&output);
    let hover = responses
        .iter()
        .find(|value| value["id"] == json!(2))
        .expect("hover response is present");
    let text = hover["result"]["contents"]["value"]
        .as_str()
        .expect("hover carries markdown");
    assert!(text.contains("code_to_prompt"), "direction served: {text}");
    assert!(text.contains("model claude-opus-4-8"), "provenance: {text}");
    assert!(text.contains("timestamp unavailable"), "absent field: {text}");
    assert!(text.contains("toolVersion unavailable"), "absent field: {text}");
    assert!(text.contains("usage unavailable"), "absent field: {text}");
    assert!(text.contains("referentially valid"), "claim scope: {text}");
    assert!(text.contains("fresh"), "freshness: {text}");
}

#[test]
fn hover_on_a_stale_mapping_serves_it_marked_stale() {
    let scratch = scratch("lsp-hover-stale");
    let stale = attribution_fixture().replace("target: rust\n", "target: rust\nstale: true\n");
    let root = workspace(&scratch, Some(&stale));
    let uri = prompt_uri(&root);
    let output = session(&root, &uri, &prompt_fixture(), vec![hover_request(2, &uri, 7)]);
    let responses = decode(&output);
    let hover = responses
        .iter()
        .find(|value| value["id"] == json!(2))
        .expect("hover response is present");
    let text = hover["result"]["contents"]["value"]
        .as_str()
        .expect("hover carries markdown");
    assert!(text.contains("stale attribution"), "stale marked: {text}");
    assert!(text.contains("sample/src/lib.rs"), "span still served: {text}");
}

#[test]
fn hover_on_an_unattributed_line_answers_empty_not_error() {
    let scratch = scratch("lsp-hover-empty");
    let root = workspace(&scratch, Some(&attribution_fixture()));
    let uri = prompt_uri(&root);
    let output = session(
        &root,
        &uri,
        &prompt_fixture(),
        vec![hover_request(2, &uri, 9)],
    );
    let responses = decode(&output);
    let hover = responses
        .iter()
        .find(|value| value["id"] == json!(2))
        .expect("hover response is present");
    assert_eq!(hover["result"], Value::Null);
    assert!(hover.get("error").is_none(), "no error field");
}

#[test]
fn hover_on_a_document_outside_any_workspace_answers_empty() {
    let scratch = scratch("lsp-outside");
    let doc = scratch.root.join("loose").join("sample.napl");
    let uri = format!("file://{}", doc.to_string_lossy());
    let output = session(
        &scratch.root,
        &uri,
        &prompt_fixture(),
        vec![hover_request(2, &uri, 7)],
    );
    let responses = decode(&output);
    let hover = responses
        .iter()
        .find(|value| value["id"] == json!(2))
        .expect("hover response is present even outside a workspace");
    assert_eq!(hover["result"], Value::Null);
    assert!(hover.get("error").is_none(), "no error field");
}

#[test]
fn missing_attribution_records_degrade_to_empty_responses() {
    let scratch = scratch("lsp-hover-missing");
    let root = workspace(&scratch, None);
    let uri = prompt_uri(&root);
    let output = session(
        &root,
        &uri,
        &prompt_fixture(),
        vec![hover_request(2, &uri, 8)],
    );
    let responses = decode(&output);
    let hover = responses
        .iter()
        .find(|value| value["id"] == json!(2))
        .expect("hover response is present");
    assert_eq!(hover["result"], Value::Null);
    assert!(hover.get("error").is_none());
}

#[test]
fn a_malformed_record_answers_empty_and_never_hangs() {
    let scratch = scratch("lsp-hover-malformed");
    let root = workspace(&scratch, Some("this: is: not: a valid attribution\n\t- broken"));
    let uri = prompt_uri(&root);
    let output = session(
        &root,
        &uri,
        &prompt_fixture(),
        vec![hover_request(2, &uri, 8)],
    );
    let responses = decode(&output);
    let hover = responses
        .iter()
        .find(|value| value["id"] == json!(2))
        .expect("hover response is present even for a malformed record");
    assert_eq!(hover["result"], Value::Null);
}

#[test]
fn initialize_advertises_the_read_only_providers() {
    let scratch = scratch("lsp-initialize");
    let root = workspace(&scratch, Some(&attribution_fixture()));
    let uri = prompt_uri(&root);
    let output = session(&root, &uri, &prompt_fixture(), vec![]);
    let responses = decode(&output);
    let init = responses
        .iter()
        .find(|value| value["id"] == json!(1))
        .expect("initialize response is present");
    let capabilities = &init["result"]["capabilities"];
    assert_eq!(capabilities["hoverProvider"], json!(true));
    assert_eq!(capabilities["definitionProvider"], json!(true));
    assert_eq!(capabilities["referencesProvider"], json!(true));
    assert!(capabilities.get("codeLensProvider").is_some());
}

#[test]
fn hover_on_a_generated_line_resolves_its_owning_prompt_lines() {
    let scratch = scratch("lsp-hover-generated");
    let root = workspace(&scratch, Some(&attribution_fixture()));
    let uri = generated_uri(&root);
    let output = session(
        &root,
        &uri,
        "one\ntwo\n",
        vec![hover_request(2, &uri, 11)],
    );
    let responses = decode(&output);
    let hover = responses
        .iter()
        .find(|value| value["id"] == json!(2))
        .expect("hover response is present");
    let text = hover["result"]["contents"]["value"]
        .as_str()
        .expect("hover carries markdown");
    assert!(
        text.contains("sample.napl:8-8"),
        "prompt lines resolved in file lines: {text}"
    );
    assert!(text.contains("contract version constant"), "note: {text}");
}

#[test]
fn definition_jumps_from_a_prompt_line_to_the_generated_span() {
    let scratch = scratch("lsp-definition");
    let root = workspace(&scratch, Some(&attribution_fixture()));
    let uri = prompt_uri(&root);
    let request = json!({
        "id": 2,
        "jsonrpc": "2.0",
        "method": "textDocument/definition",
        "params": {
            "textDocument": { "uri": &uri },
            "position": { "line": 7, "character": 0 }
        }
    });
    let output = session(&root, &uri, &prompt_fixture(), vec![request]);
    let responses = decode(&output);
    let definition = responses
        .iter()
        .find(|value| value["id"] == json!(2))
        .expect("definition response is present");
    let locations = definition["result"].as_array().expect("array of locations");
    assert_eq!(locations.len(), 1);
    let uri = locations[0]["uri"].as_str().unwrap_or("");
    assert!(uri.ends_with("sample/src/lib.rs"), "target uri: {uri}");
    assert_eq!(locations[0]["range"]["start"]["line"], json!(9));
}

#[test]
fn references_enumerate_the_attributed_spans_of_the_entry_under_the_cursor() {
    let scratch = scratch("lsp-references");
    let root = workspace(&scratch, Some(&attribution_fixture()));
    let uri = generated_uri(&root);
    let request = json!({
        "id": 2,
        "jsonrpc": "2.0",
        "method": "textDocument/references",
        "params": {
            "textDocument": { "uri": &uri },
            "position": { "line": 11, "character": 0 },
            "context": { "includeDeclaration": true }
        }
    });
    let output = session(&root, &uri, "one\ntwo\n", vec![request]);
    let responses = decode(&output);
    let references = responses
        .iter()
        .find(|value| value["id"] == json!(2))
        .expect("references response is present");
    let locations = references["result"].as_array().expect("array of locations");
    assert_eq!(locations.len(), 2);
    let uris: Vec<&str> = locations
        .iter()
        .filter_map(|location| location["uri"].as_str())
        .collect();
    assert!(uris.iter().any(|uri| uri.ends_with("sample.napl")));
    assert!(uris.iter().any(|uri| uri.ends_with("sample/src/lib.rs")));
}

fn crate_dir_prompt_fixture() -> String {
    let frontmatter = "---\nmodule: sample\ndeps: []\ntargets: [rust]\n---\n";
    let body = "# Sample\n\n## Identity\n\nThe contract version constant.\n\n## Commit\n\nThe guarded commit path.\n";
    format!("{frontmatter}{body}")
}

fn crate_dir_attribution_fixture() -> String {
    let mut out = String::from("module: sample\ntarget: rust\nentries:\n");
    out.push_str("  - promptLines:\n      - 3\n      - 3\n");
    out.push_str("    file: crates/sample/src/lib.rs\n    lines:\n      - 10\n      - 14\n");
    out.push_str("    note: contract version constant\n");
    out.push_str("generatedBy:\n  requestedModel: opus\n  attempts: 1\n");
    out
}

fn crate_dir_workspace(scratch: &Scratch) -> std::path::PathBuf {
    let root = scratch.root.join("ws");
    write(&root.join("crates").join("sample").join("sample.napl"), &crate_dir_prompt_fixture());
    write(
        &root.join(".napl").join("attribution").join("sample.yaml"),
        &crate_dir_attribution_fixture(),
    );
    root
}

#[test]
fn definition_from_a_generated_line_targets_the_prompt_at_its_discovered_placement() {
    let scratch = scratch("lsp-definition-discovered");
    let root = crate_dir_workspace(&scratch);
    let uri = format!("file://{}", root.join("crates/sample/src/lib.rs").to_string_lossy());
    let request = json!({
        "id": 2,
        "jsonrpc": "2.0",
        "method": "textDocument/definition",
        "params": {
            "textDocument": { "uri": &uri },
            "position": { "line": 11, "character": 0 }
        }
    });
    let output = session(&root, &uri, "one\ntwo\n", vec![request]);
    let responses = decode(&output);
    let definition = responses
        .iter()
        .find(|value| value["id"] == json!(2))
        .expect("definition response is present");
    let locations = definition["result"].as_array().expect("array of locations");
    assert_eq!(locations.len(), 1);
    let target = locations[0]["uri"].as_str().unwrap_or("");
    assert!(
        target.ends_with("crates/sample/sample.napl"),
        "definition targets the discovered prompt placement inside the crate directory: {target}"
    );
    let root_joined = format!("file://{}", root.join("sample.napl").to_string_lossy());
    assert_ne!(
        target, root_joined,
        "the prompt path is never fabricated by joining the module name against the workspace root"
    );
}

#[test]
fn code_lens_counts_attributed_files_per_prompt_section() {
    let scratch = scratch("lsp-codelens");
    let root = workspace(&scratch, Some(&attribution_fixture()));
    let uri = prompt_uri(&root);
    let request = json!({
        "id": 2,
        "jsonrpc": "2.0",
        "method": "textDocument/codeLens",
        "params": { "textDocument": { "uri": &uri } }
    });
    let output = session(&root, &uri, &prompt_fixture(), vec![request]);
    let responses = decode(&output);
    let lens = responses
        .iter()
        .find(|value| value["id"] == json!(2))
        .expect("codeLens response is present");
    let lenses = lens["result"].as_array().expect("array of lenses");
    let titles: Vec<&str> = lenses
        .iter()
        .filter_map(|lens| lens["command"]["title"].as_str())
        .collect();
    assert!(titles.iter().any(|title| title.contains("1 attributed files")));
}

#[test]
fn shutdown_answers_then_exit_stops_the_server() {
    let scratch = scratch("lsp-shutdown");
    let root = workspace(&scratch, Some(&attribution_fixture()));
    let uri = prompt_uri(&root);
    let mut input: Vec<u8> = Vec::new();
    input.extend(frame(&json!({
        "id": 1, "jsonrpc": "2.0", "method": "initialize", "params": {}
    })));
    input.extend(frame(&json!({ "id": 2, "jsonrpc": "2.0", "method": "shutdown" })));
    input.extend(frame(&json!({ "jsonrpc": "2.0", "method": "exit" })));
    input.extend(frame(&hover_request(3, &uri, 8)));

    let mut reader = Cursor::new(input);
    let mut output: Vec<u8> = Vec::new();
    serve(&mut reader, &mut output);
    let responses = decode(&output);
    assert!(responses.iter().any(|value| value["id"] == json!(2)));
    assert!(
        !responses.iter().any(|value| value["id"] == json!(3)),
        "server stops at exit and never answers the post-exit request"
    );
}
