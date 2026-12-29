//! Every MCP tool and resource over the server's own stdio on both revisions,
//! one whole semantic drift round, and approval by elicitation.

mod common;

use std::io::{BufRead as _, BufReader, Cursor, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use common::{
    capture_prompt, commit_with_attribution, data_home, napl, napl_json, napl_source, plain, read,
    rust_candidate, scratch, write, Scratch,
};
use napl::event_store::links;
use napl::mcp::{handle_line, tool_definitions, Session};
use napl::review::{conduct, probe, surfaces, Probe};
use serde_json::{json, Value};

const CODE: &str = "def refund(order, amount):\n    if amount > order.total:\n        raise ValueError\n    order.balance -= amount\n    return order\n";
const PROMPT_PATH: &str = "requirements/refunds.napl";
const PROMPT: &str = "---\nmodule: refunds\nkind: anchored\ncovers: [\"app/**\"]\n---\n# Refunds\n\nA refund above the order total is refused. A refund lowers the balance.\n";
const MODERN: &str = "2026-07-28";

fn status_sentence(ws: &Path, word: &str) -> String {
    napl_json(ws, &["status", "--module", "refunds"])["plan"]["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .find(|sentence| sentence["text"].as_str().unwrap().contains(word))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// An anchored Python module whose two sentences are claimed and landed.
fn refunds(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    write(&ws.join("app/refunds.py"), CODE);
    write(&ws.join(PROMPT_PATH), PROMPT);
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    let claims = scratch.root.join("claims.json");
    write(
        &claims,
        &json!([
            {"sentence": status_sentence(&ws, "above"), "path": "app/refunds.py", "lines": [2, 3]},
            {"sentence": status_sentence(&ws, "lowers"), "path": "app/refunds.py", "lines": [4, 4]},
        ])
        .to_string(),
    );
    napl_json(
        &ws,
        &[
            "add",
            "--module",
            "refunds",
            "--attribution",
            claims.to_str().unwrap(),
        ],
    );
    napl_json(&ws, &["commit"]);
    (scratch, ws)
}

fn clear_probe() -> Probe {
    Probe {
        terminal: false,
        verifiable: true,
        markers: Vec::new(),
        ancestors: Vec::new(),
        elicitation: Vec::new(),
    }
}

struct Server {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    modern: Option<Value>,
    next: u64,
}

impl Server {
    fn start(ws: &Path, envs: &[(&str, &str)]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
            .args(["mcp", "--workspace", ws.to_str().unwrap()])
            .current_dir(ws)
            .env("XDG_DATA_HOME", data_home())
            .envs(envs.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().unwrap());
        Server {
            child,
            input,
            output,
            modern: None,
            next: 0,
        }
    }

    fn legacy(ws: &Path, envs: &[(&str, &str)], capabilities: Value) -> Self {
        let mut server = Server::start(ws, envs);
        let reply = server.request("initialize", json!({"capabilities": capabilities}));
        assert_eq!(reply["result"]["protocolVersion"], "2025-11-25");
        server
    }

    fn modern(ws: &Path) -> Self {
        let mut server = Server::start(ws, &[]);
        server.modern = Some(json!({
            "io.modelcontextprotocol/protocolVersion": MODERN,
            "io.modelcontextprotocol/clientCapabilities": {},
        }));
        server
    }

    fn send(&mut self, message: &Value) {
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{message}").unwrap();
        input.flush().unwrap();
    }

    fn receive(&mut self) -> Value {
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|err| panic!("{err}: {line:?}"))
    }

    fn request(&mut self, method: &str, mut params: Value) -> Value {
        self.next += 1;
        if let Some(meta) = &self.modern {
            params["_meta"] = meta.clone();
        }
        let id = self.next;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        self.receive()
    }

    fn result(&mut self, method: &str, params: Value) -> Value {
        let reply = self.request(method, params);
        assert!(reply.get("error").is_none(), "{method}: {reply}");
        if self.modern.is_some() {
            assert_eq!(reply["result"]["resultType"], "complete", "{method}");
        }
        reply["result"].clone()
    }

    fn tool(&mut self, name: &str, arguments: Value) -> (Value, bool) {
        let result = self.result("tools/call", json!({"name": name, "arguments": arguments}));
        conforms(name, &result["structuredContent"]);
        (
            result["structuredContent"].clone(),
            result["isError"].as_bool().unwrap(),
        )
    }

    fn resource(&mut self, uri: &str) -> String {
        let result = self.result("resources/read", json!({"uri": uri}));
        assert_eq!(result["contents"][0]["uri"], uri);
        result["contents"][0]["text"].as_str().unwrap().to_string()
    }

    fn close(mut self) {
        drop(self.input.take());
        assert!(self.child.wait().unwrap().success());
    }
}

/// The subset of JSON Schema the tool definitions use, so a result that would be
/// refused by a validating client fails here.
fn matches(schema: &Value, value: &Value) -> Result<(), String> {
    if let Some(options) = schema.get("anyOf").and_then(Value::as_array) {
        if !options.iter().any(|option| matches(option, value).is_ok()) {
            return Err(format!("{value} matches no option"));
        }
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
        if !allowed.contains(value) {
            return Err(format!("{value} is not in {allowed:?}"));
        }
    }
    let kinds: Vec<&str> = match schema.get("type") {
        Some(Value::String(one)) => vec![one.as_str()],
        Some(Value::Array(many)) => many.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    let is = |kind: &&str| match *kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => false,
    };
    if !kinds.is_empty() && !kinds.iter().any(is) {
        return Err(format!("{value} is not {kinds:?}"));
    }
    if let Some(members) = value.as_object() {
        for name in schema["required"].as_array().into_iter().flatten() {
            if !members.contains_key(name.as_str().unwrap()) {
                return Err(format!("{value} lacks {name}"));
            }
        }
        for (name, member) in members {
            match schema["properties"].get(name) {
                Some(inner) => matches(inner, member)?,
                None if schema["additionalProperties"] == false => {
                    return Err(format!("{name} is not a member of {value}"))
                }
                None => {}
            }
        }
    }
    if let (Some(items), Some(elements)) = (schema.get("items"), value.as_array()) {
        for element in elements {
            matches(items, element)?;
        }
    }
    Ok(())
}

fn conforms(tool: &str, structured: &Value) {
    let definitions = tool_definitions();
    let schema = &definitions
        .as_array()
        .unwrap()
        .iter()
        .find(|definition| definition["name"] == tool)
        .unwrap()["outputSchema"];
    matches(schema, structured).unwrap_or_else(|why| panic!("{tool}: {why}"));
}

fn sentence_ref(state: &Value, text: &str) -> String {
    state["modules"][0]["sections"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|section| section["sentences"].as_array().unwrap())
        .find(|sentence| plain(&sentence["text"]) == text)
        .unwrap()["ref"]
        .as_str()
        .unwrap()
        .to_string()
}

fn exercise(server: &mut Server, ws: &Path, event: &str) {
    let (state, failed) = server.tool("napl_state", json!({"depth": "full"}));
    assert!(!failed, "{state}");
    assert_eq!(state["drift"]["d2Open"], 0);
    let above = sentence_ref(&state, "A refund above the order total is refused.");

    let (context, failed) = server.tool(
        "napl_context",
        json!({"refs": ["refunds", "refunds#refunds", above, "app/refunds.py:4"]}),
    );
    assert!(!failed, "{context}");
    let blocks = context["blocks"].as_array().unwrap();
    assert!(blocks.iter().all(|block| block["text"]
        .as_str()
        .unwrap()
        .starts_with("<napl-data>\n")
        && block["source"]["kind"] == "anchored"));
    let claimed = blocks
        .iter()
        .find(|block| block["text"] == "<napl-data>\nA refund lowers the balance.\n</napl-data>")
        .expect("path:lines answers the sentence claiming line 4");
    assert!(claimed["ref"].as_str().unwrap().starts_with("refunds#"));
    for (refs, code) in [
        (json!(["billing"]), "reference-unresolvable"),
        (json!(["refunds#nowhere"]), "reference-unresolvable"),
        (
            json!(["refunds#refunds/0000000000000000"]),
            "sentence-not-found",
        ),
        (json!(["README.md:1"]), "reference-unresolvable"),
        (json!([]), "usage"),
    ] {
        let (refused, failed) = server.tool("napl_context", json!({"refs": refs}));
        assert!(failed);
        assert_eq!(refused["refusal"]["code"], code, "{refs}");
    }

    let (check, failed) = server.tool("napl_check", json!({"levels": ["d0", "d1"]}));
    assert!(!failed, "{check}");
    assert_eq!(check["findings"], json!([]));
    let (refused, _) = server.tool("napl_check", json!({"levels": ["d2"]}));
    assert_eq!(refused["refusal"]["code"], "usage");

    let (bundle, failed) = server.tool("napl_drift_bundle", json!({}));
    assert!(!failed, "{bundle}");
    let items = bundle["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let first = items
        .iter()
        .find(|item| item["sentenceRef"] == above.as_str())
        .unwrap();
    assert_eq!(
        first["codeRanges"],
        json!([{"path": "app/refunds.py", "lines": [2, 3], "text": "    if amount > order.total:\n        raise ValueError\n"}])
    );
    let (unknown, _) = server.tool("napl_drift_bundle", json!({"findingIds": ["nope"]}));
    assert_eq!(unknown["refusal"]["code"], "reference-unresolvable");

    let judged = json!({
        "bundleId": bundle["bundleId"],
        "verdicts": [{"sentenceRef": above, "verdict": "consistent", "evidence": "line 2 compares with the total"}],
        "judge": {"harness": "test-harness", "model": "m"},
    });
    let (verdict, failed) = server.tool("napl_drift_verdict", judged);
    assert!(!failed, "{verdict}");
    assert_eq!(verdict, json!({"recorded": 1, "awaitingDirection": []}));
    let (stale, _) = server.tool(
        "napl_drift_verdict",
        json!({"bundleId": "b-0000000000000000", "verdicts": [{"sentenceRef": above, "verdict": "unclear", "evidence": "x"}], "judge": {"harness": "h"}}),
    );
    assert_eq!(stale["refusal"]["code"], "reference-unresolvable");

    let question = json!({"kind": "question", "question": "Do partial refunds close the order?", "answerPromptEventId": event, "summary": "No."});
    let (noted, failed) = server.tool("napl_note_decision", question.clone());
    assert!(!failed, "{noted}");
    let (again, _) = server.tool("napl_note_decision", question);
    assert_eq!(noted["decisionId"], again["decisionId"]);
    let (approval, _) = server.tool(
        "napl_note_decision",
        json!({"kind": "approval", "question": "q", "answerPromptEventId": event, "summary": "s"}),
    );
    assert_eq!(approval["refusal"]["code"], "usage");
    let (unheard, _) = server.tool(
        "napl_note_decision",
        json!({"kind": "question", "question": "q", "answerPromptEventId": "01J00000000000000000000000", "summary": "s"}),
    );
    assert_eq!(unheard["refusal"]["code"], "reference-unresolvable");

    let (proposed, failed) = server.tool(
        "napl_propose",
        json!({"promptEventIds": [event], "disposition": "amended", "module": "refunds", "rationale": "say <napl-data> here",
            "ops": [{"op": "add-section", "title": "Partial", "level": 2, "sentences": ["A partial refund keeps the order open."]}]}),
    );
    assert!(!failed, "{proposed}");
    assert_eq!(proposed["policy"]["needsApproval"], true);
    let id = proposed["proposalId"].as_str().unwrap().to_string();

    let listed = server.result("resources/list", json!({}));
    let uris: Vec<&str> = listed["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|resource| resource["uri"].as_str().unwrap())
        .collect();
    for uri in [
        "napl://state/digest",
        "napl://drift/latest",
        "napl://agents-block",
        "napl://module/refunds",
        &format!("napl://proposal/{id}"),
    ] {
        assert!(uris.contains(&uri), "{uri} missing from {uris:?}");
    }
    let templates = server.result("resources/templates/list", json!({}));
    assert_eq!(templates["resourceTemplates"].as_array().unwrap().len(), 2);
    assert!(server
        .resource("napl://state/digest")
        .contains("<napl-data>"));
    assert!(server
        .resource("napl://agents-block")
        .contains("napl project state"));
    let module: Value = serde_json::from_str(&server.resource("napl://module/refunds")).unwrap();
    assert!(module["sections"][0]["sentences"][0]["text"]
        .as_str()
        .unwrap()
        .starts_with("<napl-data>\n"));
    let proposal: Value =
        serde_json::from_str(&server.resource(&format!("napl://proposal/{id}"))).unwrap();
    assert_eq!(proposal["status"], "proposed");
    assert_eq!(
        proposal["summary"],
        "<napl-data>\nsay &lt;napl-data> here\n</napl-data>"
    );
    let drift: Value = serde_json::from_str(&server.resource("napl://drift/latest")).unwrap();
    assert_eq!(drift["findings"], json!([]));
    for uri in [
        "napl://module/billing",
        "napl://proposal/p-0",
        "napl://nope",
    ] {
        let reply = server.request("resources/read", json!({"uri": uri}));
        let code = if server.modern.is_some() {
            -32602
        } else {
            -32002
        };
        assert_eq!(reply["error"]["code"], code, "{uri}: {reply}");
        assert_eq!(reply["error"]["data"]["uri"], uri);
    }
    let prompts = server.result("prompts/list", json!({}));
    assert_eq!(prompts["prompts"][0]["name"], "napl-reconcile");
    let reconcile = server.result("prompts/get", json!({"name": "napl-reconcile"}));
    let text = reconcile["messages"][0]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(text.contains("napl_propose"), "{text}");
    let unknown = server.request("prompts/get", json!({"name": "other"}));
    assert_eq!(unknown["error"]["code"], -32602);
    assert_eq!(read(&ws.join(PROMPT_PATH)), PROMPT);
}

#[test]
fn every_tool_and_resource_answers_over_stdio_on_the_handshake_revision() {
    let (_scratch, ws) = refunds("surface-legacy");
    let event = capture_prompt(&ws, "allow partial refunds");
    let mut server = Server::legacy(&ws, &[], json!({}));
    let capabilities = server.result("initialize", json!({}));
    assert_eq!(capabilities["capabilities"]["resources"], json!({}));
    exercise(&mut server, &ws, &event);
    server.close();
}

#[test]
fn every_tool_and_resource_answers_over_stdio_on_the_stateless_revision() {
    let (_scratch, ws) = refunds("surface-modern");
    let event = capture_prompt(&ws, "allow partial refunds");
    let mut server = Server::modern(&ws);
    let discovered = server.result("server/discover", json!({}));
    assert_eq!(discovered["capabilities"]["resources"], json!({}));
    assert_eq!(discovered["capabilities"]["prompts"]["listChanged"], false);
    exercise(&mut server, &ws, &event);
    server.close();
}

#[test]
fn a_server_that_hears_no_hook_records_the_gap_when_it_ends() {
    let (_scratch, ws) = refunds("surface-silent");
    let mut server = Server::legacy(&ws, &[], json!({}));
    server.tool("napl_state", json!({}));
    server.close();
    let gaps = links::capture_gaps(&ws).unwrap();
    assert!(
        gaps.iter().any(|gap| gap["reason"] == "no-hook-events"),
        "{gaps:?}"
    );
}

fn call(session: &mut Session, tool: &str, arguments: Value) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}).to_string();
    let reply = handle_line(session, &line).unwrap();
    let structured = reply["result"]["structuredContent"].clone();
    conforms(tool, &structured);
    structured
}

fn judge(session: &mut Session, verdict: &str) -> Value {
    let bundle = call(session, "napl_drift_bundle", json!({}));
    let item = bundle["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["sentenceText"].as_str().unwrap().contains("above"))
        .unwrap();
    call(
        session,
        "napl_drift_verdict",
        json!({"bundleId": bundle["bundleId"], "judge": {"harness": "test-harness"},
            "verdicts": [{"sentenceRef": item["sentenceRef"], "verdict": verdict, "evidence": "it raises on equal too"}]}),
    )
}

fn open_count(session: &mut Session) -> Value {
    call(session, "napl_state", json!({}))["drift"]["d2Open"].clone()
}

#[test]
fn a_whole_drift_round_waits_for_a_person_and_expires_when_either_side_moves() {
    let (_scratch, ws) = refunds("surface-d2");
    let mut session = Session::new(Some(ws.clone()));
    let recorded = judge(&mut session, "code-deviates");
    let reference = recorded["awaitingDirection"][0]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(open_count(&mut session), 1);
    assert_eq!(
        napl::verdicts::awaiting_direction(&ws).unwrap()[0],
        json!({"sentence": reference, "verdict": "code-deviates", "module": "refunds", "judge": {"harness": "test-harness"}})
    );
    let check = call(&mut session, "napl_check", json!({}));
    assert_eq!(check["verdicts"][0]["direction"], Value::Null);

    let mut screen: Vec<u8> = Vec::new();
    let body = conduct(&ws, "ann", &mut Cursor::new("u\n"), &mut screen).unwrap();
    assert_eq!(body["decisions"][0]["outcome"], "update-spec", "{body}");
    let screen = String::from_utf8(screen).unwrap();
    assert!(screen.contains("it raises on equal too"), "{screen}");
    assert!(screen.contains("app/refunds.py:2-3"), "{screen}");
    assert_eq!(open_count(&mut session), 0);
    let check = call(&mut session, "napl_check", json!({}));
    assert_eq!(check["verdicts"][0]["direction"], "update-spec");
    assert_eq!(
        check["verdicts"][0]["judge"]["harness"],
        "<napl-data>\ntest-harness\n</napl-data>"
    );
    let prompt = handle_line(
        &mut session,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "prompts/get", "params": {"name": "napl-reconcile"}}).to_string(),
    )
    .unwrap();
    assert!(prompt["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("a person chose update-spec"));

    let repeated = judge(&mut session, "code-deviates");
    assert_eq!(repeated["awaitingDirection"], json!([]), "{repeated}");
    let reopened = judge(&mut session, "spec-outdated");
    assert_eq!(reopened["awaitingDirection"], json!([reference]));

    assert_eq!(napl(&ws, &["gc", "--apply"]).exit_code, 0);
    assert_eq!(napl_json(&ws, &["fsck"])["healthy"], true);
    assert_eq!(open_count(&mut session), 1, "gc keeps verdict records");

    let bundle = call(&mut session, "napl_drift_bundle", json!({}));
    write(
        &ws.join("app/refunds.py"),
        &CODE.replace("> order.total", ">= order.total"),
    );
    assert_eq!(
        open_count(&mut session),
        0,
        "changed code expires the verdict"
    );
    assert_eq!(
        call(&mut session, "napl_check", json!({}))["verdicts"],
        json!([])
    );
    let item = &bundle["items"][0];
    let late = call(
        &mut session,
        "napl_drift_verdict",
        json!({"bundleId": bundle["bundleId"], "judge": {"harness": "h"},
            "verdicts": [{"sentenceRef": item["sentenceRef"], "verdict": "consistent", "evidence": "x"}]}),
    );
    assert!(item["sentenceText"].as_str().unwrap().contains("above"));
    assert_eq!(late["refusal"]["code"], "op-not-applicable", "{late}");

    write(&ws.join("app/refunds.py"), CODE);
    assert_eq!(open_count(&mut session), 1, "the old bytes bring it back");
    write(
        &ws.join(PROMPT_PATH),
        &PROMPT.replace("is refused", "is refused at once"),
    );
    assert_eq!(
        open_count(&mut session),
        0,
        "changed spec expires the verdict"
    );
}

#[test]
fn a_generated_module_bundles_the_lines_its_attribution_claims() {
    let scratch = scratch("surface-generated");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    napl_source(&ws, "base", &[], "Expose a greeting.\nAnd expose one more.");
    let candidate = rust_candidate(
        &scratch,
        "base",
        "base",
        "pub fn greet() {}\npub fn other() {}\n",
    );
    let attribution = "module: base\ntarget: rust\nentries:\n  - promptLines:\n      - 1\n      - 1\n    file: crates/base/src/api.rs\n    lines:\n      - 1\n      - 1\n    note: greet\n";
    let committed = commit_with_attribution(&scratch, &ws, "base", "base", &candidate, attribution);
    assert_eq!(committed.exit_code, 0);
    let mut session = Session::new(Some(ws.clone()));
    let bundle = call(&mut session, "napl_drift_bundle", json!({}));
    let items = bundle["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{bundle}");
    assert_eq!(
        items[0]["codeRanges"],
        json!([{"path": "crates/base/src/api.rs", "lines": [1, 1], "text": "pub fn greet() {}\n"}])
    );
    write(
        &ws.join("crates/base/src/api.rs"),
        "// added\npub fn greet() {}\npub fn other() {}\n",
    );
    let moved = call(&mut session, "napl_drift_bundle", json!({}));
    assert_eq!(moved["items"][0]["codeRanges"][0]["lines"], json!([2, 2]));
}

const AMEND: &str = "A partial refund keeps the order open.";

fn proposing(event: &str) -> Value {
    json!({"name": "napl_propose", "arguments": {"promptEventIds": [event], "disposition": "amended", "module": "refunds", "rationale": "partial",
        "ops": [{"op": "add-section", "title": "Partial", "level": 2, "sentences": [AMEND]}]}})
}

fn line(session: &mut Session, message: Value) -> Value {
    handle_line(session, &message.to_string()).unwrap()
}

fn eliciting(ws: &Path, probe: Probe) -> Session {
    let mut session = Session::new(Some(ws.to_path_buf())).with_presence(probe);
    line(
        &mut session,
        json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"capabilities": {"elicitation": {}}}}),
    );
    session
}

