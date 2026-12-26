//! Who `napl serve` answers, and what it never says: the Host and Origin
//! allowlist over raw sockets, and a workspace with local records planted in it
//! read over every route.

mod common;

use std::io::{BufRead, BufReader, Read, Write as _};
use std::net::{Ipv4Addr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use common::{data_home, injected_event_id, scratch, write, Scratch};
use napl::review::conduct;
use serde_json::{json, Value};

const PROMPT: &str = "---\nmodule: refunds\nkind: anchored\ncovers: [\"app/**\"]\n---\n# Refunds\n\nA refund lowers the balance.\n";
const CODE: &str = "def refund(order, amount):\n    order.balance -= amount\n    return order\n";

const PROMPT_CANARY: &str = "CANARYPROMPT allow partial refunds";
const SESSION_CANARY: &str = "CANARYSESSION";
const TRANSCRIPT_CANARY: &str = "/home/nobody/CANARYTRANSCRIPT.jsonl";
const DRAFT_CANARY: &str = "CANARYDRAFT reason";
const DRAFT_SENTENCE: &str = "CANARYSENTENCE orders stay open.";
const REJECTED_CANARY: &str = "CANARYREJECTED reason";

struct Server {
    child: Child,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(ws: &Path) -> Server {
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .args(["serve", "--port", "0", "--workspace"])
        .arg(ws)
        .env("XDG_DATA_HOME", data_home())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let announcement: Value = serde_json::from_str(&line).unwrap();
    Server {
        child,
        port: announcement["port"].as_u64().unwrap() as u16,
    }
}

/// One request written by hand, so the Host and Origin are exactly what the
/// test says. The event stream never closes, so only its status line is read.
fn ask(server: &Server, route: &str, headers: &[&str]) -> (u16, String) {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut request = format!("GET {route} HTTP/1.1\r\nConnection: close\r\n");
    for header in headers {
        request.push_str(header);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    let mut reader = BufReader::new(stream);
    let mut status = String::new();
    reader.read_line(&mut status).unwrap();
    let code = status.split_whitespace().nth(1).unwrap().parse().unwrap();
    let mut rest = String::new();
    if !(route == "/events" && code == 200) {
        let _ = reader.read_to_string(&mut rest);
    }
    (code, rest)
}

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
    String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
}

fn prompted(ws: &Path) -> String {
    let payload = json!({
        "session_id": SESSION_CANARY,
        "prompt_id": "turn-1",
        "cwd": ws,
        "prompt": PROMPT_CANARY,
        "transcript_path": TRANSCRIPT_CANARY,
    });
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

fn propose(ws: &Path, event: &str, title: &str, rationale: &str, sentence: &str) -> String {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "napl_propose", "arguments": {
        "promptEventIds": [event],
        "disposition": "amended",
        "module": "refunds",
        "rationale": rationale,
        "ops": [{"op": "add-section", "title": title, "level": 2, "sentences": [sentence]}],
    }}});
    let reply: Value = serde_json::from_str(&pipe(
        ws,
        &["mcp", "--workspace", ws.to_str().unwrap()],
        &format!("{call}\n"),
    ))
    .unwrap();
    reply["result"]["structuredContent"]["proposalId"]
        .as_str()
        .unwrap_or_else(|| panic!("no proposal: {reply}"))
        .to_string()
}

fn workspace(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    write(&ws.join("app/refunds.py"), CODE);
    write(&ws.join("requirements/refunds.napl"), PROMPT);
    pipe(&ws, &["add", "--module", "refunds"], "");
    pipe(&ws, &["commit"], "");
    (scratch, ws)
}

