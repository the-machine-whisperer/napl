mod common;

use common::{napl, read, scratch, write, Scratch};
use napl::amend::REFUSAL_CODES;
use napl::event_store::{layout, links, record, writer};
use napl::mcp::{
    handle_bytes, handle_line, tool_definitions, Session, DRAFT_DIR, PROTOCOL_VERSIONS,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn help_names(dir: &std::path::Path) -> Vec<String> {
    let result = napl(dir, &["help", "--json"]);
    let listed: Value = serde_json::from_slice(&result.stdout).unwrap();
    listed["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap().to_string())
        .collect()
}

const PRICING: &str = "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n# Pricing\n\nA quote takes order lines.\n\n## Shipping\n\nShipping is free from 10000 cents. Otherwise shipping is 490 cents. An empty order ships free.\n\n## Tax\n\nVAT is 2000 basis points.\n";

const E1: &str = "01J00000000000000000000001";
const E2: &str = "01J00000000000000000000002";

fn isolate_data_home() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let home =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("mcp-data-{}", std::process::id()));
        std::env::set_var("XDG_DATA_HOME", home);
    });
}

fn seed_events(root: &Path) {
    isolate_data_home();
    let dir = layout::segments_dir(&links::data_dir(root).unwrap());
    let mut segment = writer::create(&dir, "seed").unwrap();
    for id in [E1, E2] {
        let event = json!({"v": 1, "harness": "claude-code", "event": "prompt", "session": "s", "at": "t", "prompt": "seeded"});
        segment.append(&record::event(id, event)).unwrap();
    }
}

fn workspace(label: &str) -> (Scratch, PathBuf) {
    workspace_of(label, PRICING)
}

fn workspace_of(label: &str, module_text: &str) -> (Scratch, PathBuf) {
    let dir = scratch(label);
    let root = dir.root.join("ws");
    std::fs::create_dir_all(root.join(".napl")).unwrap();
    write(&root.join("quote/pricing.napl"), module_text);
    write(
        &root.join("quote/src/pricing.ts"),
        "export const a = 1\nexport const b = 2\nexport const c = 3\n",
    );
    write(&root.join("README.md"), "outside the cover\n");
    seed_events(&root);
    (dir, root)
}

fn session(root: &Path) -> Session {
    Session::new(Some(root.to_path_buf()))
}

fn request(session: &mut Session, method: &str, params: Value) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}).to_string();
    handle_line(session, &line).expect("a request is answered")
}

fn call(session: &mut Session, tool: &str, arguments: Value) -> (Value, bool) {
    let reply = request(
        session,
        "tools/call",
        json!({"name": tool, "arguments": arguments}),
    );
    let result = &reply["result"];
    let text: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        text, result["structuredContent"],
        "the text content mirrors structuredContent"
    );
    (
        result["structuredContent"].clone(),
        result["isError"].as_bool().unwrap(),
    )
}

fn state(session: &mut Session) -> Value {
    let (state, failed) = call(session, "napl_state", json!({"depth": "full"}));
    assert!(!failed, "{state}");
    state
}