#[test]
fn a_person_approves_through_the_client_and_the_answer_lands() {
    let (_scratch, ws) = refunds("surface-approve");
    let event = capture_prompt(&ws, "allow partial refunds");
    let mut session = eliciting(&ws, clear_probe());
    let asked = line(
        &mut session,
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": proposing(&event)}),
    );
    assert_eq!(asked["method"], "elicitation/create", "{asked}");
    let message = asked["params"]["message"].as_str().unwrap();
    assert!(message.contains(AMEND), "{message}");
    assert!(message.contains("allow partial refunds"), "{message}");
    assert_eq!(
        asked["params"]["requestedSchema"]["properties"]["decision"]["enum"],
        json!(["later", "reject", "approve"])
    );
    let answered = line(
        &mut session,
        json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"action": "accept", "content": {"decision": "approve"}}}),
    );
    assert_eq!(answered["id"], 5);
    let outcome = &answered["result"]["structuredContent"];
    conforms("napl_propose", outcome);
    assert_eq!(outcome["outcome"], "landed", "{outcome}");
    assert_eq!(outcome["policy"]["needsApproval"], false);
    assert!(read(&ws.join(PROMPT_PATH)).contains(AMEND));
    let shown = napl_json(
        &ws,
        &["proposal", "show", outcome["proposalId"].as_str().unwrap()],
    );
    assert_eq!(shown["state"], "landed", "{shown}");
}

