use std::path::PathBuf;

use serde_json::{json, Map, Value};

use super::tools::{call_tool, tool_definitions};

pub const PROTOCOL_VERSIONS: [&str; 1] = ["2025-11-25"];

const INSTRUCTIONS: &str = "napl keeps the requirements of this workspace in .napl prompts. Call napl_state to read the modules, their sections and, with depth full, the sentence ids. Before ending a turn, call napl_propose once with the prompt's event ids and a disposition. For a lasting behaviour change send disposition amended with the module and the ops that state the change; a refusal names a code, where it applies and a hint, so repair the call and send it again. Nothing you send is approved or landed by these tools.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub workspace: Option<PathBuf>,
    pub protocol: Option<String>,
    pub initialized: bool,
}

impl Session {
    pub fn new(workspace: Option<PathBuf>) -> Self {
        Session {
            workspace,
            protocol: None,
            initialized: false,
        }
    }
}

type Failure = (i64, String);

pub fn handle_bytes(session: &mut Session, bytes: &[u8]) -> Option<Value> {
    match std::str::from_utf8(bytes) {
        Ok(line) if line.trim().is_empty() => None,
        Ok(line) => handle_line(session, line),
        Err(err) => Some(rpc_error(
            Value::Null,
            -32700,
            format!("parse error: the line is not valid UTF-8: {err}"),
        )),
    }
}

pub fn handle_line(session: &mut Session, line: &str) -> Option<Value> {
    let message: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(err) => return Some(rpc_error(Value::Null, -32700, format!("parse error: {err}"))),
    };
    let Some(object) = message.as_object() else {
        return Some(rpc_error(
            Value::Null,
            -32600,
            String::from("a message is one JSON-RPC 2.0 object; batches are not part of this revision"),
        ));
    };
    let id = object.get("id").cloned();
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(rpc_error(
            id.unwrap_or(Value::Null),
            -32600,
            String::from("jsonrpc must be \"2.0\""),
        ));
    }
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        let reply = object.contains_key("result") || object.contains_key("error");
        return (!reply).then(|| {
            rpc_error(
                id.unwrap_or(Value::Null),
                -32600,
                String::from("a request carries a method; a reply carries a result or an error"),
            )
        });
    };
    let Some(id) = id else {
        notify(session, method);
        return None;
    };
    let empty = Value::Object(Map::new());
    let params = object.get("params").unwrap_or(&empty);
    Some(match request(session, method, params) {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, text)) => rpc_error(id, code, text),
    })
}

fn notify(session: &mut Session, method: &str) {
    if method == "notifications/initialized" {
        session.initialized = true;
    }
}

fn request(session: &mut Session, method: &str, params: &Value) -> Result<Value, Failure> {
    match method {
        "initialize" => Ok(initialize(session, params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tool_definitions()})),
        "tools/call" => tools_call(session, params),
        other => Err((-32601, format!("method not found: {other}"))),
    }
}

fn initialize(session: &mut Session, params: &Value) -> Value {
    let requested = params.get("protocolVersion").and_then(Value::as_str);
    let chosen = requested
        .filter(|version| PROTOCOL_VERSIONS.contains(version))
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    session.protocol = Some(chosen.to_string());
    json!({
        "protocolVersion": chosen,
        "capabilities": {"tools": {"listChanged": false}},
        "serverInfo": {"name": "napl", "title": "napl prototype MCP server", "version": env!("CARGO_PKG_VERSION")},
        "instructions": INSTRUCTIONS,
    })
}

fn tools_call(session: &Session, params: &Value) -> Result<Value, Failure> {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return Err((-32602, String::from("tools/call needs a tool name")));
    };
    let empty = Value::Object(Map::new());
    let arguments = params.get("arguments").unwrap_or(&empty);
    if !arguments.is_object() {
        return Err((-32602, String::from("tool arguments are an object")));
    }
    call_tool(session.workspace.as_deref(), name, arguments).ok_or_else(|| (-32602, format!("unknown tool: {name}")))
}

fn rpc_error(id: Value, code: i64, message: String) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}
