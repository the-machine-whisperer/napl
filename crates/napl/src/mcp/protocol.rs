use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{json, Map, Value};

use super::approval::{self, Waiting};
use super::common::guard;
use super::prompts;
use super::resources::{self, ReadFailure};
use super::tools::{call_tool, tool_definitions, tool_result};
use crate::review::{probe, Probe};

pub const PROTOCOL_VERSIONS: [&str; 2] = [MODERN_VERSION, LEGACY_VERSION];

const MODERN_VERSION: &str = "2026-07-28";
const LEGACY_VERSION: &str = "2025-11-25";
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO_KEY: &str = "io.modelcontextprotocol/serverInfo";
const UNSUPPORTED_VERSION: i64 = -32022;
const RESOURCE_NOT_FOUND_LEGACY: i64 = -32002;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;
const CACHE_TTL_MILLIS: u64 = 300_000;
const WAITING_LIMIT: usize = 32;
const PROPOSE: &str = "napl_propose";

const INSTRUCTIONS: &str = "napl keeps the requirements of this workspace in .napl prompts. Before you change behaviour, call napl_state once and read the sentences of the modules you touch (depth full adds their ids); napl_context reads requirement text by reference. Before you end a turn, questions and commits included, call napl_propose once with the prompt's event ids and a disposition: amended with module and ops when the request sets or reverses lasting behaviour, no-spec-change for a question, a refactor or a fix that restores stated behaviour, else transient, deferred or abandoned with a reason. Change or remove the old sentence; never only add one. When the answer lists unclaimed or unexplained lines, follow its hint. A refusal names a code, a place and a hint, so repair the call and send it again. Before committing code whose proposal is waiting, run napl proposal share <id> and git add .napl/store. napl_check reports drift; napl_drift_bundle and then napl_drift_verdict judge whether code still matches its sentences; napl_note_decision records an answered question. No tool approves anything: a proposal waits for a person unless an auto policy a person approved covers it, and policy.needsApproval in the answer says which.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub workspace: Option<PathBuf>,
    pub protocol: Option<String>,
    pub initialized: bool,
    pub tool_calls: u64,
    elicits: bool,
    presence: Option<Probe>,
    waiting: BTreeMap<String, Waiting>,
    asked: u64,
}

impl Session {
    pub fn new(workspace: Option<PathBuf>) -> Self {
        Session {
            workspace,
            protocol: None,
            initialized: false,
            tool_calls: 0,
            elicits: false,
            presence: None,
            waiting: BTreeMap::new(),
            asked: 0,
        }
    }

    pub fn with_presence(mut self, probe: Probe) -> Self {
        self.presence = Some(probe);
        self
    }

    fn present(&self, workspace: &std::path::Path) -> Probe {
        self.presence.clone().unwrap_or_else(|| probe(workspace))
    }