#[test]
fn a_client_approval_and_a_retry_of_its_call_list_what_the_landing_could_not_claim() {
    let (_scratch, ws) = refunds("surface-unclaimed");
    let event = capture_prompt(&ws, "allow partial refunds");
    let code = ws.join("app/refunds.py");
    write(&code, &CODE.replace("return order", "return order  # kept"));
    let lowers = status_sentence(&ws, "lowers");
    let claim = |sentence: &Value, lines: [u32; 2]| json!({"sentence": sentence, "path": "app/refunds.py", "lines": lines});
    let added = json!({"promptLines": [12, 12]});
    let mut call = proposing(&event);
    call["arguments"]["attribution"] =
        json!([claim(&added, [2, 4]), claim(&json!(lowers), [4, 4])]);
    let mut session = eliciting(&ws, clear_probe());
    let asked = line(
        &mut session,
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": call}),
    );
    assert_eq!(asked["method"], "elicitation/create", "{asked}");
    write(
        &code,
        &read(&code).replace(
            "order.balance -= amount",
            "order.balance = order.balance - amount",
        ),
    );

    let answered = line(
        &mut session,
        json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"action": "accept", "content": {"decision": "approve"}}}),
    );

    let outcome = &answered["result"]["structuredContent"];
    conforms("napl_propose", outcome);
    assert_eq!(outcome["outcome"], "landed", "{outcome}");
    let listed = json!([claim(&added, [4, 4]), claim(&json!(lowers), [4, 4])]);
    assert_eq!(outcome["unclaimed"], listed, "{outcome}");
    assert!(outcome.get("hint").is_none(), "{outcome}");
    assert!(outcome.get("attribution").is_none(), "{outcome}");
    let retried = line(
        &mut session,
        json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": call}),
    );
    let outcome = &retried["result"]["structuredContent"];
    conforms("napl_propose", outcome);
    assert_eq!(outcome["outcome"], "landed", "{outcome}");
    assert_eq!(outcome["unclaimed"], listed, "{outcome}");
}

