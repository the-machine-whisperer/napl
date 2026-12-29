//! The editor surfaces over a real anchored workspace: captured prompts, drafts
//! proposed through MCP, approvals through review, then what the language
//! server, `napl q`, `napl status` and `napl check` say about them.

mod common;

use std::io::{Cursor, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{data_home, injected_event_id, scratch, write, Scratch};
use napl::lsp::{serve, serve_with_presence};
use napl::review::{conduct, Probe};
use serde_json::{json, Value};

const REFUNDS_PY: &str = "\"\"\"Refund rules.\"\"\"\n\nLIMIT = 50\n\n\ndef refund(order, amount):\n    if amount > order.total:\n        raise ValueError(\"too much\")\n    order.balance -= amount\n    return order\n";
const PARTIAL: &str = "\n\ndef partial_refund(order, amount):\n    return refund(order, amount)\n";
const PROMPT_PATH: &str = "requirements/refunds.napl";
const PROMPT: &str = "---\nmodule: refunds\nkind: anchored\ncovers: [\"app/**\"]\n---\n# Refunds\n\nA refund above the order total is refused. A refund lowers the balance.\n";
const DOCS_PROMPT: &str = "---\nmodule: refunds\nkind: anchored\ncovers: [\"app/**\"]\n---\n:::docs\n# Refunds for people\n\nRefunds, explained.\n:::\n# Refunds\n\nA refund above the order total is refused. A refund lowers the balance.\n";
const ADDED: &str = "A partial refund keeps the order open.";

fn pipe(cwd: &Path, args: &[&str], input: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .args(args)
        .current_dir(cwd)
        .env("XDG_DATA_HOME", data_home())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    String::from_utf8(output.stdout).unwrap()
}

fn napl(cwd: &Path, args: &[&str]) -> Value {
    serde_json::from_str(&pipe(cwd, args, "")).unwrap()
}

fn prompted(ws: &Path, prompt: &str) -> String {
    let payload = json!({"session_id": "s1", "prompt_id": "turn-1", "cwd": ws, "prompt": prompt});
    let reply: Value = serde_json::from_str(&pipe(
        ws,
        &["hook", "claude-code", "prompt"],
        &payload.to_string(),
    ))
    .unwrap();
    injected_event_id(
        reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap(),
    )
}

fn propose(ws: &Path, event: &str, rationale: &str, sentence: &str, lines: [u32; 2]) -> String {
    let added_at = std::fs::read_to_string(ws.join(PROMPT_PATH))
        .unwrap()
        .lines()
        .count()
        + 4;
    let structured = tool(
        ws,
        "napl_propose",
        json!({
            "promptEventIds": [event], "disposition": "amended", "module": "refunds", "rationale": rationale,
            "ops": [{"op": "add-section", "title": sentence.split(' ').next_back().unwrap(), "level": 2, "sentences": [sentence]}],
            "attribution": [{"sentence": {"promptLines": [added_at, added_at]}, "path": "app/refunds.py", "lines": lines}],
        }),
    );
    structured["proposalId"]
        .as_str()
        .unwrap_or_else(|| panic!("no proposal: {structured}"))
        .to_string()
}

fn tool(ws: &Path, name: &str, arguments: Value) -> Value {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
    let reply: Value = serde_json::from_str(&pipe(
        ws,
        &["mcp", "--workspace", ws.to_str().unwrap()],
        &format!("{call}\n"),
    ))
    .unwrap();
    reply["result"]["structuredContent"].clone()
}

fn anchored(label: &str, prompt: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    write(&ws.join("app/refunds.py"), REFUNDS_PY);
    write(&ws.join(PROMPT_PATH), prompt);
    pipe(&ws, &["add", "--module", "refunds"], "");
    pipe(&ws, &["commit"], "");
    (scratch, ws)
}

/// Land one claim through a proposal a person approves at the review desk.
fn land_partial(ws: &Path, rationale: &str) -> String {
    let event = prompted(ws, "allow partial refunds");
    write(
        &ws.join("app/refunds.py"),
        &format!("{REFUNDS_PY}{PARTIAL}"),
    );
    let id = propose(ws, &event, rationale, ADDED, [13, 14]);
    let reviewed = conduct(ws, "tester", &mut Cursor::new("y\n"), &mut Vec::new()).unwrap();
    assert!(reviewed["decisions"][0]["landed"].is_string(), "{reviewed}");
    id
}

fn frame(value: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(value).unwrap();
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(&body);
    out
}

fn decode(bytes: &[u8]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while let Some(at) = rest.windows(4).position(|window| window == b"\r\n\r\n") {
        let header = std::str::from_utf8(&rest[..at]).unwrap();
        let length: usize = header
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length:"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let start = at + 4;
        out.push(serde_json::from_slice(&rest[start..start + length]).unwrap());
        rest = &rest[start + length..];
    }
    out
}

fn session(messages: Vec<Value>) -> Vec<u8> {
    let mut input = Vec::new();
    input.extend(frame(
        &json!({"id": 1, "jsonrpc": "2.0", "method": "initialize", "params": {"capabilities": {"workspace": {"codeLens": {"refreshSupport": true}}}}}),
    ));
    for message in messages {
        input.extend(frame(&message));
    }
    input.extend(frame(&json!({"jsonrpc": "2.0", "method": "exit"})));
    input
}

fn drive(messages: Vec<Value>) -> Vec<Value> {
    let mut output = Vec::new();
    serve(&mut Cursor::new(session(messages)), &mut output);
    decode(&output)
}

fn drive_present(presence: Probe, messages: Vec<Value>) -> Vec<Value> {
    let mut output = Vec::new();
    serve_with_presence(&mut Cursor::new(session(messages)), &mut output, presence);
    decode(&output)
}

fn person() -> Probe {
    Probe {
        terminal: false,
        verifiable: true,
        markers: Vec::new(),
        ancestors: Vec::new(),
        elicitation: Vec::new(),
    }
}

fn lenses(ws: &Path) -> Vec<Value> {
    let request = json!({"id": 2, "jsonrpc": "2.0", "method": "textDocument/codeLens", "params": {"textDocument": {"uri": uri(ws, PROMPT_PATH)}}});
    let messages = drive(vec![request]);
    assert_eq!(
        answer(&messages, 1)["result"]["capabilities"]["executeCommandProvider"]["commands"],
        json!(["napl.approve"])
    );
    answer(&messages, 2)["result"].as_array().unwrap().clone()
}

/// The command the approve lens of a proposed amendment carries, as a client
/// would send it back.
fn approve_command(ws: &Path, id: &str) -> Value {
    let offered = lenses(ws);
    let lens = offered
        .iter()
        .find(|lens| lens["command"]["command"] == json!("napl.approve"))
        .unwrap_or_else(|| panic!("an approve lens: {offered:?}"));
    assert_eq!(lens["command"]["arguments"][0]["proposal"], json!(id));
    json!({"id": 3, "jsonrpc": "2.0", "method": "workspace/executeCommand", "params": {"command": "napl.approve", "arguments": lens["command"]["arguments"]}})
}

/// An anchored module with a proposed amendment waiting for a person.
fn waiting(label: &str) -> (Scratch, PathBuf, String) {
    let (scratch, ws) = anchored(label, PROMPT);
    let event = prompted(&ws, "allow partial refunds");
    write(
        &ws.join("app/refunds.py"),
        &format!("{REFUNDS_PY}{PARTIAL}"),
    );
    let id = propose(&ws, &event, "partial refunds", ADDED, [13, 14]);
    (scratch, ws, id)
}

fn refused(execute: Value, reason: &str) {
    let messages = drive_present(person(), vec![execute]);
    let refused = answer(&messages, 3);
    assert!(
        refused["error"]["message"]
            .as_str()
            .is_some_and(|message| message.starts_with(&format!("review-refused ({reason})"))),
        "{refused}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message["method"] == json!("workspace/codeLens/refresh")),
        "the lens is refreshed: {messages:?}"
    );
}

fn untouched(ws: &Path, id: &str) {
    assert_eq!(
        std::fs::read_to_string(ws.join(PROMPT_PATH)).unwrap(),
        PROMPT,
        "nothing landed"
    );
    assert_eq!(napl(ws, &["proposal", "show", id])["state"], "proposed");
}

fn uri(ws: &Path, rel: &str) -> String {
    format!("file://{}", ws.join(rel).to_string_lossy())
}

fn open(ws: &Path, rel: &str) -> Value {
    let text = std::fs::read_to_string(ws.join(rel)).unwrap();
    json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": uri(ws, rel), "text": text}}})
}

fn at(id: u64, method: &str, ws: &Path, rel: &str, line: u32) -> Value {
    json!({"id": id, "jsonrpc": "2.0", "method": method, "params": {"textDocument": {"uri": uri(ws, rel)}, "position": {"line": line, "character": 0}}})
}

fn answer(messages: &[Value], id: u64) -> Value {
    messages
        .iter()
        .find(|message| message["id"] == json!(id))
        .unwrap()
        .clone()
}

fn diagnostics(messages: &[Value], ws: &Path, rel: &str) -> Vec<Value> {
    messages
        .iter()
        .rfind(|message| message["params"]["uri"] == json!(uri(ws, rel)))
        .and_then(|message| message["params"]["diagnostics"].as_array())
        .cloned()
        .unwrap_or_default()
}

fn line_of(ws: &Path, rel: &str, needle: &str) -> u32 {
    std::fs::read_to_string(ws.join(rel))
        .unwrap()
        .lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("{needle:?} is not in {rel}")) as u32
}