    fn keep(&mut self, prefix: &str, waiting: Waiting) -> String {
        self.asked += 1;
        let key = format!("{prefix}-{}", self.asked);
        if self.waiting.len() >= WAITING_LIMIT {
            self.waiting.pop_first();
        }
        self.waiting.insert(key.clone(), waiting);
        key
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

enum Reply {
    Result(Value),
    Request(Value),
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
    let mut reply = handled(session, line)?;
    guard(session.workspace.as_deref(), &mut reply);
    Some(reply)
}

fn handled(session: &mut Session, line: &str) -> Option<Value> {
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
    let empty = Value::Object(Map::new());
    let params = object.get("params").unwrap_or(&empty);
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        if object.contains_key("result") || object.contains_key("error") {
            return answered(session, id?.as_str()?, object.get("result"));
        }
        return Some(rpc_error(
            id.unwrap_or(Value::Null),
            failure(
                -32600,
                "a request carries a method; a reply carries a result or an error",
            ),
        ));
    };
    let Some(id) = id else {
        notify(session, method, params);
        return None;
    };
    Some(match request(session, &id, method, params) {
        Ok(Reply::Result(result)) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Ok(Reply::Request(message)) => message,
        Err(failed) => rpc_error(id, failed),
    })
}

fn answered(session: &mut Session, key: &str, result: Option<&Value>) -> Option<Value> {
    let waiting = session.waiting.remove(key)?;
    let call = waiting.call.clone();
    let workspace = session.workspace.clone()?;
    let presence = session.present(&workspace);
    let answer = approval::settled(&workspace, presence, waiting, result);
    Some(json!({"jsonrpc": "2.0", "id": call, "result": tool_result(answer, false)}))
}

fn notify(session: &mut Session, method: &str, params: &Value) {
    match method {
        "notifications/initialized" => session.initialized = true,
        "notifications/cancelled" => {
            let cancelled = params.get("requestId");
            session
                .waiting
                .retain(|_, waiting| Some(&waiting.call) != cancelled);
        }
        _ => {}
    }
}

fn request(
    session: &mut Session,
    id: &Value,
    method: &str,
    params: &Value,
) -> Result<Reply, Failure> {
    if method == "initialize" {
        return Ok(Reply::Result(initialize(session, params)));
    }
    let meta = params.get("_meta");
    match meta.and_then(|meta| meta.get(VERSION_KEY)) {
        Some(declared) if declared != LEGACY_VERSION => {
            modern(session, method, params, declared).map(Reply::Result)
        }
        _ if method == "server/discover" => Err(failure(
            INVALID_PARAMS,
            format!("server/discover carries {VERSION_KEY} and {CAPABILITIES_KEY} in _meta"),
        )),
        _ => legacy(session, id, method, params),
    }
}

fn legacy(
    session: &mut Session,
    id: &Value,
    method: &str,
    params: &Value,
) -> Result<Reply, Failure> {
    match method {
        "ping" => Ok(Reply::Result(json!({}))),
        "tools/list" => Ok(Reply::Result(json!({"tools": tool_definitions()}))),
        "tools/call" => legacy_call(session, id, params),
        "resources/list" => Ok(Reply::Result(list_resources(session))),
        "resources/templates/list" => Ok(Reply::Result(resources::templates())),
        "resources/read" => {
            read_resource(session, params, RESOURCE_NOT_FOUND_LEGACY).map(Reply::Result)
        }
        "prompts/list" => Ok(Reply::Result(prompts::list())),
        "prompts/get" => get_prompt(session, params).map(Reply::Result),
        other => Err(failure(-32601, format!("method not found: {other}"))),
    }
}

fn pin_refusal(session: &Session) -> Option<String> {
    let workspace = session.workspace.as_deref()?;
    crate::requires::tool_refusal(workspace, "napl_context")
}

fn unpinned(session: &Session) -> Result<(), Failure> {
    pin_refusal(session).map_or(Ok(()), |detail| Err(failure(INTERNAL_ERROR, detail)))
}

fn list_resources(session: &Session) -> Value {
    let stored = session.workspace.as_deref();
    resources::list(stored.filter(|_| pin_refusal(session).is_none()))
}

fn read_resource(session: &Session, params: &Value, missing: i64) -> Result<Value, Failure> {
    let Some(uri) = params.get("uri").and_then(Value::as_str) else {
        return Err(failure(INVALID_PARAMS, "resources/read needs a uri"));
    };
    unpinned(session)?;
    resources::read(session.workspace.as_deref(), uri).map_err(|refused| match refused {
        ReadFailure::NotFound => Failure {
            code: missing,
            message: String::from("Resource not found"),
            data: Some(json!({"uri": uri})),
        },
        ReadFailure::Broken(detail) => failure(INTERNAL_ERROR, detail),
    })
}

fn get_prompt(session: &Session, params: &Value) -> Result<Value, Failure> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    unpinned(session)?;
    prompts::get(session.workspace.as_deref(), name)
        .ok_or_else(|| failure(INVALID_PARAMS, format!("unknown prompt: {name:?}")))
}

fn called(session: &mut Session, params: &Value) -> Result<Value, Failure> {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return Err(failure(INVALID_PARAMS, "tools/call needs a tool name"));
    };
    let empty = Value::Object(Map::new());
    let arguments = params.get("arguments").unwrap_or(&empty);
    if !arguments.is_object() {
        return Err(failure(INVALID_PARAMS, "tool arguments are an object"));
    }
    let result = call_tool(session.workspace.as_deref(), name, arguments)
        .ok_or_else(|| failure(INVALID_PARAMS, format!("unknown tool: {name}")))?;
    session.tool_calls += 1;
    Ok(result)
}

enum Called {
    Done(Value),
    Asking(approval::Waiting, Value),
}

fn considered(
    session: &mut Session,
    id: &Value,
    params: &Value,
    elicits: bool,
) -> Result<Called, Failure> {
    let result = called(session, params)?;
    let proposing = params.get("name").and_then(Value::as_str) == Some(PROPOSE);
    let (Some(workspace), true) = (session.workspace.clone(), proposing && elicits) else {
        return Ok(Called::Done(result));
    };
    let mut answer = result["structuredContent"].clone();
    let presence = session.present(&workspace);
    let Some(offer) = approval::offered(&workspace, presence, &mut answer) else {
        let changed = answer != result["structuredContent"];
        return Ok(Called::Done(if changed {
            tool_result(answer, false)
        } else {
            result
        }));
    };
    let asked = approval::request(&offer);
    let waiting = Waiting::new(id.clone(), asked_digest(params), answer, &offer);
    Ok(Called::Asking(waiting, asked))
}

fn asked_digest(params: &Value) -> String {
    json!([params.get("name"), params.get("arguments")]).to_string()
}