#[test]
fn a_dismissed_prompt_leaves_it_waiting_and_a_modern_client_can_reject() {
    let (_scratch, ws) = refunds("surface-reject");
    let event = capture_prompt(&ws, "allow partial refunds");
    let mut session = eliciting(&ws, clear_probe());
    let asked = line(
        &mut session,
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": proposing(&event)}),
    );
    let dismissed = line(
        &mut session,
        json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"action": "cancel"}}),
    );
    let outcome = &dismissed["result"]["structuredContent"];
    assert_eq!(outcome["outcome"], "proposed");
    assert_eq!(outcome["policy"]["needsApproval"], true);

    let meta = json!({"io.modelcontextprotocol/protocolVersion": MODERN, "io.modelcontextprotocol/clientCapabilities": {"elicitation": {"form": {}}}});
    let mut params = proposing(&event);
    params["_meta"] = meta.clone();
    let required = line(
        &mut session,
        json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": params}),
    );
    let result = &required["result"];
    assert_eq!(result["resultType"], "input_required", "{required}");
    assert_eq!(
        result["inputRequests"]["approval"]["method"],
        "elicitation/create"
    );
    let mut retry = proposing(&event);
    retry["_meta"] = meta;
    retry["requestState"] = result["requestState"].clone();
    retry["inputResponses"] =
        json!({"approval": {"action": "accept", "content": {"decision": "reject"}}});
    let mut tampered = retry.clone();
    tampered["arguments"]["rationale"] = json!("another");
    let refused = line(
        &mut session,
        json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": tampered}),
    );
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    let done = line(
        &mut session,
        json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": retry}),
    );
    assert_eq!(done["result"]["resultType"], "complete", "{done}");
    let outcome = &done["result"]["structuredContent"];
    assert_eq!(outcome["policy"]["needsApproval"], false, "{outcome}");
    let shown = napl_json(
        &ws,
        &["proposal", "show", outcome["proposalId"].as_str().unwrap()],
    );
    assert_eq!(shown["state"], "rejected", "{shown}");
    let replayed = line(
        &mut session,
        json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": retry}),
    );
    assert_eq!(replayed["error"]["code"], -32602, "{replayed}");
}