#[test]
fn the_server_publishes_the_drift_findings_of_an_anchored_module() {
    let (_scratch, ws) = anchored("editor-drift", PROMPT);
    land_partial(&ws, "partial refunds");
    write(&ws.join("app/refunds.py"), "def unrelated():\n    pass\n");

    let published = drive(vec![open(&ws, "app/refunds.py"), open(&ws, PROMPT_PATH)]);
    let code = diagnostics(&published, &ws, "app/refunds.py");
    let codes: Vec<&str> = code.iter().filter_map(|d| d["code"].as_str()).collect();
    assert!(codes.contains(&"uncovered-change"), "{code:?}");
    assert!(codes.contains(&"stale-ref"), "{code:?}");
    assert!(
        !codes.contains(&"byte"),
        "a D1 mark already covers the file: {code:?}"
    );
    assert!(code.iter().all(|d| d["severity"] == json!(2)), "{code:?}");
    let prompt = diagnostics(&published, &ws, PROMPT_PATH);
    let marked = |code: &str| {
        prompt
            .iter()
            .find(|d| d["code"] == json!(code))
            .unwrap_or_else(|| panic!("{code} on the prompt: {prompt:?}"))["range"]["start"]["line"]
            .clone()
    };
    assert_eq!(marked("stale-ref"), json!(line_of(&ws, PROMPT_PATH, ADDED)));
    assert_eq!(
        marked("orphan-sentence"),
        json!(line_of(&ws, PROMPT_PATH, "A refund above"))
    );
}