fn sentence_id(state: &Value, anchor: &str, index: usize) -> String {
    let sections = state["modules"][0]["sections"].as_array().unwrap();
    let section = sections
        .iter()
        .find(|section| section["anchor"] == anchor)
        .unwrap();
    section["sentences"][index]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn amended(ops: Value) -> Value {
    json!({"promptEventIds": [E1], "disposition": "amended", "module": "pricing", "ops": ops})
}

fn proposal(root: &Path, id: &str) -> Value {
    serde_json::from_str(&read(
        &root
            .join(DRAFT_DIR)
            .join("proposals")
            .join(format!("{id}.json")),
    ))
    .unwrap()
}

fn propose_ok(session: &mut Session, root: &Path, arguments: Value) -> Value {
    let (outcome, failed) = call(session, "napl_propose", arguments);
    assert!(!failed, "{outcome}");
    assert_eq!(outcome["outcome"], "proposed");
    assert_eq!(outcome["policy"]["needsApproval"], true);
    proposal(root, outcome["proposalId"].as_str().unwrap())
}

fn refusal(session: &mut Session, arguments: Value) -> Value {
    let (outcome, failed) = call(session, "napl_propose", arguments);
    assert!(failed, "{outcome}");
    assert_eq!(outcome["outcome"], "invalid");
    outcome["refusal"].clone()
}

fn result_text(proposal: &Value) -> String {
    proposal["result"]["text"].as_str().unwrap().to_string()
}

#[test]
fn initialize_negotiates_the_revision_and_lists_both_tools_with_schemas() {
    let (_dir, root) = workspace("mcp-init");
    let mut session = session(&root);
    let reply = request(
        &mut session,
        "initialize",
        json!({"protocolVersion": "2025-11-25"}),
    );
    assert_eq!(reply["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(
        reply["result"]["capabilities"]["tools"]["listChanged"],
        false
    );
    let fallback = request(
        &mut session,
        "initialize",
        json!({"protocolVersion": "1999-01-01"}),
    );
    assert_eq!(fallback["result"]["protocolVersion"], "2025-11-25");
    assert!(handle_line(
        &mut session,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
    )
    .is_none());
    assert!(session.initialized);
    let listed = request(&mut session, "tools/list", json!({}));
    let tools = listed["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["napl_state", "napl_propose"]);
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert_eq!(tool["outputSchema"]["type"], "object");
    }
    let codes = &tools[1]["outputSchema"]["properties"]["refusal"]["properties"]["code"]["enum"];
    assert_eq!(codes, &json!(REFUSAL_CODES));
    assert_eq!(tool_definitions(), listed["result"]["tools"]);
}

#[test]
fn protocol_errors_are_json_rpc_errors_and_notifications_get_no_reply() {
    let (_dir, root) = workspace("mcp-rpc");
    let mut session = session(&root);
    let parse = handle_line(&mut session, "{not json").unwrap();
    assert_eq!(parse["error"]["code"], -32700);
    let batch = handle_line(&mut session, "[]").unwrap();
    assert_eq!(batch["error"]["code"], -32600);
    let version = handle_line(&mut session, r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#).unwrap();
    assert_eq!(version["error"]["code"], -32600);
    assert_eq!(
        request(&mut session, "nope", json!({}))["error"]["code"],
        -32601
    );
    let unknown = request(
        &mut session,
        "tools/call",
        json!({"name": "napl_land", "arguments": {}}),
    );
    assert_eq!(unknown["error"]["code"], -32602);
    assert_eq!(
        request(&mut session, "ping", json!({}))["result"],
        json!({})
    );
    assert!(handle_line(&mut session, r#"{"jsonrpc":"2.0","id":3,"result":{}}"#).is_none());
}

#[test]
fn napl_state_lists_modules_sections_and_full_sentence_ids() {
    let (_dir, root) = workspace("mcp-state");
    let mut session = session(&root);
    let (digest, failed) = call(&mut session, "napl_state", json!({}));
    assert!(!failed);
    let module = &digest["modules"][0];
    assert_eq!(module["name"], "pricing");
    assert_eq!(module["path"], "quote/pricing.napl");
    assert_eq!(module["base"], napl_store::hash::content_hash(PRICING));
    let anchors: Vec<&str> = module["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|section| section["anchor"].as_str().unwrap())
        .collect();
    assert_eq!(anchors, ["pricing", "shipping", "tax"]);
    assert_eq!(module["sections"][1]["sentenceCount"], 3);
    assert!(module["sections"][1].get("sentences").is_none());
    let full = state(&mut session);
    let shipping = &full["modules"][0]["sections"][1]["sentences"];
    assert_eq!(shipping[1]["text"], "Otherwise shipping is 490 cents.");
    assert!(shipping[1]["ref"]
        .as_str()
        .unwrap()
        .starts_with("pricing#shipping/"));
    assert_eq!(full["drift"], json!({"d0": 0, "d1": 0, "d2Open": null}));
    let open: Vec<&str> = full["undispositioned"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["promptEventId"].as_str().unwrap())
        .collect();
    assert_eq!(open, [E1, E2]);
    assert_eq!(full["openProposals"], json!([]));
    let (scoped, _) = call(
        &mut session,
        "napl_state",
        json!({"scope": {"paths": ["elsewhere/x.ts"]}}),
    );
    assert_eq!(scoped["modules"], json!([]));
}

#[test]
fn napl_propose_records_a_disposition_that_needs_no_ops() {
    let (_dir, root) = workspace("mcp-record");
    let mut session = session(&root);
    for disposition in ["transient", "deferred", "no-spec-change", "abandoned"] {
        let (outcome, failed) = call(
            &mut session,
            "napl_propose",
            json!({"promptEventIds": [E1], "disposition": disposition, "reason": "run"}),
        );
        assert!(!failed);
        assert_eq!(outcome["outcome"], "recorded");
        assert_eq!(outcome["policy"]["needsApproval"], false);
    }
    let log = read(&root.join(DRAFT_DIR).join("dispositions.jsonl"));
    assert_eq!(log.lines().count(), 4);
    assert_eq!(read(&root.join("quote/pricing.napl")), PRICING);
}

#[test]
fn every_op_kind_drafts_a_proposal_that_validates_against_its_base() {
    let (_dir, root) = workspace("mcp-ops");
    let mut session = session(&root);
    let full = state(&mut session);
    let first = sentence_id(&full, "shipping", 0);
    let second = sentence_id(&full, "shipping", 1);
    let tax = sentence_id(&full, "tax", 0);
    let drafted = propose_ok(
        &mut session,
        &root,
        json!({
            "promptEventIds": [E1, E2],
            "disposition": "amended",
            "module": "pricing",
            "ops": [
                {"op": "modify-sentence", "sentence": first, "text": "Shipping is free from 7500 cents."},
                {"op": "remove-sentence", "sentence": second},
                {"op": "add-sentence", "section": "tax", "after": tax, "text": "The quote reports the VAT rate."},
                {"op": "add-sentence", "section": "pricing", "text": "A quote may carry a promo code."},
                {"op": "add-section", "after": "pricing", "title": "Rounding", "level": 2, "sentences": ["Amounts round half up."]},
                {"op": "rename-section", "section": "tax", "title": "Value added tax"}
            ],
            "attribution": [
                {"sentence": first, "path": "quote/src/pricing.ts", "lines": [1, 2]},
                {"sentence": {"promptLines": [9, 9]}, "path": "quote/src/pricing.ts", "lines": "file", "direction": "prompt_to_code"}
            ],
            "rationale": "every op kind"
        }),
    );
    let result = result_text(&drafted);
    assert_eq!(
        result,
        "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n# Pricing\n\nA quote takes order lines.\n\nA quote may carry a promo code.\n\n## Shipping\n\nShipping is free from 7500 cents. An empty order ships free.\n\n## Value added tax {#tax}\n\nVAT is 2000 basis points. The quote reports the VAT rate.\n\n## Rounding\n\nAmounts round half up.\n"
    );
    napl::source::parse_source("quote/pricing.napl", &result).unwrap();
    assert_eq!(drafted["base"], napl_store::hash::content_hash(PRICING));
    assert_eq!(
        drafted["result"]["hash"],
        napl_store::hash::content_hash(&result)
    );
    assert_eq!(drafted["promptRefs"], json!([{"id": E1}, {"id": E2}]));
    let canonical = drafted["canonical"].as_array().unwrap();
    assert!(canonical
        .iter()
        .any(|block| block["level"] == "subSpan" && block["change"] == "removed"));
    assert!(canonical
        .iter()
        .any(|block| block["level"] == "atom" && block["change"] == "added"));
    for block in canonical {
        if let Some(old) = block["old"]["text"].as_str() {
            assert!(PRICING.contains(old));
        }
        if let Some(new) = block["new"]["text"].as_str() {
            assert!(result.contains(new));
        }
    }
    assert_eq!(
        read(&root.join("quote/pricing.napl")),
        PRICING,
        "proposing never edits the module"
    );
    let listed = state(&mut session);
    assert_eq!(listed["openProposals"][0]["status"], "open");
    assert_eq!(listed["openProposals"][0]["summary"], "every op kind");
}

#[test]
fn removing_sentences_and_sections_keeps_the_prompt_well_formed() {
    let (_dir, root) = workspace("mcp-remove");
    let mut session = session(&root);
    let full = state(&mut session);
    let ids: Vec<String> = (0..3)
        .map(|index| sentence_id(&full, "shipping", index))
        .collect();
    let tail = propose_ok(
        &mut session,
        &root,
        amended(
            json!([{"op": "remove-sentence", "sentence": ids[1]}, {"op": "remove-sentence", "sentence": ids[2]}]),
        ),
    );
    assert!(
        result_text(&tail).contains("## Shipping\n\nShipping is free from 10000 cents.\n\n## Tax")
    );
    let all = propose_ok(
        &mut session,
        &root,
        amended(json!([
            {"op": "remove-sentence", "sentence": ids[0]},
            {"op": "remove-sentence", "sentence": ids[1]},
            {"op": "remove-sentence", "sentence": ids[2]}
        ])),
    );
    assert!(result_text(&all).contains("## Shipping\n\n## Tax"));
    let section = propose_ok(
        &mut session,
        &root,
        amended(json!([{"op": "remove-section", "section": "tax"}])),
    );
    assert!(result_text(&section).ends_with("An empty order ships free.\n"));
    let renamed = propose_ok(
        &mut session,
        &root,
        amended(json!([{"op": "rename-section", "section": "shipping", "title": "Delivery"}])),
    );
    assert!(result_text(&renamed).contains("## Delivery {#shipping}\n"));
}

#[test]
fn a_proposal_whose_base_moved_is_reported_applied_or_stale() {
    let (_dir, root) = workspace("mcp-stale");
    let mut session = session(&root);
    let drafted = propose_ok(
        &mut session,
        &root,
        amended(
            json!([{"op": "add-sentence", "section": "tax", "text": "VAT is shown per line."}]),
        ),
    );
    write(&root.join("quote/pricing.napl"), &result_text(&drafted));
    assert_eq!(state(&mut session)["openProposals"][0]["status"], "applied");
    write(
        &root.join("quote/pricing.napl"),
        &PRICING.replace("490", "500"),
    );
    assert_eq!(state(&mut session)["openProposals"][0]["status"], "stale");
}

fn refusal_cases(state: &Value) -> Vec<(&'static str, Value)> {
    let first = sentence_id(state, "shipping", 0);
    let stale = format!("{}:0000000000000000", first.split(':').next().unwrap());
    let moved = format!("9.0:{}", first.split(':').nth(1).unwrap());
    let tax = sentence_id(state, "tax", 0);
    let claim = |path: &str| json!([{"sentence": first, "path": path, "lines": "file"}]);
    let add = json!([{"op": "add-sentence", "section": "tax", "text": "One more."}]);
    let with_claims = |claims: Value| json!({"promptEventIds": [E1], "disposition": "amended", "module": "pricing", "ops": add, "attribution": claims});
    vec![
        ("usage", json!({"promptEventIds": [E1]})),
        (
            "reference-unresolvable",
            json!({"promptEventIds": [], "disposition": "transient"}),
        ),
        (
            "reference-unresolvable",
            json!({"promptEventIds": ["unknown"], "disposition": "transient"}),
        ),
        (
            "usage",
            json!({"promptEventIds": [E1], "disposition": "transient", "ops": []}),
        ),
        (
            "usage",
            json!({"promptEventIds": [E1], "disposition": "amended", "module": "pricing"}),
        ),
        (
            "usage",
            json!({"promptEventIds": [E1], "disposition": "amended", "module": "pricing", "fromWorkingTree": true}),
        ),
        ("usage", amended(json!([{"op": "split-sentence"}]))),
        (
            "usage",
            amended(json!([{"op": "remove-sentence", "sentence": "shipping"}])),
        ),
        (
            "usage",
            amended(json!([{"op": "add-section", "title": "X", "level": 9, "sentences": []}])),
        ),
        (
            "usage",
            json!({"promptEventIds": [E1], "disposition": "transient", "extra": 1}),
        ),
        (
            "reference-unresolvable",
            json!({"promptEventIds": [E1], "disposition": "amended", "module": "billing", "ops": add}),
        ),
        (
            "reference-unresolvable",
            amended(json!([{"op": "add-sentence", "section": "nowhere", "text": "X."}])),
        ),
        (
            "reference-unresolvable",
            with_claims(
                json!([{"sentence": {"promptLines": [90, 91]}, "path": "quote/src/pricing.ts", "lines": "file"}]),
            ),
        ),
        (
            "reference-unresolvable",
            with_claims(
                json!([{"sentence": first, "path": "quote/src/pricing.ts", "lines": [2, 40]}]),
            ),
        ),
        (
            "reference-unresolvable",
            json!({"promptEventIds": [E1], "disposition": "amended", "module": "pricing", "ops": add, "resolves": "p-0"}),
        ),
        (
            "sentence-not-found",
            amended(json!([{"op": "remove-sentence", "sentence": stale}])),
        ),
        (
            "sentence-not-found",
            amended(json!([{"op": "modify-sentence", "sentence": moved, "text": "X."}])),
        ),
        (
            "op-not-applicable",
            amended(
                json!([{"op": "modify-sentence", "sentence": first, "text": "Shipping is free from 10000 cents."}]),
            ),
        ),
        (
            "op-not-applicable",
            amended(json!([{"op": "modify-sentence", "sentence": first, "text": "A\nB"}])),
        ),
        (
            "op-not-applicable",
            amended(json!([{"op": "add-sentence", "section": "tax", "text": "# Heading"}])),
        ),
        (
            "op-not-applicable",
            amended(
                json!([{"op": "add-sentence", "section": "shipping", "after": tax, "text": "X."}]),
            ),
        ),
        (
            "op-not-applicable",
            amended(
                json!([{"op": "remove-sentence", "sentence": first}, {"op": "modify-sentence", "sentence": first, "text": "Y."}]),
            ),
        ),
        (
            "op-not-applicable",
            amended(
                json!([{"op": "remove-section", "section": "tax"}, {"op": "add-sentence", "section": "tax", "text": "Y."}]),
            ),
        ),
        (
            "op-not-applicable",
            amended(
                json!([{"op": "remove-section", "section": "shipping"}, {"op": "remove-sentence", "sentence": tax}, {"op": "modify-sentence", "sentence": first, "text": "Z."}]),
            ),
        ),
        (
            "op-not-applicable",
            amended(json!([{"op": "rename-section", "section": "tax", "title": "Tax"}])),
        ),
        (
            "anchor-collision",
            amended(
                json!([{"op": "add-section", "title": "Tax", "level": 2, "sentences": ["X."]}]),
            ),
        ),
        (
            "anchor-collision",
            amended(
                json!([{"op": "add-section", "title": "New", "anchor": "shipping", "level": 2, "sentences": []}]),
            ),
        ),
        (
            "anchor-collision",
            amended(
                json!([{"op": "add-section", "title": "New", "level": 2, "sentences": []}, {"op": "add-section", "title": "new", "level": 3, "sentences": []}]),
            ),
        ),
        (
            "attribution-out-of-cover",
            with_claims(claim("../outside.ts")),
        ),
        ("attribution-out-of-cover", with_claims(claim("README.md"))),
        (
            "attribution-out-of-cover",
            with_claims(claim("quote/pricing.napl")),
        ),
        (
            "attribution-out-of-cover",
            with_claims(claim("quote/src/missing.ts")),
        ),
        (
            "attribution-out-of-cover",
            with_claims(claim("/etc/passwd")),
        ),
        (
            "prompt-invalid",
            amended(json!([{"op": "add-sentence", "section": "tax", "text": ":::docs"}])),
        ),
    ]
}

#[test]
fn each_refusal_code_is_produced_with_a_location_and_a_hint() {
    let (_dir, root) = workspace("mcp-refusals");
    let mut session = session(&root);
    let full = state(&mut session);
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for (code, arguments) in refusal_cases(&full) {
        let refused = refusal(&mut session, arguments.clone());
        assert_eq!(refused["code"], code, "{arguments}: {refused}");
        assert!(!refused["where"].as_str().unwrap().is_empty());
        assert!(!refused["hint"].as_str().unwrap().is_empty());
        seen.insert(code);
    }
    let mut none = Session::new(None);
    let refused = refusal(
        &mut none,
        json!({"promptEventIds": [E1], "disposition": "transient"}),
    );
    assert_eq!(refused["code"], "io-error");
    let (state_refusal, failed) = call(&mut none, "napl_state", json!({}));
    assert!(failed);
    assert_eq!(state_refusal["refusal"]["code"], "io-error");
    seen.insert("io-error");
    let (bad_scope, failed) = call(
        &mut session,
        "napl_state",
        json!({"scope": {"modules": ["billing"]}}),
    );
    assert!(failed);
    assert_eq!(bad_scope["refusal"]["code"], "reference-unresolvable");
    let (bad_depth, _) = call(&mut session, "napl_state", json!({"depth": "deep"}));
    assert_eq!(bad_depth["refusal"]["code"], "usage");
    assert_eq!(seen, REFUSAL_CODES.into_iter().collect::<BTreeSet<&str>>());
    assert!(
        !root.join(DRAFT_DIR).join("proposals").exists(),
        "no refusal drafts a proposal"
    );
}

#[test]
fn a_moved_sentence_refusal_names_the_id_to_retry_with() {
    let (_dir, root) = workspace("mcp-moved");
    let mut session = session(&root);
    let full = state(&mut session);
    let first = sentence_id(&full, "shipping", 0);
    let moved = format!("9.0:{}", first.split(':').nth(1).unwrap());
    let refused = refusal(
        &mut session,
        amended(
            json!([{"op": "modify-sentence", "sentence": moved, "text": "Shipping is free from 7500 cents."}]),
        ),
    );
    assert!(
        refused["hint"].as_str().unwrap().contains(&first),
        "{refused}"
    );
    propose_ok(
        &mut session,
        &root,
        amended(
            json!([{"op": "modify-sentence", "sentence": first, "text": "Shipping is free from 7500 cents."}]),
        ),
    );
}

#[test]
fn an_unwritable_draft_area_and_an_unreadable_workspace_refuse_with_io_or_prompt_codes() {
    let (_dir, root) = workspace("mcp-io");
    write(
        &root.join(DRAFT_DIR),
        "a file where the draft directory belongs",
    );
    let mut session = session(&root);
    let refused = refusal(
        &mut session,
        amended(json!([{"op": "add-sentence", "section": "tax", "text": "One more."}])),
    );
    assert_eq!(refused["code"], "io-error");
    write(&root.join("quote/broken.napl"), "no frontmatter\n");
    let (state, failed) = call(&mut session, "napl_state", json!({}));
    assert!(failed);
    assert_eq!(state["refusal"]["code"], "prompt-invalid");
}

#[test]
fn help_lists_mcp() {
    let dir = scratch("mcp-help");
    assert!(help_names(&dir.root).contains(&"mcp".to_string()));
}

#[test]
fn napl_mcp_serves_line_delimited_json_rpc_on_stdio_and_exits_zero_at_end_of_input() {
    let (_dir, root) = workspace("mcp-stdio");
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .arg("mcp")
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let script = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "napl_state", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "napl_propose", "arguments": {"promptEventIds": [E1], "disposition": "transient"}}}),
    ];
    let mut stdin = child.stdin.take().unwrap();
    for message in &script {
        writeln!(stdin, "{message}").unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 3);
    assert_eq!(replies[0]["id"], 1);
    assert_eq!(
        replies[1]["result"]["structuredContent"]["modules"][0]["name"],
        "pricing"
    );
    assert_eq!(
        replies[2]["result"]["structuredContent"]["outcome"],
        "recorded"
    );
}

const NESTED: &str = "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n# Pricing\n\nA quote takes order lines.\n\n## Shipping\n\nShipping is free from 10000 cents. Otherwise shipping is 490 cents.\n\n### Zones\n\nZone A ships in 2 days.\n\n## Tax\n\nVAT is 2000 basis points.\n\n## Alpha\n\n### Notes\n\nAlpha note.\n\n## Beta\n\n### Notes\n\nBeta note.\n";

const RULES: &str = "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n# Rules\n\n## Caf\u{e9} Menu\n\nOne.\n\n### Notes\n\nOne note.\n\n## ?!\n\nTwo.\n\n### Notes\n\nTwo note.\n\n## \u{65e5}\u{672c}\u{8a9e}\n\nThree.\n\n## Snake_Case   Title\n\nFour.\n\n## --Dash--Run--\n\nFive.\n\n## Hollow {#}\n\nFive and a half.\n\n## Kept {#chosen}\n\nSix.\n";

const FENCED: &str = "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n# Doc\n\n## Tax\n\nVAT is 2000 basis points.\n\n:::docs\n# Elsewhere\n\n## Tax\n\nFenced words.\n:::\n\n## Returns\n\nReturns are free.\n";

const PREAMBLE_FIRST: &str = "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\nPrices are in cents. Totals never go negative.\n\n# Pricing\n\nA quote takes order lines.\n";

const ZONES: &str = "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n# Pricing\n\n## Shipping\n\nShip.\n\n### Zones\n\nZone A.\n\n## Tax\n\nVAT.\n";

const PUNCTUATED: &str = "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n# A\n\nA text.\n\n# ?!\n\nPunct text.\n";

const AFTER_FENCE: &str = "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n# Doc\n\n## Tax\n\nVAT applies.\n\n:::docs\n## Inner\n\nFenced.\n:::\n## Next\n\nNext text.\n";

const EXPLICIT_PARENT: &str = "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n# Root\n\n## Alpha {#a1}\n\nA.\n\n### Notes\n\nAlpha note.\n\n## Beta\n\nB.\n\n### Notes\n\nBeta note.\n";

const EXPLICIT_TOP: &str = "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n# Foo {#bar}\n\nFoo text.\n\n# Bar\n\nBar text.\n";

const EXPLICIT_NESTED: &str = "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n# Root\n\n## Foo {#bar}\n\nFoo text.\n\n## Bar\n\nBar text.\n";

const CASCADE: &str = "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n# Root\n\n## Alpha\n\n### Notes\n\nAlpha note.\n\n#### Details\n\nAlpha detail.\n\n## Beta\n\n### Notes\n\nBeta note.\n\n#### Details\n\nBeta detail.\n";

const NON_ASCII_TAIL: &str = "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n# Rules\n\nPrices are listed in \u{65e5}\u{672c}\u{8a9e}\n\n## Last\n\nLast text.\n";

const FENCE_AROUND_HEADING: &str = "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n# A\n\nA text.\n\n## B\n\nB text.\n\n## C\n\nC text.\n";

fn sut() -> String {
    std::env::var("NAPL_MCP_SUT").unwrap_or_else(|_| env!("CARGO_BIN_EXE_napl").to_string())
}

fn exchange(root: &Path, input: &[u8]) -> Vec<Value> {
    let mut child = Command::new(sut())
        .arg("mcp")
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "the server exits 0 at end of input"
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn served(root: &Path, tool: &str, arguments: Value) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": arguments}});
    let replies = exchange(root, format!("{line}\n").as_bytes());
    assert_eq!(replies.len(), 1);
    replies[0]["result"]["structuredContent"].clone()
}

fn served_state(root: &Path) -> Value {
    let state = served(root, "napl_state", json!({"depth": "full"}));
    assert!(state.get("refusal").is_none(), "{state}");
    state
}

fn anchors_of(state: &Value) -> Vec<String> {
    state["modules"][0]["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|section| section["anchor"].as_str().unwrap().to_string())
        .collect()
}

fn levels_of(state: &Value) -> Vec<u64> {
    state["modules"][0]["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|section| section["level"].as_u64().unwrap())
        .collect()
}

fn texts_of(state: &Value, anchor: &str) -> Vec<String> {
    let sections = state["modules"][0]["sections"].as_array().unwrap();
    let section = sections
        .iter()
        .find(|section| section["anchor"] == anchor)
        .unwrap();
    section["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|sentence| sentence["text"].as_str().unwrap().to_string())
        .collect()
}

fn drafted(root: &Path, ops: Value) -> String {
    let outcome = served(
        root,
        "napl_propose",
        json!({"promptEventIds": [E1], "disposition": "amended", "module": "pricing", "ops": ops}),
    );
    assert_eq!(outcome["outcome"], "proposed", "{outcome}");
    result_text(&proposal(root, outcome["proposalId"].as_str().unwrap()))
}

fn refused(root: &Path, ops: Value) -> Value {
    let outcome = served(
        root,
        "napl_propose",
        json!({"promptEventIds": [E1], "disposition": "amended", "module": "pricing", "ops": ops}),
    );
    assert_eq!(outcome["outcome"], "invalid", "{outcome}");
    outcome["refusal"].clone()
}

fn applied(root: &Path, ops: Value) -> Value {
    let result = drafted(root, ops);
    write(&root.join("quote/pricing.napl"), &result);
    served_state(root)
}

#[test]
fn a_section_runs_to_the_next_heading_of_equal_or_higher_level() {
    let (_dir, root) = workspace_of("mcp-extent", NESTED);
    let state = served_state(&root);
    assert_eq!(
        anchors_of(&state),
        [
            "pricing",
            "shipping",
            "zones",
            "tax",
            "alpha",
            "pricing.alpha.notes",
            "beta",
            "pricing.beta.notes"
        ]
    );
    assert_eq!(levels_of(&state), [1, 2, 3, 2, 2, 3, 2, 3]);
    let shipping_block = "## Shipping\n\nShipping is free from 10000 cents. Otherwise shipping is 490 cents.\n\n### Zones\n\nZone A ships in 2 days.\n\n";
    let removed = drafted(
        &root,
        json!([{"op": "remove-section", "section": "shipping"}]),
    );
    assert_eq!(removed, NESTED.replace(shipping_block, ""));
    let after_remove = applied(
        &root,
        json!([{"op": "remove-section", "section": "shipping"}]),
    );
    assert_eq!(
        anchors_of(&after_remove),
        [
            "pricing",
            "tax",
            "alpha",
            "pricing.alpha.notes",
            "beta",
            "pricing.beta.notes"
        ]
    );
    write(&root.join("quote/pricing.napl"), NESTED);
    let leaf = drafted(&root, json!([{"op": "remove-section", "section": "zones"}]));
    assert_eq!(
        leaf,
        NESTED.replace("### Zones\n\nZone A ships in 2 days.\n\n", "")
    );
    let tail = drafted(
        &root,
        json!([{"op": "remove-section", "section": "pricing.beta.notes"}]),
    );
    assert_eq!(
        tail,
        NESTED.replace("\n### Notes\n\nBeta note.\n", "").replace(
            "### Notes\n\nAlpha note.",
            "### Notes {#pricing.alpha.notes}\n\nAlpha note."
        )
    );
    let everything = drafted(
        &root,
        json!([{"op": "remove-section", "section": "pricing"}]),
    );
    assert_eq!(
        everything,
        "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n"
    );
    let added = drafted(
        &root,
        json!([{"op": "add-section", "after": "shipping", "title": "Returns", "level": 2, "sentences": ["Returns are free."]}]),
    );
    assert_eq!(
        added,
        NESTED.replace(
            "Zone A ships in 2 days.\n\n",
            "Zone A ships in 2 days.\n\n## Returns\n\nReturns are free.\n\n"
        )
    );
    write(&root.join("quote/pricing.napl"), &added);
    let after_add = served_state(&root);
    assert_eq!(
        anchors_of(&after_add),
        [
            "pricing",
            "shipping",
            "zones",
            "returns",
            "tax",
            "alpha",
            "pricing.alpha.notes",
            "beta",
            "pricing.beta.notes"
        ]
    );
    assert_eq!(levels_of(&after_add), [1, 2, 3, 2, 2, 2, 3, 2, 3]);
    write(&root.join("quote/pricing.napl"), NESTED);
    let own_text = drafted(
        &root,
        json!([{"op": "add-sentence", "section": "shipping", "text": "Zones are listed below."}]),
    );
    assert_eq!(
        own_text,
        NESTED.replace(
            "490 cents.\n\n### Zones",
            "490 cents.\n\nZones are listed below.\n\n### Zones"
        )
    );
}

#[test]
fn removing_a_section_refuses_ops_that_reach_into_what_it_removes() {
    let (_dir, root) = workspace_of("mcp-reach", NESTED);
    let state = served_state(&root);
    let zone = sentence_id(&state, "zones", 0);
    let remove = json!({"op": "remove-section", "section": "shipping"});
    for reaching in [
        json!({"op": "add-sentence", "section": "zones", "text": "More."}),
        json!({"op": "modify-sentence", "sentence": zone, "text": "Zone B ships in 3 days."}),
        json!({"op": "add-section", "after": "zones", "title": "Returns", "level": 2, "sentences": []}),
        json!({"op": "rename-section", "section": "zones", "title": "Regions"}),
    ] {
        let refusal = refused(&root, json!([remove, reaching]));
        assert_eq!(
            refusal["code"], "op-not-applicable",
            "{reaching}: {refusal}"
        );
    }
    let claim = json!([{"sentence": zone, "path": "quote/src/pricing.ts", "lines": "file"}]);
    let outcome = served(
        &root,
        "napl_propose",
        json!({"promptEventIds": [E1], "disposition": "amended", "module": "pricing", "ops": [remove], "attribution": claim}),
    );
    assert_eq!(
        outcome["refusal"]["code"], "reference-unresolvable",
        "{outcome}"
    );
}

#[test]
fn a_new_section_may_not_take_in_the_sections_that_follow_it() {
    let (_dir, root) = workspace_of("mcp-adopt", NESTED);
    let refusal = refused(
        &root,
        json!([{"op": "add-section", "after": "zones", "title": "Top", "level": 1, "sentences": ["Top text."]}]),
    );
    assert_eq!(refusal["code"], "op-not-applicable");
    assert_eq!(refusal["where"], "ops[0].level");
    for level in [2, 3, 4] {
        let result = drafted(
            &root,
            json!([{"op": "add-section", "after": "zones", "title": "Extra", "level": level, "sentences": ["Extra text."]}]),
        );
        assert!(result.contains(&format!(
            "Zone A ships in 2 days.\n\n{} Extra\n\nExtra text.\n\n## Tax",
            "#".repeat(level)
        )));
    }
    let appended = drafted(
        &root,
        json!([{"op": "add-section", "title": "Top", "level": 1, "sentences": ["Top text."]}]),
    );
    assert!(appended.ends_with("Beta note.\n\n# Top\n\nTop text.\n"));
}

#[test]
fn anchors_follow_the_slug_rules_of_the_architecture() {
    let (_dir, root) = workspace_of("mcp-slugs", RULES);
    let state = served_state(&root);
    assert_eq!(
        anchors_of(&state),
        [
            "rules",
            "caf-menu",
            "rules.caf-menu.notes",
            "section-4",
            "rules.section-4.notes",
            "section-6",
            "snake_case-title",
            "dash-run",
            "hollow",
            "chosen"
        ]
    );
    let refusal = refused(
        &root,
        json!([{"op": "add-section", "title": "?!", "level": 2, "sentences": ["Words."]}]),
    );
    assert_eq!(refusal["code"], "op-not-applicable");
    assert_eq!(refusal["where"], "ops[0].title");
    let pinned = drafted(
        &root,
        json!([{"op": "add-section", "title": "?!", "anchor": "punctuation", "level": 2, "sentences": ["Words."]}]),
    );
    assert!(pinned.ends_with("Six.\n\n## ?! {#punctuation}\n\nWords.\n"));
    assert_eq!(texts_of(&state, "hollow"), ["Five and a half."]);
    let renamed = drafted(
        &root,
        json!([{"op": "rename-section", "section": "section-4", "title": "Prices"}]),
    );
    assert!(renamed.contains("## Prices {#section-4}\n"));
}

#[test]
fn a_heading_inside_a_docs_fence_belongs_to_the_enclosing_section() {
    let (_dir, root) = workspace_of("mcp-fenced", FENCED);
    let state = served_state(&root);
    assert_eq!(anchors_of(&state), ["doc", "tax", "returns"]);
    assert_eq!(levels_of(&state), [1, 2, 2]);
    assert!(texts_of(&state, "tax")
        .iter()
        .any(|text| text.starts_with("Fenced words.")));
    let removed = drafted(&root, json!([{"op": "remove-section", "section": "tax"}]));
    assert_eq!(
        removed,
        FENCED.replace(
            "## Tax\n\nVAT is 2000 basis points.\n\n:::docs\n# Elsewhere\n\n## Tax\n\nFenced words.\n:::\n\n",
            ""
        )
    );
    let added = drafted(
        &root,
        json!([{"op": "add-section", "after": "tax", "title": "Rounding", "level": 2, "sentences": ["Amounts round half up."]}]),
    );
    assert_eq!(
        added,
        FENCED.replace(
            ":::\n\n## Returns",
            ":::\n\n## Rounding\n\nAmounts round half up.\n\n## Returns"
        )
    );
}

#[test]
fn the_text_before_the_first_heading_is_the_preamble_section() {
    let (_dir, root) = workspace_of("mcp-preamble", PREAMBLE_FIRST);
    let state = served_state(&root);
    assert_eq!(anchors_of(&state), ["_preamble", "pricing"]);
    assert_eq!(levels_of(&state), [0, 1]);
    assert_eq!(
        texts_of(&state, "_preamble"),
        ["Prices are in cents.", "Totals never go negative."]
    );
    let reference = state["modules"][0]["sections"][0]["sentences"][0]["ref"]
        .as_str()
        .unwrap();
    assert!(reference.starts_with("pricing#_preamble/"), "{reference}");
    let first = sentence_id(&state, "_preamble", 0);
    let added = drafted(
        &root,
        json!([{"op": "add-sentence", "section": "_preamble", "text": "Currency is the euro."}]),
    );
    assert_eq!(
        added,
        PREAMBLE_FIRST.replace(
            "never go negative.\n\n# Pricing",
            "never go negative.\n\nCurrency is the euro.\n\n# Pricing"
        )
    );
    let after = drafted(
        &root,
        json!([{"op": "add-sentence", "section": "_preamble", "after": first, "text": "Prices carry no decimals."}]),
    );
    assert!(
        after.contains("Prices are in cents. Prices carry no decimals. Totals never go negative.")
    );
    let before_first = drafted(
        &root,
        json!([{"op": "add-section", "after": "_preamble", "title": "Scope", "level": 1, "sentences": ["Quotes only."]}]),
    );
    assert!(before_first.contains("negative.\n\n# Scope\n\nQuotes only.\n\n# Pricing"));
    for op in [
        json!({"op": "rename-section", "section": "_preamble", "title": "Intro"}),
        json!({"op": "remove-section", "section": "_preamble"}),
    ] {
        let refusal = refused(&root, json!([op]));
        assert_eq!(refusal["code"], "op-not-applicable", "{op}: {refusal}");
    }
    let reserved = refused(
        &root,
        json!([{"op": "add-section", "title": "New", "anchor": "_preamble", "level": 2, "sentences": []}]),
    );
    assert_eq!(reserved["code"], "anchor-collision");
    let crlf = NESTED.replace('\n', "\r\n");
    let (_windows, windows) = workspace_of("mcp-crlf", &crlf);
    let windows_state = served_state(&windows);
    assert_eq!(anchors_of(&windows_state)[0], "pricing");
    assert!(!anchors_of(&windows_state).contains(&"_preamble".to_string()));
    let (_other, plain) = workspace_of("mcp-no-preamble", NESTED);
    assert_eq!(anchors_of(&served_state(&plain))[0], "pricing");
    let reserved_title = refused(
        &plain,
        json!([{"op": "add-section", "title": "_preamble", "level": 2, "sentences": []}]),
    );
    assert_eq!(reserved_title["code"], "anchor-collision");
}

#[test]
fn a_title_that_carries_an_anchor_is_refused_by_add_and_rename() {
    let (_dir, root) = workspace_of("mcp-title-anchor", NESTED);
    for op in [
        json!({"op": "add-section", "title": "Rates {#tax}", "level": 2, "sentences": ["Rates apply."]}),
        json!({"op": "add-section", "title": "{#tax}", "level": 2, "sentences": []}),
        json!({"op": "rename-section", "section": "tax", "title": "Value {#vat}"}),
    ] {
        let refusal = refused(&root, json!([op]));
        assert_eq!(refusal["code"], "op-not-applicable", "{op}: {refusal}");
        assert_eq!(refusal["where"], "ops[0].title");
        assert!(refusal["hint"].as_str().unwrap().contains("{#"));
    }
    assert!(!root.join(DRAFT_DIR).join("proposals").exists());
}

#[test]
fn a_request_with_an_id_and_no_method_is_an_invalid_request() {
    let (_dir, root) = workspace("mcp-no-method");
    let replies = exchange(
        &root,
        b"{\"jsonrpc\":\"2.0\",\"id\":5}\n{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{}}\n{\"jsonrpc\":\"2.0\"}\n{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"ping\"}\n",
    );
    assert_eq!(replies.len(), 3, "{replies:?}");
    assert_eq!(replies[0]["error"]["code"], -32600);
    assert_eq!(replies[0]["id"], 5);
    assert_eq!(replies[1]["error"]["code"], -32600);
    assert_eq!(replies[1]["id"], Value::Null);
    assert_eq!(replies[2]["id"], 9);
    assert_eq!(replies[2]["result"], json!({}));
    let mut session = session(&root);
    assert_eq!(
        handle_line(&mut session, r#"{"jsonrpc":"2.0","id":5}"#).unwrap()["error"]["code"],
        -32600
    );
}

#[test]
fn a_line_that_is_not_utf8_gets_a_parse_error_and_the_session_goes_on() {
    let (_dir, root) = workspace("mcp-utf8");
    let mut input: Vec<u8> = vec![0xff, 0xfe];
    input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n");
    input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n");
    let replies = exchange(&root, &input);
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert_eq!(replies[0]["error"]["code"], -32700);
    assert_eq!(replies[0]["id"], Value::Null);
    assert_eq!(replies[1]["id"], 2);
    assert_eq!(replies[1]["result"], json!({}));
    let mut session = session(&root);
    assert_eq!(
        handle_bytes(&mut session, &[0xc3, 0x28]).unwrap()["error"]["code"],
        -32700
    );
    assert!(handle_bytes(&mut session, b"  \n").is_none());
}

#[test]
fn an_added_section_lands_every_sentence_it_carries() {
    let (_dir, root) = workspace_of("mcp-sentences", NESTED);
    let sentences = [
        "Amounts round half up.",
        "Totals never go negative.",
        "Zero totals stay zero.",
    ];
    let result = drafted(
        &root,
        json!([{"op": "add-section", "title": "Rounding", "level": 2, "sentences": sentences}]),
    );
    assert!(result.ends_with(
        "Beta note.\n\n## Rounding\n\nAmounts round half up. Totals never go negative. Zero totals stay zero.\n"
    ));
    write(&root.join("quote/pricing.napl"), &result);
    let state = served_state(&root);
    assert_eq!(texts_of(&state, "rounding"), sentences);
    assert_eq!(texts_of(&state, "tax"), ["VAT is 2000 basis points."]);
    let after = drafted(
        &root,
        json!([{"op": "add-section", "after": "tax", "title": "Rules", "level": 2, "sentences": sentences}]),
    );
    let reread = outline_texts(&after);
    assert!(
        sentences
            .iter()
            .all(|sentence| reread.contains(&sentence.to_string())),
        "{after}"
    );
}

fn keeps_every_anchor(before: &[String], after: &[String]) {
    for anchor in before {
        assert!(
            after.contains(anchor),
            "{anchor:?} is gone: {before:?} became {after:?}"
        );
    }
}

#[test]
fn an_added_section_with_a_duplicate_title_pins_the_anchor_it_would_have_moved() {
    let (_dir, root) = workspace_of("mcp-pin-add", ZONES);
    let before = anchors_of(&served_state(&root));
    assert_eq!(before, ["pricing", "shipping", "zones", "tax"]);
    let added = json!([{"op": "add-section", "after": "tax", "title": "Zones", "anchor": "z2", "level": 3, "sentences": ["Zone B."]}]);
    let result = drafted(&root, added.clone());
    assert!(
        result.contains("### Zones {#zones}\n\nZone A.\n"),
        "{result}"
    );
    assert!(result.ends_with("### Zones {#z2}\n\nZone B.\n"), "{result}");
    let after = applied(&root, added);
    keeps_every_anchor(&before, &anchors_of(&after));
    assert_eq!(
        anchors_of(&after),
        ["pricing", "shipping", "zones", "tax", "z2"]
    );
    assert_eq!(texts_of(&after, "zones"), ["Zone A."]);
    assert_eq!(texts_of(&after, "z2"), ["Zone B."]);
    write(&root.join("quote/pricing.napl"), ZONES);
    let implicit = refused(
        &root,
        json!([{"op": "add-section", "after": "tax", "title": "Zones", "level": 3, "sentences": ["Zone B."]}]),
    );
    assert_eq!(implicit["code"], "anchor-collision");
}

#[test]
fn a_section_numbered_by_position_is_pinned_when_an_add_shifts_it() {
    let (_dir, root) = workspace_of("mcp-pin-section-n-add", PUNCTUATED);
    let before = anchors_of(&served_state(&root));
    assert_eq!(before, ["a", "section-2"]);
    let added = json!([{"op": "add-section", "after": "a", "title": "New", "level": 1, "sentences": ["New text."]}]);
    let result = drafted(&root, added.clone());
    assert!(
        result.ends_with("# New\n\nNew text.\n\n# ?! {#section-2}\n\nPunct text.\n"),
        "{result}"
    );
    let after = applied(&root, added);
    keeps_every_anchor(&before, &anchors_of(&after));
    assert_eq!(anchors_of(&after), ["a", "new", "section-2"]);
    assert_eq!(texts_of(&after, "section-2"), ["Punct text."]);
}

#[test]
fn a_section_numbered_by_position_is_pinned_when_a_removal_shifts_it() {
    let (_dir, root) = workspace_of("mcp-pin-section-n-remove", PUNCTUATED);
    let removal = json!([{"op": "remove-section", "section": "a"}]);
    let result = drafted(&root, removal.clone());
    assert!(
        result.ends_with("---\n# ?! {#section-2}\n\nPunct text.\n"),
        "{result}"
    );
    let after = applied(&root, removal);
    assert_eq!(anchors_of(&after), ["section-2"]);
    assert_eq!(texts_of(&after, "section-2"), ["Punct text."]);
}

#[test]
fn a_sibling_of_a_renamed_or_removed_duplicate_keeps_its_path_anchor() {
    let (_dir, root) = workspace_of("mcp-pin-sibling", NESTED);
    let before = anchors_of(&served_state(&root));
    assert!(before.contains(&"pricing.alpha.notes".to_string()));
    let rename =
        json!([{"op": "rename-section", "section": "pricing.beta.notes", "title": "Remarks"}]);
    let result = drafted(&root, rename.clone());
    assert!(
        result.contains("### Notes {#pricing.alpha.notes}\n\nAlpha note.\n"),
        "{result}"
    );
    assert!(
        result.contains("### Remarks {#pricing.beta.notes}\n\nBeta note.\n"),
        "{result}"
    );
    let after = applied(&root, rename);
    assert_eq!(anchors_of(&after), before);
    assert_eq!(texts_of(&after, "pricing.alpha.notes"), ["Alpha note."]);
    write(&root.join("quote/pricing.napl"), NESTED);
    let removal = json!([{"op": "remove-section", "section": "pricing.beta.notes"}]);
    let after_removal = applied(&root, removal);
    assert_eq!(
        anchors_of(&after_removal),
        [
            "pricing",
            "shipping",
            "zones",
            "tax",
            "alpha",
            "pricing.alpha.notes",
            "beta"
        ]
    );
    assert_eq!(
        texts_of(&after_removal, "pricing.alpha.notes"),
        ["Alpha note."]
    );
}

#[test]
fn pinning_a_parent_pins_the_descendants_whose_paths_it_would_change() {
    let (_dir, root) = workspace_of("mcp-pin-cascade", CASCADE);
    let before = anchors_of(&served_state(&root));
    assert_eq!(
        before,
        [
            "root",
            "alpha",
            "root.alpha.notes",
            "root.alpha.notes.details",
            "beta",
            "root.beta.notes",
            "root.beta.notes.details"
        ]
    );
    let rename =
        json!([{"op": "rename-section", "section": "root.beta.notes", "title": "Remarks"}]);
    let result = drafted(&root, rename.clone());
    assert!(
        result.contains("### Notes {#root.alpha.notes}\n"),
        "{result}"
    );
    assert!(
        result.contains("#### Details {#root.alpha.notes.details}\n"),
        "{result}"
    );
    assert!(
        result.contains("#### Details {#root.beta.notes.details}\n"),
        "{result}"
    );
    let after = applied(&root, rename);
    assert_eq!(anchors_of(&after), before);
    assert_eq!(
        texts_of(&after, "root.alpha.notes.details"),
        ["Alpha detail."]
    );
    assert_eq!(
        texts_of(&after, "root.beta.notes.details"),
        ["Beta detail."]
    );
}

#[test]
fn a_heading_right_after_a_closing_docs_fence_is_a_section() {
    let (_dir, root) = workspace_of("mcp-after-fence", AFTER_FENCE);
    let state = served_state(&root);
    assert_eq!(anchors_of(&state), ["doc", "tax", "next"]);
    assert_eq!(levels_of(&state), [1, 2, 2]);
    assert_eq!(texts_of(&state, "next"), ["Next text."]);
    assert!(!texts_of(&state, "tax")
        .iter()
        .any(|text| text.contains("Next text.")));
    let added = drafted(
        &root,
        json!([{"op": "add-section", "after": "tax", "title": "Mid", "level": 2, "sentences": ["Mid text."]}]),
    );
    assert_eq!(
        added,
        AFTER_FENCE.replace(":::\n## Next", ":::\n\n## Mid\n\nMid text.\n\n## Next")
    );
    let removed = drafted(&root, json!([{"op": "remove-section", "section": "tax"}]));
    assert_eq!(
        removed,
        AFTER_FENCE.replace(
            "## Tax\n\nVAT applies.\n\n:::docs\n## Inner\n\nFenced.\n:::\n",
            ""
        )
    );
}

#[test]
fn a_heading_path_runs_through_the_explicit_anchor_of_a_parent() {
    let (_dir, root) = workspace_of("mcp-explicit-parent", EXPLICIT_PARENT);
    let state = served_state(&root);
    assert_eq!(
        anchors_of(&state),
        ["root", "a1", "root.a1.notes", "beta", "root.beta.notes"]
    );
    assert_eq!(texts_of(&state, "root.a1.notes"), ["Alpha note."]);
    let renamed = applied(
        &root,
        json!([{"op": "rename-section", "section": "a1", "title": "Gamma"}]),
    );
    assert_eq!(
        anchors_of(&renamed),
        ["root", "a1", "root.a1.notes", "beta", "root.beta.notes"]
    );
}

#[test]
fn an_explicit_anchor_is_never_shared_with_a_slug_at_any_level() {
    let (_dir, nested) = workspace_of("mcp-explicit-nested", EXPLICIT_NESTED);
    let nested_anchors = anchors_of(&served_state(&nested));
    assert_eq!(nested_anchors, ["root", "bar", "root.bar"]);
    let (_other, top) = workspace_of("mcp-explicit-top", EXPLICIT_TOP);
    let state = served_state(&top);
    let top_anchors = anchors_of(&state);
    assert_eq!(top_anchors, ["bar", "section-2"]);
    assert_eq!(texts_of(&state, "bar"), ["Foo text."]);
    assert_eq!(texts_of(&state, "section-2"), ["Bar text."]);
    let unique: BTreeSet<&String> = top_anchors.iter().collect();
    assert_eq!(unique.len(), top_anchors.len());
    let (_third, taken) = workspace_of("mcp-explicit-taken", EXPLICIT_TOP);
    let refusal = refused(
        &taken,
        json!([{"op": "add-section", "title": "Baz", "anchor": "section-2", "level": 1, "sentences": []}]),
    );
    assert_eq!(refusal["code"], "anchor-collision");
}

#[test]
fn removing_the_last_section_after_text_that_ends_in_a_wide_character_leaves_the_prompt_whole() {
    let (_dir, root) = workspace_of("mcp-wide-tail", NON_ASCII_TAIL);
    let result = drafted(&root, json!([{"op": "remove-section", "section": "last"}]));
    assert_eq!(
        result,
        NON_ASCII_TAIL.replace("\n\n## Last\n\nLast text.\n", "\n")
    );
    let after = applied(&root, json!([{"op": "remove-section", "section": "last"}]));
    assert_eq!(anchors_of(&after), ["rules"]);
}

#[test]
fn ops_that_fence_in_the_heading_of_a_section_they_do_not_name_are_refused() {
    let (_dir, root) = workspace_of("mcp-fence-around-heading", FENCE_AROUND_HEADING);
    let refusal = refused(
        &root,
        json!([
            {"op": "add-sentence", "section": "a", "text": ":::docs"},
            {"op": "add-sentence", "section": "c", "text": ":::"}
        ]),
    );
    assert_eq!(refusal["code"], "op-not-applicable", "{refusal}");
    assert_eq!(refusal["where"], "ops");
    let hint = refusal["hint"].as_str().unwrap();
    assert!(hint.contains("heading of section \"b\""), "{hint}");
    assert!(!root.join(DRAFT_DIR).join("proposals").exists());
}

fn outline_texts(text: &str) -> Vec<String> {
    napl::amend::outline(text)
        .sentences
        .iter()
        .map(|sentence| sentence.text.clone())
        .collect()
}

#[test]
fn the_stateless_revision_discovers_calls_and_refuses_unknown_versions_over_stdio() {
    let (_dir, root) = workspace("mcp-stateless");
    let meta = |version: &str| json!({"io.modelcontextprotocol/protocolVersion": version, "io.modelcontextprotocol/clientCapabilities": {}});
    let script = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {"_meta": meta("2026-07-28")}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {"_meta": meta("2026-07-28")}}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"_meta": meta("2026-07-28"), "name": "napl_propose", "arguments": {"promptEventIds": [E1], "disposition": "transient"}}}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/list", "params": {"_meta": meta("1900-01-01")}}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "ping", "params": {"_meta": meta("2026-07-28")}}),
    ];
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .arg("mcp")
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for message in &script {
        writeln!(stdin, "{message}").unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        replies[0]["result"]["supportedVersions"],
        json!(PROTOCOL_VERSIONS)
    );
    assert_eq!(replies[0]["result"]["resultType"], "complete");
    assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 2);
    assert_eq!(replies[1]["result"]["cacheScope"], "private");
    assert_eq!(
        replies[2]["result"]["structuredContent"]["outcome"],
        "recorded"
    );
    assert_eq!(
        replies[2]["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "napl"
    );
    assert_eq!(replies[3]["error"]["code"], -32022);
    assert_eq!(replies[3]["error"]["data"]["requested"], "1900-01-01");
    assert_eq!(replies[4]["error"]["code"], -32601);
}