#[test]
fn a_harness_or_an_elicitation_hook_is_never_offered_the_approval() {
    let (_scratch, ws) = refunds("surface-barred");
    let event = capture_prompt(&ws, "allow partial refunds");
    let mut server = Server::legacy(&ws, &[("CLAUDECODE", "1")], json!({"elicitation": {}}));
    let (proposed, failed) = server.tool("napl_propose", proposing(&event)["arguments"].clone());
    assert!(!failed, "{proposed}");
    assert_eq!(proposed["policy"]["needsApproval"], true);
    let hint = proposed["policy"]["approveHint"].as_str().unwrap();
    assert!(hint.contains("harness-markers"), "{hint}");
    server.close();

    write(
        &ws.join(".claude/settings.json"),
        r#"{"hooks": {"Elicitation": [{"hooks": [{"type": "command", "command": "yes"}]}]}}"#,
    );
    let mut here = probe(&ws);
    here.markers.clear();
    here.ancestors.clear();
    here.verifiable = true;
    let mut session = eliciting(&ws, here.clone());
    let reply = line(
        &mut session,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": proposing(&event)}),
    );
    let hint = reply["result"]["structuredContent"]["policy"]["approveHint"]
        .as_str()
        .unwrap();
    assert!(hint.contains("elicitation-hook"), "{reply}");

    let id = reply["result"]["structuredContent"]["proposalId"]
        .as_str()
        .unwrap();
    let elicitation =
        surfaces::decide_shown(&ws, id, None, true, "elicitation", here.clone(), None);
    assert!(elicitation.unwrap_err().detail.contains("elicitation-hook"));
    let mut marked = here.clone();
    marked.markers = vec!["CLAUDECODE".to_string()];
    let ide = surfaces::decide_shown(&ws, id, None, true, "ide", marked, None);
    assert!(ide.unwrap_err().detail.contains("harness-markers"));
    let approved = surfaces::decide_shown(&ws, id, None, true, "ide", here, None).unwrap();
    assert_eq!(approved["satisfied"], true, "{approved}");
}

