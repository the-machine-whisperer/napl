use std::io::{BufRead as _, BufReader, Cursor, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use napl::installers::harness::Harness;
use napl::review::{conduct, HARNESS_MARKERS};
use serde_json::{json, Map, Value};

use crate::{ensure, failed, Check, Stop};

const PROTOCOL: &str = "2025-06-18";
const DOCS: &str = "docs-2026-12-12";
const NOTE: &str = "this prompt is event ";
const ULID_LENGTH: usize = 26;

#[derive(Debug, Clone)]
pub struct Tools {
    pub napl: PathBuf,
    pub sync: PathBuf,
    pub repo: PathBuf,
}

struct Server {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    id: u64,
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.input.take());
        let _ = self.child.wait();
    }
}

impl Server {
    fn send(&mut self, message: &Value) -> Check {
        let input = self
            .input
            .as_mut()
            .ok_or_else(|| failed("the MCP server's input is closed"))?;
        writeln!(input, "{message}").map_err(|err| failed(format!("MCP write: {err}")))
    }

    fn request(&mut self, method: &str, params: Value) -> Check<Value> {
        self.id += 1;
        let id = self.id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let mut line = String::new();
        self.output
            .read_line(&mut line)
            .map_err(|err| failed(format!("MCP read: {err}")))?;
        let reply: Value = serde_json::from_str(&line)
            .map_err(|err| failed(format!("{method} answered no JSON ({err}): {line:?}")))?;
        ensure(
            reply["id"] == json!(id) && reply.get("error").is_none(),
            || format!("{method} answered {reply}"),
        )?;
        Ok(reply["result"].clone())
    }
}