fn legacy_call(session: &mut Session, id: &Value, params: &Value) -> Result<Reply, Failure> {
    let elicits = session.elicits;
    match considered(session, id, params, elicits)? {
        Called::Done(result) => Ok(Reply::Result(result)),
        Called::Asking(waiting, asked) => {
            let key = session.keep("napl-elicit", waiting);
            Ok(Reply::Request(json!({
                "jsonrpc": "2.0",
                "id": key,
                "method": asked["method"],
                "params": asked["params"],
            })))
        }
    }
}

fn resumed(session: &mut Session, params: &Value, state: &Value) -> Result<Value, Failure> {
    let spent = || failure(INVALID_PARAMS, "requestState is unknown or already used");
    let key = state.as_str().ok_or_else(spent)?;
    let waiting = session.waiting.get(key).ok_or_else(spent)?;
    if waiting.asked != asked_digest(params) {
        return Err(failure(
            INVALID_PARAMS,
            "requestState belongs to a different request",
        ));
    }
    let waiting = session.waiting.remove(key).ok_or_else(spent)?;
    let workspace = session.workspace.clone().ok_or_else(spent)?;
    let response = params
        .get("inputResponses")
        .and_then(|responses| responses.get(approval::REQUEST_KEY));
    let presence = session.present(&workspace);
    Ok(tool_result(
        approval::settled(&workspace, presence, waiting, response),
        false,
    ))
}

fn modern_call(session: &mut Session, params: &Value, elicits: bool) -> Result<Value, Failure> {
    if let Some(state) = params.get("requestState") {
        return resumed(session, params, state).map(complete);
    }
    match considered(session, &Value::Null, params, elicits)? {
        Called::Done(result) => Ok(complete(result)),
        Called::Asking(waiting, asked) => {
            let key = session.keep("napl-approval", waiting);
            let mut inputs = Map::new();
            inputs.insert(approval::REQUEST_KEY.to_string(), asked);
            Ok(identified(json!({
                "resultType": "input_required",
                "inputRequests": inputs,
                "requestState": key,
            })))
        }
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
    let capabilities = params
        .pointer("/_meta")
        .and_then(|meta| meta.get(CAPABILITIES_KEY))
        .filter(|capabilities| capabilities.is_object())
        .ok_or_else(|| failure(INVALID_PARAMS, format!("_meta lacks {CAPABILITIES_KEY}")))?;
    session.protocol = Some(MODERN_VERSION.to_string());
    let result = match method {
        "server/discover" => cacheable(
            json!({
                "supportedVersions": PROTOCOL_VERSIONS,
                "capabilities": server_capabilities(),
                "instructions": INSTRUCTIONS,
            }),
            CACHE_TTL_MILLIS,
        ),
        "tools/list" => cacheable(json!({"tools": tool_definitions()}), CACHE_TTL_MILLIS),
        "tools/call" => return modern_call(session, params, approval::elicits(Some(capabilities))),
        "resources/list" => cacheable(list_resources(session), 0),
        "resources/templates/list" => cacheable(resources::templates(), CACHE_TTL_MILLIS),
        "resources/read" => cacheable(read_resource(session, params, INVALID_PARAMS)?, 0),
        "prompts/list" => cacheable(prompts::list(), CACHE_TTL_MILLIS),
        "prompts/get" => get_prompt(session, params)?,
        other => return Err(failure(-32601, format!("method not found: {other}"))),
    };
    Ok(complete(result))
}

fn cacheable(mut result: Value, ttl_millis: u64) -> Value {
    result["ttlMs"] = json!(ttl_millis);
    result["cacheScope"] = json!("private");
    result
}

fn server_info() -> Value {
    json!({"name": "napl", "title": "napl MCP server", "version": env!("CARGO_PKG_VERSION")})
}

fn server_capabilities() -> Value {
    json!({
        "tools": {"listChanged": false},
        "resources": {},
        "prompts": {"listChanged": false},
    })
}

fn identified(mut result: Value) -> Value {
    result["_meta"] = json!({ SERVER_INFO_KEY: server_info() });
    result
}

fn complete(mut result: Value) -> Value {
    result["resultType"] = json!("complete");
    identified(result)
}

fn initialize(session: &mut Session, params: &Value) -> Value {
    session.protocol = Some(LEGACY_VERSION.to_string());
    session.elicits = approval::elicits(params.get("capabilities"));
    json!({
        "protocolVersion": LEGACY_VERSION,
        "capabilities": server_capabilities(),
        "serverInfo": server_info(),
        "instructions": INSTRUCTIONS,
    })
}

fn rpc_error(id: Value, failed: Failure) -> Value {
    let mut error = json!({"code": failed.code, "message": failed.message});
    if let Some(data) = failed.data {
        error["data"] = data;
    }
    json!({"jsonrpc": "2.0", "id": id, "error": error})
}