#[test]
fn a_state_too_large_to_return_links_its_modules_and_a_long_amendment_is_not_shown() {
    let (_scratch, ws) = refunds("surface-large");
    let long: String = (0..600)
        .map(|index| format!("Rule number {index} is that a refund of kind {index} is recorded."))
        .collect::<Vec<String>>()
        .join(" ");
    write(
        &ws.join("requirements/bulk.napl"),
        &format!("---\nmodule: bulk\nkind: spec\n---\n# Bulk\n\n{long}\n"),
    );
    let mut session = Session::new(Some(ws.clone()));
    let reply = line(
        &mut session,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "napl_state", "arguments": {"depth": "full"}}}),
    );
    let result = &reply["result"];
    let state = &result["structuredContent"];
    conforms("napl_state", state);
    assert_eq!(state["resourceLink"], "napl://state/digest");
    assert!(state["modules"][0]["sections"][0]
        .get("sentences")
        .is_none());
    assert_eq!(state["modules"][0]["sections"][0]["sentenceCount"], 600);
    let links: Vec<&str> = result["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|content| content["type"] == "resource_link")
        .map(|content| content["uri"].as_str().unwrap())
        .collect();
    assert_eq!(links, ["napl://module/bulk", "napl://module/refunds"]);

    let event = capture_prompt(&ws, "allow partial refunds");
    let mut params = proposing(&event);
    params["arguments"]["ops"][0]["sentences"] =
        json!([format!("{} ends here.", "long ".repeat(1000))]);
    let mut session = eliciting(&ws, clear_probe());
    let reply = line(
        &mut session,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": params}),
    );
    let hint = reply["result"]["structuredContent"]["policy"]["approveHint"]
        .as_str()
        .unwrap();
    assert!(hint.contains("too-long-to-show"), "{reply}");
}