#[test]
fn byte_drift_alone_informs_an_open_covered_file_and_clears_when_healed() {
    let (_scratch, ws) = anchored("editor-byte", PROMPT);
    let landed = std::fs::read_to_string(ws.join("app/refunds.py")).unwrap();
    let shortened = landed.replace("LIMIT = 50\n", "");
    write(&ws.join("app/refunds.py"), &shortened);
    let removed = drive(vec![open(&ws, "app/refunds.py")]);
    let marks = diagnostics(&removed, &ws, "app/refunds.py");
    assert_eq!(marks.len(), 1, "{marks:?}");
    assert_eq!(marks[0]["code"], "uncovered-change");
    let said = marks[0]["message"].as_str().unwrap();
    assert!(said.contains("lines removed here: 1"), "{said}");

    let extended = format!("{landed}\nAUDIT = True\n");
    write(&ws.join("app/refunds.py"), &extended);
    napl(&ws, &["add", "--module", "refunds"]);
    napl(&ws, &["commit"]);
    write(&ws.join("app/refunds.py"), &landed);

    let change = |text: &str| json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {"textDocument": {"uri": uri(&ws, "app/refunds.py")}, "contentChanges": [{"text": text}]}});
    let healed = drive(vec![open(&ws, "app/refunds.py")]);
    let marks = diagnostics(&healed, &ws, "app/refunds.py");
    assert!(
        marks
            .iter()
            .any(|d| d["code"] == json!("byte") && d["severity"] == json!(3)),
        "{marks:?}"
    );

    write(&ws.join("app/refunds.py"), &extended);
    let after = drive(vec![change(&extended)]);
    let marks = diagnostics(&after, &ws, "app/refunds.py");
    assert!(marks.iter().all(|d| d["code"] != "byte"), "{marks:?}");
}