#[test]
fn a_foreign_host_or_origin_is_refused_on_every_route() {
    let (_scratch, ws) = workspace("serve-allowlist");
    let server = start(&ws);
    let own = format!("Host: 127.0.0.1:{}", server.port);
    let named = format!("Host: localhost:{}", server.port);
    for route in ["/q?expr=.head", "/events", "/openapi.json", "/nope"] {
        for headers in [
            vec!["Host: evil.test".to_string()],
            vec![format!("Host: evil.test:{}", server.port)],
            vec![format!("Host: 127.0.0.1:{}", server.port.wrapping_add(1))],
            vec![own.clone(), "Origin: http://evil.test".to_string()],
            vec![own.clone(), "Origin: null".to_string()],
        ] {
            let lines: Vec<&str> = headers.iter().map(String::as_str).collect();
            let (status, body) = ask(&server, route, &lines);
            assert_eq!(status, 403, "{route} {headers:?} {body}");
        }
        let (status, _) = ask(&server, route, &[&named, "Origin: http://localhost:3000"]);
        assert_ne!(status, 403, "{route} admits a loopback page");
    }
    let (status, _) = ask(&server, "/q?expr=.head", &[&own]);
    assert_eq!(status, 200);
}

#[test]
fn an_import_or_include_over_http_is_a_refusal_and_the_server_keeps_answering() {
    let (_scratch, ws) = workspace("serve-modules");
    write(&ws.join("secret.json"), "\"CANARYFILE\"\n");
    let server = start(&ws);
    let own = format!("Host: 127.0.0.1:{}", server.port);
    for expr in [
        "import%20%22secret%22%20as%20%24data%3B%20%24data",
        "include%20%22secret%22%3B%20.",
    ] {
        let (status, body) = ask(&server, &format!("/q?expr={expr}"), &[&own]);
        assert_eq!(status, 400, "{expr}: {body}");
        assert!(body.contains("import and include"), "{expr}: {body}");
        assert!(!body.contains("CANARYFILE"), "{expr}: {body}");
    }
    let (status, _) = ask(&server, "/q?expr=.head", &[&own]);
    assert_eq!(status, 200);
}

#[test]
fn no_route_serves_prompt_text_a_transcript_path_or_an_unshared_draft() {
    let (_scratch, ws) = workspace("serve-local-only");
    let event = prompted(&ws);
    let rejected = propose(
        &ws,
        &event,
        "Rejected",
        REJECTED_CANARY,
        "Rejected stays out.",
    );
    conduct(
        &ws,
        "tester",
        &mut std::io::Cursor::new("n\n"),
        &mut Vec::new(),
    )
    .unwrap();
    let landed = propose(
        &ws,
        &event,
        "Limits",
        "a published reason",
        "The limit is fifty.",
    );
    conduct(
        &ws,
        "tester",
        &mut std::io::Cursor::new("y\n"),
        &mut Vec::new(),
    )
    .unwrap();
    let draft = propose(&ws, &event, "Open", DRAFT_CANARY, DRAFT_SENTENCE);

    let local = pipe(&ws, &["q", ".state"], "");
    assert!(
        local.contains(DRAFT_CANARY) && local.contains(&draft),
        "{local}"
    );
    assert!(local.contains(&rejected), "{local}");

    let server = start(&ws);
    let own = format!("Host: 127.0.0.1:{}", server.port);
    let mut served = String::new();
    for route in [
        "/q?expr=.",
        "/q?expr=.&workingTree=true",
        "/q?expr=.&output=markdown",
        "/q?expr=.state&raw=true",
        "/openapi.json",
    ] {
        let (status, body) = ask(&server, route, &[&own]);
        assert_eq!(status, 200, "{route} {body}");
        served.push_str(&body);
    }
    for local_only in [
        "CANARYPROMPT",
        "CANARYSESSION",
        "CANARYTRANSCRIPT",
        "CANARYDRAFT",
        "CANARYSENTENCE",
        "CANARYREJECTED",
        draft.as_str(),
        rejected.as_str(),
    ] {
        assert!(!served.contains(local_only), "{local_only} is served");
    }
    for published in ["a published reason", landed.as_str(), "promptRefs"] {
        assert!(served.contains(published), "{published} is missing");
    }
}