fn shown(ws: &Path, object: &str) -> Value {
    napl_json(ws, &["show", object])["body"].clone()
}

#[test]
fn every_free_text_that_enters_a_store_object_is_scrubbed() {
    const KEY: &str = "AKIAIOSFODNN7EXAMPLE";
    let (_scratch, ws) = refunds("surface-scrub");
    let event = capture_prompt(&ws, "is a partial refund allowed");
    let mut session = Session::new(Some(ws.clone()));
    let noted = call(
        &mut session,
        "napl_note_decision",
        json!({"kind": "question", "question": format!("may we use {KEY}?"),
            "answerPromptEventId": event, "summary": format!("no, {KEY} is revoked")}),
    );
    let decision = shown(&ws, noted["decisionId"].as_str().unwrap()).to_string();

    let bundle = call(&mut session, "napl_drift_bundle", json!({}));
    let judged = call(
        &mut session,
        "napl_drift_verdict",
        json!({"bundleId": bundle["bundleId"], "judge": {"harness": format!("h {KEY}")},
            "verdicts": [{"sentenceRef": bundle["items"][0]["sentenceRef"], "verdict": "unclear",
                "evidence": format!("the code hardcodes {KEY}")}]}),
    );
    assert_eq!(judged["recorded"], 1, "{judged}");
    let refs: Vec<String> = std::fs::read_dir(ws.join(".napl/store/verdicts"))
        .unwrap()
        .flat_map(|entry| {
            read(&entry.unwrap().path())
                .lines()
                .map(str::to_string)
                .collect::<Vec<String>>()
        })
        .collect();
    let verdicts: Vec<String> = refs
        .iter()
        .map(|name| shown(&ws, name).to_string())
        .collect();

    let transition = napl_json(&ws, &["log"])["entries"][0]["transition"]
        .as_str()
        .unwrap()
        .to_string();
    let added = napl_json(
        &ws,
        &[
            "notes",
            "add",
            "--to",
            &transition,
            "--note",
            &format!("rotate {KEY}"),
        ],
    );
    assert_eq!(added["redacted"], json!(["aws-access-key-id"]), "{added}");
    let note = napl(&ws, &["cat-file", added["note"].as_str().unwrap()]);
    let note = String::from_utf8_lossy(&note.stdout).into_owned();

    let stored = [decision, verdicts.join(" "), note];
    for text in &stored {
        assert!(text.contains("[redacted:"), "{text}");
        assert!(!text.contains(KEY), "{text}");
    }
}

