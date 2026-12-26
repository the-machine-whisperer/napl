use std::path::PathBuf;

use serde_json::{json, Map, Value};

use super::tools::{call_tool, tool_definitions};

pub const PROTOCOL_VERSIONS: [&str; 2] = [MODERN_VERSION, LEGACY_VERSION];

const MODERN_VERSION: &str = "2026-07-28";
const LEGACY_VERSION: &str = "2025-11-25";
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO_KEY: &str = "io.modelcontextprotocol/serverInfo";
const UNSUPPORTED_VERSION: i64 = -32022;
const CACHE_TTL_MILLIS: u64 = 300_000;

const INSTRUCTIONS: &str = "napl keeps the requirements of this workspace in .napl prompts. Call napl_state to read the modules, their sections, the undispositioned prompt events and, with depth full, the sentence ids. Before ending a turn, call napl_propose once with the prompt's event ids, given in napl's note on the prompt, and a disposition. For a lasting behaviour change send disposition amended with the module and the ops that state the change; a refusal names a code, where it applies and a hint, so repair the call and send it again. No tool approves anything: a proposal waits for a person unless an auto policy a person approved covers it, and policy.needsApproval in the answer says which.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub workspace: Option<PathBuf>,
    pub protocol: Option<String>,
    pub initialized: bool,
    pub served_tool_call: bool,
}

impl Session {
    pub fn new(workspace: Option<PathBuf>) -> Self {
        Session {
            workspace,
            protocol: None,
            initialized: false,
            served_tool_call: false,
        }
    }
}

struct Failure {
    code: i64,
    message: String,
    data: Option<Value>,
}

fn failure(code: i64, message: impl Into<String>) -> Failure {
    Failure {
        code,
        message: message.into(),
        data: None,
    }
}

pub fn handle_bytes(session: &mut Session, bytes: &[u8]) -> Option<Value> {
    match std::str::from_utf8(bytes) {
        Ok(line) if line.trim().is_empty() => None,
        Ok(line) => handle_line(session, line),
        Err(err) => Some(rpc_error(
            Value::Null,
            failure(
                -32700,
                format!("parse error: the line is not valid UTF-8: {err}"),
            ),
        )),
    }
}

pub fn handle_line(session: &mut Session, line: &str) -> Option<Value> {
    let message: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(err) => {
            return Some(rpc_error(
                Value::Null,
                failure(-32700, format!("parse error: {err}")),
            ))
        }
    };
    let Some(object) = message.as_object() else {
        return Some(rpc_error(
            Value::Null,
            failure(
                -32600,
                "a message is one JSON-RPC 2.0 object; batches are not part of this revision",
            ),
        ));
    };
    let id = object.get("id").cloned();
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(rpc_error(
            id.unwrap_or(Value::Null),
            failure(-32600, "jsonrpc must be \"2.0\""),
        ));
    }
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        let reply = object.contains_key("result") || object.contains_key("error");
        return (!reply).then(|| {
            rpc_error(
                id.unwrap_or(Value::Null),
                failure(
                    -32600,
                    "a request carries a method; a reply carries a result or an error",
                ),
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
        Ok(result) => {
            session.served_tool_call |= method == "tools/call";
            json!({"jsonrpc": "2.0", "id": id, "result": result})
        }
        Err(failed) => rpc_error(id, failed),
    })
}

fn notify(session: &mut Session, method: &str) {
    if method == "notifications/initialized" {
        session.initialized = true;
    }
}

fn request(session: &mut Session, method: &str, params: &Value) -> Result<Value, Failure> {
    if method == "initialize" {
        return Ok(initialize(session));
    }
    let meta = params.get("_meta");
    match meta.and_then(|meta| meta.get(VERSION_KEY)) {
        Some(declared) if declared != LEGACY_VERSION => modern(session, method, params, declared),
        _ if method == "server/discover" => Err(failure(
            -32602,
            format!("server/discover carries {VERSION_KEY} and {CAPABILITIES_KEY} in _meta"),
        )),
        _ => legacy(session, method, params),
    }
}

fn legacy(session: &Session, method: &str, params: &Value) -> Result<Value, Failure> {
    match method {
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tool_definitions()})),
        "tools/call" => tools_call(session, params),
        other => Err(failure(-32601, format!("method not found: {other}"))),
    }
}

fn modern(
    session: &mut Session,
    method: &str,
    params: &Value,
    declared: &Value,
) -> Result<Value, Failure> {
    if declared != MODERN_VERSION {
        return Err(Failure {
            code: UNSUPPORTED_VERSION,
            message: String::from("Unsupported protocol version"),
            data: Some(json!({"supported": PROTOCOL_VERSIONS, "requested": declared})),
        });
    }
    if !params
        .pointer("/_meta")
        .and_then(|meta| meta.get(CAPABILITIES_KEY))
        .is_some_and(Value::is_object)
    {
        return Err(failure(-32602, format!("_meta lacks {CAPABILITIES_KEY}")));
    }
    session.protocol = Some(MODERN_VERSION.to_string());
    let result = match method {
        "server/discover" => cacheable(json!({
            "supportedVersions": PROTOCOL_VERSIONS,
            "capabilities": {"tools": {"listChanged": false}},
            "instructions": INSTRUCTIONS,
        })),
        "tools/list" => cacheable(json!({"tools": tool_definitions()})),
        "tools/call" => tools_call(session, params)?,
        other => return Err(failure(-32601, format!("method not found: {other}"))),
    };
    Ok(complete(result))
}

fn cacheable(mut result: Value) -> Value {
    result["ttlMs"] = json!(CACHE_TTL_MILLIS);
    result["cacheScope"] = json!("private");
    result
}

fn server_info() -> Value {
    json!({"name": "napl", "title": "napl MCP server", "version": env!("CARGO_PKG_VERSION")})
}

fn complete(mut result: Value) -> Value {
    result["resultType"] = json!("complete");
    result["_meta"] = json!({ SERVER_INFO_KEY: server_info() });
    result
}

fn initialize(session: &mut Session) -> Value {
    session.protocol = Some(LEGACY_VERSION.to_string());
    json!({
        "protocolVersion": LEGACY_VERSION,
        "capabilities": {"tools": {"listChanged": false}},
        "serverInfo": server_info(),
        "instructions": INSTRUCTIONS,
    })
}

fn tools_call(session: &Session, params: &Value) -> Result<Value, Failure> {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return Err(failure(-32602, "tools/call needs a tool name"));
    };
    let empty = Value::Object(Map::new());
    let arguments = params.get("arguments").unwrap_or(&empty);
    if !arguments.is_object() {
        return Err(failure(-32602, "tool arguments are an object"));
    }
    call_tool(session.workspace.as_deref(), name, arguments)
        .ok_or_else(|| failure(-32602, format!("unknown tool: {name}")))
}

fn rpc_error(id: Value, failed: Failure) -> Value {
    let mut error = json!({"code": failed.code, "message": failed.message});
    if let Some(data) = failed.data {
        error["data"] = data;
    }
    json!({"jsonrpc": "2.0", "id": id, "error": error})
}
