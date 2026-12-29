use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

pub const LEGACY: &str = "2025-11-25";
pub const MODERN: &str = "2026-07-28";

pub struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    replies: Receiver<String>,
    next: u64,
}

pub struct Called {
    pub structured: Value,
    pub is_error: bool,
    pub elapsed: Duration,
}

impl Server {
    pub fn start(mut command: Command) -> Result<Server, String> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("cannot start the MCP server: {error}"))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let (send, replies) = mpsc::channel();
        thread::spawn(move || {
            let Some(stdout) = stdout else {
                return;
            };
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Server {
            child,
            stdin,
            replies,
            next: 0,
        })
    }

    fn write(&mut self, message: &Value) -> Result<(), String> {
        let stdin = self.stdin.as_mut().ok_or("the server input is closed")?;
        writeln!(stdin, "{message}")
            .and_then(|()| stdin.flush())
            .map_err(|error| format!("cannot write to the MCP server: {error}"))
    }

    pub fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<(Value, Duration), String> {
        self.next += 1;
        let id = self.next;
        let started = Instant::now();
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        loop {
            let left = timeout
                .checked_sub(started.elapsed())
                .ok_or_else(|| format!("{method} got no reply in {}s", timeout.as_secs()))?;
            let line = self.replies.recv_timeout(left).map_err(|_| {
                format!(
                    "{method} got no reply in {}s or the server ended",
                    timeout.as_secs()
                )
            })?;
            let elapsed = started.elapsed();
            let reply: Value = serde_json::from_str(&line)
                .map_err(|error| format!("{method}: the reply is not JSON: {error}"))?;
            if reply["id"].as_u64() == Some(id) && reply.get("method").is_none() {
                return Ok((reply, elapsed));
            }
        }
    }

    pub fn initialize(&mut self, version: &str, client: &str) -> Result<(), String> {
        let (reply, _) = self.request(
            "initialize",
            json!({"protocolVersion": version, "capabilities": {}, "clientInfo": {"name": client, "version": client}}),
            Duration::from_secs(60),
        )?;
        if reply.get("result").is_none() {
            return Err(format!("initialize was refused: {reply}"));
        }
        self.write(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
    }

    pub fn call(
        &mut self,
        tool: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<Called, String> {
        let (reply, elapsed) = self.request(
            "tools/call",
            json!({"name": tool, "arguments": arguments}),
            timeout,
        )?;
        let result = reply
            .get("result")
            .ok_or_else(|| format!("{tool} answered an error: {reply}"))?;
        Ok(Called {
            structured: result["structuredContent"].clone(),
            is_error: result["isError"].as_bool().unwrap_or(false),
            elapsed,
        })
    }

    pub fn close(mut self) {
        self.stdin = None;
        let started = Instant::now();
        while matches!(self.child.try_wait(), Ok(None)) && started.elapsed().as_secs() < 30 {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