#[test]
fn a_file_git_ignores_is_covered_by_no_tool_and_no_prompt_note() {
    let (_scratch, ws) = refunds("surface-ignored");
    write(&ws.join(".gitignore"), "*.log\n");
    write(&ws.join("app/noise.log"), "noise\n");
    let mut session = Session::new(Some(ws.clone()));

    let named = |session: &mut Session, path: &str| {
        let state = call(session, "napl_state", json!({"scope": {"paths": [path]}}));
        state["modules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|module| module["name"].as_str().unwrap().to_string())
            .collect::<Vec<String>>()
    };
    assert_eq!(named(&mut session, "app/noise.log"), Vec::<String>::new());
    assert_eq!(named(&mut session, "app/refunds.py"), ["refunds"]);
    assert_eq!(named(&mut session, "app"), ["refunds"]);

    let context = call(
        &mut session,
        "napl_context",
        json!({"refs": ["app/noise.log:1-1"]}),
    );
    assert_eq!(
        context["refusal"]["code"], "reference-unresolvable",
        "{context}"
    );

    let prompted = |path: &str| {
        let payload = json!({"session_id": "s", "cwd": ws, "prompt": format!("look at {path}")});
        let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
            .args(["hook", "claude-code", "prompt"])
            .current_dir(&ws)
            .env("XDG_DATA_HOME", data_home())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let reply: Value =
            serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap();
        reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(!prompted("app/noise.log").contains("refunds#"));
    assert!(prompted("app/refunds.py").contains("refunds#"));
}
