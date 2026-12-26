//! Diagnostics publication: a stale reference is marked at both of its
//! endpoints, a fresh one is marked nowhere, the message states only what is
//! known, absent or unparseable records publish nothing without erroring, and
//! committing the drifted code clears both ends on the next refresh.

mod common;

use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use common::{add_then_commit, scratch, write, Scratch};
use napl::lsp::serve;
use serde_json::{json, Value};

const BODY: &str = "Expose a greeting.\nAnd expose one more.";
const LIB: &str = "pub fn greet() {}\npub fn other() {}\n";
const DRIFTED_LIB: &str = "pub fn greet() {}\npub fn other() { }\n";
const CODE_PATH: &str = "crates/base/src/api.rs";
const PROMPT_PATH: &str = "crates/base/base.napl";

fn frame(value: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(value).expect("request serializes");
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(&body);
    out
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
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
            .expect("framed message carries a length");
        let start = position + 4;
        let body = &rest[start..start + length];
        out.push(serde_json::from_slice(body).expect("message body is JSON"));
        rest = &rest[start + length..];
    }
    out
}

/// The last diagnostics published per document uri, which is what a client is
/// left showing after the session.
fn published(messages: &[Value]) -> BTreeMap<String, Vec<Value>> {
    let mut out: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for message in messages {
        if message["method"] != json!("textDocument/publishDiagnostics") {
            continue;
        }
        let uri = message["params"]["uri"].as_str().unwrap_or("").to_string();
        let diagnostics = message["params"]["diagnostics"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        out.insert(uri, diagnostics);
    }
    out
}

fn for_path(
    published: &BTreeMap<String, Vec<Value>>,
    ws: &Path,
    rel: &str,
) -> Vec<Value> {
    let uri = uri(ws, rel);
    published.get(&uri).cloned().unwrap_or_default()
}

fn uri(ws: &Path, rel: &str) -> String {
    format!("file://{}", ws.join(rel).to_string_lossy())
}

fn open(ws: &Path, rel: &str) -> Value {
    let text = std::fs::read_to_string(ws.join(rel)).unwrap_or_default();
    json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": { "textDocument": { "text": text, "uri": uri(ws, rel) } }
    })
}

fn change(ws: &Path, rel: &str) -> Value {
    let text = std::fs::read_to_string(ws.join(rel)).unwrap_or_default();
    json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "contentChanges": [{ "text": text }],
            "textDocument": { "uri": uri(ws, rel) }
        }
    })
}

fn hover(id: u64, ws: &Path, rel: &str, line: u64) -> Value {
    json!({
        "id": id,
        "jsonrpc": "2.0",
        "method": "textDocument/hover",
        "params": {
            "position": { "character": 0, "line": line },
            "textDocument": { "uri": uri(ws, rel) }
        }
    })
}

/// Drive the server over its stdio protocol in process and return every message
/// it wrote.
fn drive(requests: Vec<Value>) -> Vec<Value> {
    let mut input: Vec<u8> = Vec::new();
    input.extend(frame(&json!({
        "id": 1,
        "jsonrpc": "2.0",
        "method": "initialize",
        "params": {}
    })));
    for request in requests {
        input.extend(frame(&request));
    }
    input.extend(frame(&json!({ "jsonrpc": "2.0", "method": "exit" })));
    let mut reader = Cursor::new(input);
    let mut output: Vec<u8> = Vec::new();
    serve(&mut reader, &mut output);
    decode(&output)
}

fn record() -> String {
    let mut out = String::from("module: base\ntarget: rust\nentries:\n");
    out.push_str("  - promptLines:\n      - 1\n      - 2\n");
    out.push_str("    file: crates/base/src/api.rs\n    lines:\n      - 1\n      - 2\n");
    out.push_str("    note: greet and other\n");
    out.push_str("    direction: prompt_to_code\n");
    out.push_str("    provenance:\n      model: claude-opus-4-8\n");
    out
}

/// A workspace with one committed module and one committed reference over it.
fn committed(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(&ws).expect("workspace is creatable");
    common::napl_source(&ws, "base", &[], BODY);
    let dir = common::rust_candidate(&scratch, label, "base", LIB);
    let map = scratch.root.join(format!("attribution-{label}.yaml"));
    write(&map, &record());
    let result = add_then_commit(&ws, "base", &dir, Some(&map));
    assert_eq!(
        result.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );
    (scratch, ws)
}