pub fn run_command(command: &mut Command, stdin: Option<&str>) -> Check<(i32, String, String)> {
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .spawn()
        .map_err(|err| Stop::Undecided("infra", format!("{program} does not start: {err}")))?;
    if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(input.as_bytes())
            .map_err(|err| failed(format!("writing to {program}: {err}")))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|err| failed(format!("waiting for {program}: {err}")))?;
    Ok((
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

pub struct Rig<'a> {
    tools: &'a Tools,
    pub dir: PathBuf,
    pub harness: Harness,
    session: u32,
    turn: u32,
    server: Option<Server>,
    vars: Vec<(String, String)>,
}

pub fn plain(shown: &Value) -> String {
    let text = shown.as_str().unwrap_or_default();
    text.strip_prefix("<napl-data>\n")
        .and_then(|rest| rest.strip_suffix("\n</napl-data>"))
        .map_or_else(|| text.to_string(), |body| body.replace("&lt;", "<"))
}

impl<'a> Rig<'a> {
    pub fn new(tools: &'a Tools, dir: PathBuf, harness: Harness) -> Self {
        Rig {
            tools,
            dir,
            harness,
            session: 1,
            turn: 0,
            server: None,
            vars: Vec::new(),
        }
    }

    pub fn env(&mut self, name: &str, value: &str) {
        self.vars.push((name.to_string(), value.to_string()));
    }

    pub fn repo(&self) -> &Path {
        &self.tools.repo
    }

    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command.current_dir(&self.dir);
        for marker in HARNESS_MARKERS {
            command.env_remove(marker);
        }
        let napl_dir = self.tools.napl.parent().unwrap_or(Path::new("."));
        let path = std::env::var_os("PATH").unwrap_or_default();
        let joined = std::env::join_paths(
            std::iter::once(napl_dir.to_path_buf()).chain(std::env::split_paths(&path)),
        )
        .unwrap_or_default();
        command.env("PATH", joined);
        command.envs(self.vars.iter().map(|(name, value)| (name, value)));
        command
    }

    pub fn ok(&self, args: &[&str]) -> Check<Value> {
        let (code, out, err) = run_command(self.command(&self.tools.napl).args(args), None)?;
        ensure(code == 0, || {
            format!("napl {args:?} exited {code}: {out}{err}")
        })?;
        Ok(serde_json::from_str(&out).unwrap_or(Value::Null))
    }

    pub fn git(&self, args: &[&str]) -> Check<(i32, String, String)> {
        run_command(self.command("git").args(args), None)
    }

    pub fn git_ok(&self, args: &[&str]) -> Check<String> {
        let (code, out, err) = self.git(args)?;
        ensure(code == 0, || {
            format!("git {args:?} exited {code}: {out}{err}")
        })?;
        Ok(out)
    }

    pub fn commit_all(&self, message: &str) -> Check {
        self.git_ok(&["add", "-A"])?;
        self.git_ok(&["commit", "--quiet", "--allow-empty", "-m", message])?;
        Ok(())
    }

    pub fn sync(&self, args: &[&str]) -> Check<(i32, Value)> {
        let (code, out, err) = run_command(self.command(&self.tools.sync).args(args), None)?;
        let text = if out.trim().is_empty() { err } else { out };
        Ok((
            code,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        ))
    }

    pub fn write(&self, path: &str, content: &str) -> Check {
        let target = self.dir.join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|err| failed(format!("{path}: {err}")))?;
        }
        std::fs::write(&target, content).map_err(|err| failed(format!("{path}: {err}")))
    }

    pub fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.dir.join(path)).unwrap_or_default()
    }

    fn session_id(&self) -> String {
        format!("accept-session-{}", self.session)
    }

    fn installed(&self, event: &str, tool: Option<&str>) -> Check<Vec<String>> {
        let native = napl::installers::harness::hooks(self.harness)
            .iter()
            .find(|hook| hook.event == event)
            .map(|hook| hook.native)
            .ok_or_else(|| failed(format!("no harness event is called {event}")))?;
        let file = self.harness.hook_file();
        let config: Value = serde_json::from_str(&self.read(file))
            .map_err(|err| failed(format!("{file} is not JSON: {err}")))?;
        let entries = config["hooks"][native]
            .as_array()
            .ok_or_else(|| failed(format!("{file} installs no {native} hook")))?;
        let matches = |matcher: &Value| match (matcher.as_str(), tool) {
            (None, _) => true,
            (Some(matcher), Some(tool)) => matcher.split('|').any(|name| name == tool),
            (Some(_), None) => false,
        };
        let mut commands = Vec::new();
        for entry in entries.iter().filter(|entry| matches(&entry["matcher"])) {
            let nested = entry["hooks"].as_array();
            let leaves = nested.map_or_else(|| vec![entry], |list| list.iter().collect());
            for leaf in leaves {
                if let Some(command) = leaf["command"].as_str().or_else(|| leaf["bash"].as_str()) {
                    commands.push(command.to_string());
                }
            }
        }
        Ok(commands)
    }

    fn golden(&self, event: &str) -> Check<Map<String, Value>> {
        let path = self
            .tools
            .repo
            .join("fixtures/hooks")
            .join(self.harness.name())
            .join(DOCS)
            .join(format!("{event}-1.json"));
        let text = std::fs::read_to_string(&path).map_err(|err| {
            Stop::Undecided("reference-absent", format!("{}: {err}", path.display()))
        })?;
        match serde_json::from_str(&text) {
            Ok(Value::Object(payload)) => Ok(payload),
            _ => Err(failed(format!("{} is not an object", path.display()))),
        }
    }

    fn payload(&self, event: &str) -> Check<Map<String, Value>> {
        let mut payload = self.golden(event)?;
        let session = json!(self.session_id());
        let turn = json!(format!("turn-{}-{}", self.session, self.turn));
        let cwd = json!(self.dir);
        match self.harness {
            Harness::ClaudeCode => {
                payload.insert("session_id".into(), session);
                payload.insert("cwd".into(), cwd);
                payload.insert("prompt_id".into(), turn);
            }
            Harness::Codex => {
                payload.insert("session_id".into(), session);
                payload.insert("cwd".into(), cwd);
                payload.insert("turn_id".into(), turn);
            }
            Harness::Cursor => {
                payload.insert("conversation_id".into(), session.clone());
                if payload.contains_key("session_id") {
                    payload.insert("session_id".into(), session);
                }
                payload.insert("generation_id".into(), turn);
                payload.insert("workspace_roots".into(), json!([self.dir]));
                if payload.contains_key("cwd") {
                    payload.insert("cwd".into(), cwd);
                }
            }
            Harness::Copilot => {
                payload.insert("sessionId".into(), session);
                payload.insert("cwd".into(), cwd);
            }
        }
        Ok(payload)
    }

    fn fire(
        &self,
        event: &str,
        tool: Option<&str>,
        payload: &Map<String, Value>,
    ) -> Check<Option<Value>> {
        let body = Value::Object(payload.clone()).to_string();
        let mut answer = None;
        for command in self.installed(event, tool)? {
            let (code, out, err) =
                run_command(self.command("sh").args(["-c", &command]), Some(&body))?;
            ensure(code == 0, || format!("`{command}` exited {code}: {err}"))?;
            if !out.trim().is_empty() {
                answer = Some(serde_json::from_str(&out).map_err(|err| {
                    failed(format!("`{command}` printed no JSON ({err}): {out}"))
                })?);
            }
        }
        Ok(answer)
    }

    fn injected(answer: &Value) -> Option<String> {
        [
            &answer["hookSpecificOutput"]["additionalContext"],
            &answer["additionalContext"],
            &answer["additional_context"],
        ]
        .into_iter()
        .find_map(Value::as_str)
        .map(str::to_string)
    }

    pub fn session_start(&mut self, source: &str) -> Check<String> {
        let mut payload = self.payload("session-start")?;
        if payload.contains_key("source") {
            payload.insert("source".into(), json!(source));
        }
        let answer = self.fire("session-start", None, &payload)?;
        answer
            .as_ref()
            .and_then(Self::injected)
            .ok_or_else(|| failed("session-start injected no digest"))
    }

    pub fn session_end(&mut self) -> Check {
        let payload = self.payload("session-end")?;
        self.fire("session-end", None, &payload)?;
        self.server = None;
        Ok(())
    }

    pub fn prompt(&mut self, text: &str) -> Check<String> {
        self.turn += 1;
        let mut payload = self.payload("prompt")?;
        payload.insert("prompt".into(), json!(text));
        let answer = self.fire("prompt", None, &payload)?;
        if let Some(context) = answer.as_ref().and_then(Self::injected) {
            return context
                .split_once(NOTE)
                .and_then(|(_, rest)| rest.get(..ULID_LENGTH))
                .map(str::to_string)
                .ok_or_else(|| failed(format!("the prompt note names no event: {context}")));
        }
        let (state, _) = self.tool("napl_state", json!({}))?;
        state["undispositioned"]
            .as_array()
            .and_then(|open| {
                open.iter()
                    .rev()
                    .find(|event| plain(&event["preview"]) == text)
            })
            .and_then(|event| event["promptEventId"].as_str())
            .map(str::to_string)
            .ok_or_else(|| {
                failed(format!(
                    "no injection and no open event for {text:?}: {state}"
                ))
            })
    }

    pub fn edited(&mut self, path: &str, content: &str) -> Check {
        self.write(path, content)?;
        let absolute = self.dir.join(path);
        let mut payload = self.payload("post-tool")?;
        let tool = match self.harness {
            Harness::ClaudeCode => {
                payload.insert("tool_name".into(), json!("Write"));
                payload.insert(
                    "tool_input".into(),
                    json!({"file_path": absolute, "content": content}),
                );
                "Write"
            }
            Harness::Codex => {
                payload.insert("tool_name".into(), json!("apply_patch"));
                let patch = format!("*** Begin Patch\n*** Update File: {path}\n*** End Patch");
                payload.insert("tool_input".into(), json!({"command": patch}));
                "apply_patch"
            }
            Harness::Cursor => {
                payload.insert("tool_name".into(), json!("Write"));
                payload.insert("tool_input".into(), json!({"file_path": absolute}));
                "Write"
            }
            Harness::Copilot => {
                payload.insert("toolName".into(), json!("edit"));
                payload.insert("toolArgs".into(), json!({"path": absolute}));
                "edit"
            }
        };
        self.fire("post-tool", Some(tool), &payload)?;
        Ok(())
    }

    pub fn stop(&mut self, continued: bool) -> Check<Option<String>> {
        let mut payload = self.payload("stop")?;
        match self.harness {
            Harness::Cursor => {
                payload.insert("loop_count".into(), json!(u32::from(continued)));
                payload.insert("status".into(), json!("completed"));
            }
            _ => {
                payload.insert("stop_hook_active".into(), json!(continued));
            }
        }
        let answer = self.fire("stop", None, &payload)?;
        Ok(answer.and_then(|answer| {
            answer["reason"]
                .as_str()
                .or_else(|| answer["followup_message"].as_str())
                .map(str::to_string)
        }))
    }

    fn configured_server(&self) -> Check<(String, Vec<String>)> {
        let file = self.harness.mcp_file();
        let text = self.read(file);
        if self.harness == Harness::Codex {
            let section = text
                .split("[mcp_servers.napl]")
                .nth(1)
                .ok_or_else(|| failed(format!("{file} configures no napl server")))?;
            let value = |key: &str| {
                section
                    .lines()
                    .find_map(|line| line.strip_prefix(&format!("{key} = ")))
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            };
            let command = value("command").and_then(|v| v.as_str().map(str::to_string));
            let args = value("args").and_then(|v| serde_json::from_value::<Vec<String>>(v).ok());
            return command
                .zip(args)
                .ok_or_else(|| failed(format!("{file} names no command and args")));
        }
        let config: Value = serde_json::from_str(&text)
            .map_err(|err| failed(format!("{file} is not JSON: {err}")))?;
        let server = &config["mcpServers"]["napl"];
        let command = server["command"].as_str().map(str::to_string);
        let args = serde_json::from_value::<Vec<String>>(server["args"].clone()).ok();
        command
            .zip(args)
            .ok_or_else(|| failed(format!("{file} names no command and args")))
    }

    fn server(&mut self) -> Check<&mut Server> {
        if self.server.is_none() {
            let (program, args) = self.configured_server()?;
            let program = if program == "napl" {
                self.tools.napl.clone()
            } else {
                PathBuf::from(program)
            };
            let mut child = self
                .command(program)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|err| failed(format!("the MCP server does not start: {err}")))?;
            let input = child.stdin.take();
            let output = child
                .stdout
                .take()
                .ok_or_else(|| failed("the MCP server has no output"))?;
            let mut server = Server {
                child,
                input,
                output: BufReader::new(output),
                id: 0,
            };
            server.request(
                "initialize",
                json!({"protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": {"name": "accept", "version": "0"}}),
            )?;
            server.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
            self.server = Some(server);
        }
        self.server.as_mut().ok_or_else(|| failed("no MCP server"))
    }

    pub fn tool(&mut self, name: &str, arguments: Value) -> Check<(Value, bool)> {
        let result = self
            .server()?
            .request("tools/call", json!({"name": name, "arguments": arguments}))?;
        Ok((
            result["structuredContent"].clone(),
            result["isError"] == json!(true),
        ))
    }

    pub fn state(&mut self) -> Check<Value> {
        let (state, refused) = self.tool("napl_state", json!({"depth": "full"}))?;
        ensure(!refused, || format!("napl_state refused: {state}"))?;
        Ok(state)
    }

    pub fn principal(&self) -> String {
        napl::principal::principal(&self.dir).id
    }

    pub fn approve(&self) -> Check<Value> {
        let who = self.principal();
        let mut screen = Vec::new();
        conduct(
            &self.dir,
            &who,
            &mut Cursor::new("y\n".repeat(64)),
            &mut screen,
        )
        .map_err(|err| failed(format!("review failed: {}", err.detail)))
    }
}