#[test]
fn a_person_approves_from_the_approve_lens_and_the_amendment_lands() {
    let (_scratch, ws, id) = waiting("editor-approve");
    let execute = approve_command(&ws, &id);
    let nameless = json!({"id": 4, "jsonrpc": "2.0", "method": "workspace/executeCommand", "params": {"command": "napl.approve", "arguments": [{"proposal": id}]}});

    let messages = drive_present(person(), vec![nameless, execute]);

    assert_eq!(
        answer(&messages, 4)["error"]["code"],
        json!(-32602),
        "no workspace is guessed from the server's own directory"
    );
    let done = answer(&messages, 3)["result"].clone();
    assert_eq!(done["satisfied"], true, "{done}");
    assert!(done["landed"].is_string(), "{done}");
    assert!(std::fs::read_to_string(ws.join(PROMPT_PATH))
        .unwrap()
        .contains(ADDED));
    assert_eq!(napl(&ws, &["proposal", "show", &id])["state"], "landed");
    let state = napl(&ws, &["q", ".state"]);
    assert!(
        state["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|decision| decision["outcome"] == "approved" && decision["surface"] == "ide"),
        "{state}"
    );
    assert!(
        lenses(&ws).is_empty(),
        "a landed proposal offers no approval"
    );
}

#[test]
fn the_approve_lens_carries_the_module_the_rationale_and_the_sentence_diff() {
    let (_scratch, ws) = anchored("editor-lens-diff", PROMPT);
    let event = prompted(&ws, "refunds are stricter");
    let plan = napl(&ws, &["status", "--module", "refunds"]);
    let lowers = plan["plan"]["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .find(|one| one["text"] == json!("A refund lowers the balance."))
        .unwrap_or_else(|| panic!("the sentence: {plan}"))["id"]
        .clone();
    let proposed = tool(
        &ws,
        "napl_propose",
        json!({
            "promptEventIds": [event], "disposition": "amended", "module": "refunds", "rationale": "stricter refunds",
            "ops": [
                {"op": "modify-sentence", "sentence": lowers, "text": "A refund lowers the balance at once."},
                {"op": "add-section", "title": "Partial", "level": 2, "sentences": [ADDED]},
            ],
        }),
    );
    let id = proposed["proposalId"]
        .as_str()
        .unwrap_or_else(|| panic!("no proposal: {proposed}"));

    let shown = approve_command(&ws, id)["params"]["arguments"][0].clone();

    assert_eq!(shown["module"], "refunds", "{shown}");
    assert_eq!(shown["rationale"], "stricter refunds", "{shown}");
    assert_eq!(
        shown["changed"],
        json!([{"from": "A refund lowers the balance.", "to": "A refund lowers the balance at once."}]),
        "{shown}"
    );
    assert_eq!(shown["added"], json!(["## Partial", ADDED]), "{shown}");
    assert_eq!(shown["removed"], json!([]), "{shown}");
    assert!(shown["shown"].as_str().is_some_and(|one| !one.is_empty()));
}

#[test]
fn a_proposal_revised_after_the_lens_rendered_is_not_approved() {
    let (_scratch, ws, id) = waiting("editor-revised");
    let execute = approve_command(&ws, &id);
    conduct(
        &ws,
        "tester",
        &mut Cursor::new("e\nA partial refund closes the order.\ns\n"),
        &mut Vec::new(),
    )
    .unwrap();
    assert_ne!(
        approve_command(&ws, &id)["params"]["arguments"][0]["shown"],
        execute["params"]["arguments"][0]["shown"]
    );

    refused(execute, "proposal-changed");

    untouched(&ws, &id);
}

#[test]
fn an_approval_that_does_not_say_what_was_shown_is_refused() {
    let (_scratch, ws, id) = waiting("editor-unshown");
    let mut execute = approve_command(&ws, &id);
    execute["params"]["arguments"][0]
        .as_object_mut()
        .unwrap()
        .remove("shown");

    refused(execute, "not-shown");

    untouched(&ws, &id);
}

#[test]
fn an_approval_under_a_harness_ancestor_is_refused_and_nothing_lands() {
    let (scratch, ws, id) = waiting("editor-refused");
    let execute = approve_command(&ws, &id);
    let under_agent = Probe {
        ancestors: vec!["claude:7".to_string()],
        ..person()
    };

    let messages = drive_present(under_agent, vec![execute.clone()]);

    let refused = answer(&messages, 3);
    assert!(
        refused["error"]["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("review-refused (harness-ancestor)")),
        "{refused}"
    );
    untouched(&ws, &id);

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let harness = scratch.root.join("claude");
        std::os::unix::fs::symlink("/bin/sh", &harness).unwrap();
        let mut child = Command::new(&harness)
            .args(["-c", "\"$0\" lsp; :", env!("CARGO_BIN_EXE_napl")])
            .current_dir(&ws)
            .env_clear()
            .env("XDG_DATA_HOME", data_home())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&session(vec![execute]))
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let refused = answer(&decode(&output.stdout), 3);
        assert!(
            refused["error"]["message"]
                .as_str()
                .is_some_and(|message| message.starts_with("review-refused (harness-ancestor)")),
            "the server probes its own process: {refused}"
        );
        untouched(&ws, &id);
    }
}

#[test]
fn a_verdict_awaiting_a_direction_reaches_status_the_digest_the_state_tool_the_editor_and_ci() {
    let (_scratch, ws) = anchored("editor-verdict", PROMPT);
    land_partial(&ws, "partial refunds");
    let bundle = tool(&ws, "napl_drift_bundle", json!({}));
    let item = bundle["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["sentenceText"].as_str().unwrap().contains(ADDED))
        .unwrap_or_else(|| panic!("the claimed sentence: {bundle}"));
    let sentence = item["sentenceRef"].as_str().unwrap().to_string();
    let judged = tool(
        &ws,
        "napl_drift_verdict",
        json!({"bundleId": bundle["bundleId"], "judge": {"harness": "test-harness"},
            "verdicts": [{"sentenceRef": sentence, "verdict": "code-deviates", "evidence": "no partial path"}]}),
    );
    assert_eq!(judged["awaitingDirection"], json!([sentence]), "{judged}");

    let status = napl(&ws, &["status"]);
    assert_eq!(
        status["awaitingDirection"][0]["sentence"],
        json!(sentence),
        "{status}"
    );

    let started: Value = serde_json::from_str(&pipe(
        &ws,
        &["hook", "claude-code", "session-start"],
        &json!({"session_id": "s2", "cwd": ws}).to_string(),
    ))
    .unwrap();
    let digest = started["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        digest.contains("drift verdicts awaiting a person's direction in napl review: 1"),
        "{digest}"
    );
    assert!(
        digest.contains(&format!("- {sentence}: code-deviates")),
        "{digest}"
    );

    let module = napl(&ws, &["status", "--module", "refunds"]);
    assert_eq!(
        module["awaitingDirection"], status["awaitingDirection"],
        "{module}"
    );

    let state = tool(&ws, "napl_state", json!({}));
    assert_eq!(state["drift"]["d2Open"], 1, "{state}");

    let published = drive(vec![open(&ws, PROMPT_PATH), open(&ws, "app/refunds.py")]);
    for (rel, line) in [
        (PROMPT_PATH, line_of(&ws, PROMPT_PATH, ADDED)),
        ("app/refunds.py", 12),
    ] {
        let found = diagnostics(&published, &ws, rel);
        assert!(
            found
                .iter()
                .any(|one| one["code"] == json!("semantic-drift")
                    && one["severity"] == json!(2)
                    && one["range"]["start"]["line"] == json!(line)),
            "{rel}: {found:?}"
        );
    }

    let checked = napl(&ws, &["ci", "drift", "--base-policy-absent"]);
    assert_eq!(
        checked["verdicts"][0]["sentence"],
        json!(sentence),
        "{checked}"
    );
    assert_eq!(checked["conclusion"], "warning", "{checked}");
}

#[test]
fn a_covered_line_hovers_to_its_sentence_and_why_and_lines_count_docs_fences() {
    let (_scratch, ws) = anchored("editor-hover", DOCS_PROMPT);
    land_partial(&ws, "customers may take part of their money back");
    let sentence_line = line_of(&ws, PROMPT_PATH, ADDED);

    let messages = drive(vec![
        at(2, "textDocument/hover", &ws, "app/refunds.py", 13),
        at(3, "textDocument/definition", &ws, "app/refunds.py", 13),
    ]);
    let hover = answer(&messages, 2)["result"]["contents"]["value"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(hover.contains(ADDED), "{hover}");
    assert!(
        hover.contains("why: customers may take part of their money back"),
        "{hover}"
    );
    assert!(hover.contains("approved by tester (tty)"), "{hover}");
    let named = format!("{PROMPT_PATH}:{0}-{0}", sentence_line + 1);
    assert!(hover.contains(&named), "{named} in {hover}");
    let definition = answer(&messages, 3)["result"].clone();
    assert_eq!(
        definition[0]["range"]["start"]["line"],
        json!(sentence_line),
        "{definition}"
    );
}

#[test]
fn hover_definition_and_diagnostics_of_a_prompt_with_a_docs_fence_use_file_lines() {
    let scratch = scratch("editor-fence-lines");
    let ws = scratch.root.join("ws");
    let prompt = "---\nmodule: sample\ndeps: []\ntargets: [rust]\n---\n:::docs\n# Sample\n\nDocs.\n:::\n\nThe contract version constant.\n";
    write(&ws.join("sample.napl"), prompt);
    write(&ws.join("sample/src/lib.rs"), "const V: u32 = 1;\n");
    write(
        &ws.join(".napl/attribution/sample.yaml"),
        "module: sample\ntarget: rust\nstale: true\nentries:\n  - promptLines:\n      - 1\n      - 1\n    file: sample/src/lib.rs\n    lines:\n      - 1\n      - 1\n    note: the constant\n",
    );
    let sentence = line_of(&ws, "sample.napl", "contract version constant");
    let messages = drive(vec![
        open(&ws, "sample.napl"),
        at(2, "textDocument/hover", &ws, "sample.napl", sentence),
        at(3, "textDocument/definition", &ws, "sample/src/lib.rs", 0),
    ]);
    assert!(answer(&messages, 2)["result"]["contents"]["value"]
        .as_str()
        .is_some_and(|text| text.contains("sample/src/lib.rs:1-1")));
    assert_eq!(
        answer(&messages, 3)["result"][0]["range"]["start"]["line"],
        json!(sentence)
    );
    assert_eq!(
        diagnostics(&messages, &ws, "sample.napl")[0]["range"]["start"]["line"],
        json!(sentence)
    );
}

#[test]
fn a_finding_after_a_docs_fence_is_reported_on_its_file_line() {
    let scratch = scratch("editor-check");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    let broken = "---\nmodule: broken\ndeps: []\ntargets: [rust]\n---\n:::docs\n# Broken\n\nDocs.\n:::\n\nProse.\n\n::: test\nname: broken\nexpect: {oops\n:::\n";
    write(&ws.join("broken.napl"), broken);
    let report = napl(&ws, &["check", "broken.napl"]);
    assert_eq!(
        report["findings"][0]["line"],
        json!(line_of(&ws, "broken.napl", "expect: {oops") + 1),
        "{report}"
    );
}

#[test]
fn status_shows_the_end_of_support_from_the_file_napl_sync_keeps() {
    let (_scratch, ws) = anchored("editor-notice", PROMPT);
    let notice = ws.join(".napl/sync-notice.json");
    let shown = json!({"supportEnded": "2026-01-01", "link": "https://napl.example/docs/sync"});
    write(
        &notice,
        "{\"v\":1,\"supportEnded\":\"2026-01-01\",\"link\":\"https://napl.example/docs/sync\"}\n",
    );
    for args in [
        &["status"][..],
        &["status", "--human"],
        &["status", "--module", "refunds"],
    ] {
        assert_eq!(napl(&ws, args)["deprecation"], shown, "{args:?}");
    }
    std::fs::remove_file(&notice).unwrap();
    assert_eq!(napl(&ws, &["status"]).get("deprecation"), None);
}

#[test]
fn status_and_the_document_show_proposals_capture_gaps_and_the_sync_state() {
    let (_scratch, ws) = anchored("editor-records", PROMPT);
    let id = land_partial(&ws, "partial refunds");
    let event = prompted(&ws, "name the limit");
    let draft = propose(
        &ws,
        &event,
        "an unshared draft",
        "The limit is fifty.",
        [3, 3],
    );
    napl::event_store::links::record_gap(&ws, "no-hook-events", "for the test").unwrap();
    write(
        &ws.join(".napl/sync-state.json"),
        "{\"v\":1,\"branch\":\"main\",\"local\":\"a\",\"remote\":\"b\",\"relation\":\"behind\"}\n",
    );

    assert_eq!(napl(&ws, &["status"])["sync"]["relation"], "behind");
    let state = napl(&ws, &["q", ".state"]);
    assert_eq!(state["sync"]["remote"], "b", "{state}");
    assert_eq!(state["captureGaps"]["total"], json!(1), "{state}");
    assert_eq!(state["captureGaps"]["byReason"]["no-hook-events"], json!(1));
    let listed: Vec<(&str, &str)> = state["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["id"].as_str().unwrap(), p["state"].as_str().unwrap()))
        .collect();
    assert!(listed.contains(&(id.as_str(), "landed")), "{listed:?}");
    assert!(listed.contains(&(draft.as_str(), "proposed")), "{listed:?}");
    assert!(state["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|decision| decision["outcome"] == "approved"));
    assert!(!state["promptRefs"].as_array().unwrap().is_empty());

    let shareable = napl(&ws, &["q", ".state", "--shareable"]);
    let shared: Vec<&str> = shareable["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(shared, [id.as_str()], "{shareable}");
}