/// Overwrite an installed file the way a hand edit does, past the read-only bit
/// the installer sets.
fn overwrite(path: &Path, contents: &str) {
    let mut permissions = std::fs::metadata(path)
        .expect("the installed file is readable")
        .permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(0o644);
    }
    #[cfg(not(unix))]
    {
        permissions.set_readonly(false);
    }
    std::fs::set_permissions(path, permissions).expect("the installed file is writable");
    std::fs::write(path, contents).expect("the hand edit lands");
}

#[test]
fn a_stale_reference_publishes_one_diagnostic_on_each_endpoint() {
    let (_scratch, ws) = committed("diag-both-ends");
    overwrite(&ws.join(CODE_PATH), DRIFTED_LIB);

    let messages = drive(vec![open(&ws, PROMPT_PATH), open(&ws, CODE_PATH)]);
    let published = published(&messages);
    let prompt = for_path(&published, &ws, PROMPT_PATH);
    let code = for_path(&published, &ws, CODE_PATH);
    assert_eq!(prompt.len(), 1, "prompt endpoint: {prompt:?}");
    assert_eq!(code.len(), 1, "code endpoint: {code:?}");
    for diagnostic in prompt.iter().chain(code.iter()) {
        assert_eq!(
            diagnostic["severity"],
            json!(2),
            "severity is warning, never error: {diagnostic}"
        );
        assert_eq!(diagnostic["source"], json!("napl"));
    }
    assert_eq!(prompt[0]["range"]["start"]["line"], json!(5));
    assert_eq!(code[0]["range"]["start"]["line"], json!(0));
    assert_eq!(code[0]["range"]["end"]["line"], json!(1));
}

#[test]
fn a_fresh_reference_publishes_nothing() {
    let (_scratch, ws) = committed("diag-fresh");

    let messages = drive(vec![open(&ws, PROMPT_PATH), open(&ws, CODE_PATH)]);
    let published = published(&messages);
    assert_eq!(for_path(&published, &ws, PROMPT_PATH).len(), 0);
    assert_eq!(for_path(&published, &ws, CODE_PATH).len(), 0);
    let total: usize = published.values().map(Vec::len).sum();
    assert_eq!(total, 0, "a fresh reference publishes nothing: {published:?}");
}

#[test]
fn the_diagnostic_message_carries_drifted_end_direction_and_provenance_and_nothing_semantic() {
    let (_scratch, ws) = committed("diag-message");
    common::napl_source(
        &ws,
        "base",
        &[],
        "Expose a greeting.\nAnd expose one more, differently.",
    );

    let messages = drive(vec![open(&ws, CODE_PATH)]);
    let published = published(&messages);
    let code = for_path(&published, &ws, CODE_PATH);
    assert_eq!(code.len(), 1, "code endpoint: {code:?}");
    let message = code[0]["message"].as_str().expect("message is text");
    assert!(
        message.contains("the prompt side changed since the record was written"),
        "names the drifted end: {message}"
    );
    assert!(
        message.contains("at the code end"),
        "names the end it marks: {message}"
    );
    assert!(
        message.contains("direction prompt_to_code"),
        "names the direction: {message}"
    );
    assert!(
        message.contains("model claude-opus-4-8"),
        "carries the recorded model: {message}"
    );
    assert!(
        message.contains("timestamp unavailable"),
        "an absent provenance field reads unavailable: {message}"
    );
    assert!(
        message.contains("referentially valid"),
        "states the claim it can make: {message}"
    );
    assert!(
        message.contains("napl edit"),
        "names the healing verb: {message}"
    );
    for claim in [
        "describes",
        "documents",
        "implements",
        "matches",
        "correct",
        "incorrect",
        "wrong",
        "should",
        "means",
        "explains",
    ] {
        assert!(
            !message.contains(claim),
            "no semantic claim {claim:?} in: {message}"
        );
    }
}

#[test]
fn absent_or_unparseable_records_publish_no_diagnostics_and_answer_empty() {
    let (_scratch, ws) = committed("diag-corrupt");
    overwrite(&ws.join(CODE_PATH), DRIFTED_LIB);
    write(
        &ws.join(".napl/attribution/base.yaml"),
        "this: is: not: a valid attribution\n\t- broken",
    );

    let messages = drive(vec![
        open(&ws, PROMPT_PATH),
        hover(2, &ws, PROMPT_PATH, 5),
    ]);
    let published = published(&messages);
    let total: usize = published.values().map(Vec::len).sum();
    assert_eq!(total, 0, "unparseable records publish nothing: {published:?}");
    assert!(
        messages.iter().all(|message| message.get("error").is_none()),
        "no error response: {messages:?}"
    );
    let answer = messages
        .iter()
        .find(|message| message["id"] == json!(2))
        .expect("the server is alive and still answers");
    assert_eq!(answer["result"], Value::Null);
}

#[test]
fn committing_the_drifted_code_clears_both_endpoints_diagnostics_on_refresh() {
    let (scratch, ws) = committed("diag-clears");
    overwrite(&ws.join(CODE_PATH), DRIFTED_LIB);

    let before = published(&drive(vec![change(&ws, CODE_PATH)]));
    assert_eq!(for_path(&before, &ws, PROMPT_PATH).len(), 1);
    assert_eq!(for_path(&before, &ws, CODE_PATH).len(), 1);

    let dir = common::rust_candidate(&scratch, "diag-clears-2", "base", DRIFTED_LIB);
    let map = scratch.root.join("attribution-diag-clears-2.yaml");
    write(&map, &record());
    let result = add_then_commit(&ws, "base", &dir, Some(&map));
    assert_eq!(
        result.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );

    let after = published(&drive(vec![change(&ws, CODE_PATH)]));
    assert_eq!(
        for_path(&after, &ws, PROMPT_PATH).len(),
        0,
        "prompt endpoint cleared: {after:?}"
    );
    let left: Vec<Value> = for_path(&after, &ws, CODE_PATH)
        .iter()
        .map(|diagnostic| diagnostic["code"].clone())
        .collect();
    assert_eq!(
        left,
        [json!("uncovered-change")],
        "the reference mark is cleared and only the code-only change is still noted: {after:?}"
    );
}


/// The document's freshness verdicts and the language server's are one analysis:
/// a section the server squiggles reads stale in the document with the same
/// endpoints, and a section it leaves alone reads fresh. The document once
/// hardcoded fresh here, so the case pins both directions rather than one.
#[test]
fn reference_staleness_in_the_document_matches_the_language_server_verdict() {
    let (_scratch, ws) = committed("doc-lsp-parity");

    let section = |ws: &Path| -> Value {
        napl::document::build_document(ws).expect("the document builds")["modules"]
            .as_array()
            .expect("modules is a list")
            .iter()
            .find(|module| module["name"] == json!("base"))
            .expect("base is served")["sections"]
            .as_array()
            .and_then(|sections| sections.first().cloned())
            .expect("the recorded section is served")
    };

    let quiet = published(&drive(vec![open(&ws, PROMPT_PATH), open(&ws, CODE_PATH)]));
    let fresh = section(&ws);
    assert!(
        for_path(&quiet, &ws, PROMPT_PATH).is_empty(),
        "the server squiggles nothing"
    );
    assert_eq!(fresh["referenceStatus"], json!("fresh"), "and so does the document");
    assert_eq!(fresh["staleEndpoints"], json!([]));

    overwrite(&ws.join(CODE_PATH), DRIFTED_LIB);
    let loud = published(&drive(vec![open(&ws, PROMPT_PATH), open(&ws, CODE_PATH)]));
    let stale = section(&ws);
    assert_eq!(
        for_path(&loud, &ws, PROMPT_PATH).len(),
        1,
        "the server squiggles the prompt end"
    );
    assert_eq!(
        for_path(&loud, &ws, CODE_PATH).len(),
        1,
        "and the code end"
    );
    assert_eq!(
        stale["referenceStatus"],
        json!("stale"),
        "the document agrees, never a hardcoded fresh"
    );
    assert_eq!(stale["staleEndpoints"], json!(["code", "prompt"]));
}
