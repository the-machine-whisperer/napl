//! The version pin, read by every command and MCP tool, through the real binary.

mod common;
#[path = "common/repo.rs"]
mod repo;

use std::collections::BTreeMap;
use std::io::{Cursor, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{data_home, local_area, read, scratch, write, Scratch};
use napl::error::{CompilerError, OutcomeCode};
use napl::review::Probe;
use serde_json::{json, Value};

const PIN: &str = ".napl/requires.json";
const BUILD: &str = "cargo install --locked --force --git https://github.com/conciv-dev/napl napl";
const NOT_ASKING: [&str; 8] = [
    "agent",
    "check",
    "completions",
    "config",
    "doctor",
    "hook",
    "init",
    "reanchor",
];
const UNREADABLE: [(&str, &str); 2] = [
    (
        "{\"contract\":5,\"napl\":\"^0.1.0\",\"v\":2}\n",
        "\"v\" is 2",
    ),
    ("{\"v\":1,", "not JSON"),
];
const OUTSIDE: &str = "{\"contract\":5,\"napl\":\">=9.0.0\",\"v\":1}\n";
const INSIDE: &str = "{\"contract\":5,\"napl\":\"^0.1.0\",\"v\":1}\n";

fn run(ws: &Path, args: &[&str], stdin: &str) -> (i32, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .args(args)
        .current_dir(ws)
        .env("XDG_DATA_HOME", data_home())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let _ = input.write_all(stdin.as_bytes());
    drop(input);
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("napl {args:?} did not end");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
    )
}

fn napl(ws: &Path, args: &[&str]) -> (i32, Value) {
    let (code, stdout) = run(ws, args, "");
    (code, serde_json::from_str(&stdout).unwrap_or(Value::Null))
}

fn workspace(label: &str) -> (Scratch, PathBuf, String) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    assert_eq!(napl(&ws, &["init"]).0, 0);
    write(
        &ws.join("crates/a/a.napl"),
        "---\nmodule: a\ndeps: []\ntargets: [rust]\n---\n# a\n\nThe a.\n",
    );
    write(&ws.join("crates/a/src/api.rs"), "pub fn a() {}\n");
    for args in [vec!["add", "--module", "a", "--no-verify"], vec!["commit"]] {
        let (code, answer) = napl(&ws, &args);
        assert_eq!(code, 0, "{args:?}: {answer}");
    }
    let head = std::fs::read_to_string(ws.join(".napl/store/HEAD")).unwrap();
    (scratch, ws, head.trim().to_string())
}

fn files(root: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files(&path, out);
        } else {
            let bytes = std::fs::read(&path).unwrap();
            out.insert(path, bytes);
        }
    }
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    files(root, &mut out);
    out
}

fn refused(ws: &Path, args: &[&str], named: &[&str]) {
    let (code, answer) = napl(ws, args);
    assert_eq!(code, 24, "{args:?}: {answer}");
    assert_eq!(answer["outcome"], "unsupported-version", "{args:?}");
    assert_eq!(answer["install"], BUILD, "{args:?}");
    let detail = answer["detail"].as_str().unwrap();
    for part in named.iter().chain(&[PIN, BUILD]) {
        assert!(detail.contains(part), "{args:?} omits {part:?}: {detail}");
    }
}

fn tool_calls(ws: &Path, names: &[String]) -> (i32, Vec<Value>) {
    let open = json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}},
    });
    let mut input = format!("{open}\n");
    for (at, name) in names.iter().enumerate() {
        let call = json!({
            "jsonrpc": "2.0",
            "id": at + 1,
            "method": "tools/call",
            "params": {"name": name, "arguments": {}},
        });
        input.push_str(&format!("{call}\n"));
    }
    let (code, stdout) = run(ws, &["mcp"], &input);
    let replies = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .skip(1)
        .map(|reply| reply["result"].clone())
        .collect();
    (code, replies)
}

fn tools() -> Vec<String> {
    napl::mcp::tool_definitions()
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn an_unreadable_pin_is_refused_by_every_command_that_uses_the_store_and_by_every_tool() {
    for (at, (pin, found)) in UNREADABLE.into_iter().enumerate() {
        let (_dir, ws, head) = workspace(&format!("pin-unreadable-{at}"));
        write(&ws.join(PIN), pin);
        let before = snapshot(&ws);
        let records = snapshot(&local_area(&ws));

        let asking: Vec<&str> = napl::registry()
            .iter()
            .map(|spec| spec.name)
            .filter(|name| !NOT_ASKING.contains(name) && !["mcp", "postcommit"].contains(name))
            .collect();
        for name in ["status", "log", "show", "fsck", "blame", "migrate", "serve"] {
            assert!(asking.contains(&name), "{name}");
        }
        for name in asking {
            match name {
                "serve" => refused(&ws, &[name, "--port", "0"], &[found]),
                _ => refused(&ws, &[name], &[found]),
            }
        }
        for args in [
            vec!["show", head.as_str()],
            vec!["blame", "crates/a/src/api.rs"],
            vec!["migrate", "--plan"],
            vec!["gc", "--apply"],
            vec!["ci", "land"],
        ] {
            refused(&ws, &args, &[found]);
        }

        let names = tools();
        let (code, replies) = tool_calls(&ws, &names);
        assert_eq!(code, 24);
        assert_eq!(replies.len(), names.len());
        for (name, reply) in names.iter().zip(&replies) {
            assert_eq!(reply["isError"], true, "{name}: {reply}");
            let refusal = &reply["structuredContent"]["refusal"];
            assert_eq!(refusal["code"], "unsupported-version", "{name}: {reply}");
            let hint = refusal["hint"].as_str().unwrap();
            assert!(hint.contains(found) && hint.contains(BUILD), "{hint}");
        }

        let (code, report) = napl(&ws, &["doctor", "--json"]);
        assert_eq!(code, 1, "{report}");
        let check = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["id"] == "pin")
            .unwrap();
        assert_eq!(check["status"], "fail", "{check}");
        assert!(check["detail"].as_str().unwrap().contains(found), "{check}");
        assert_eq!(snapshot(&local_area(&ws)), records);

        for event in ["session-start", "prompt", "pre-tool"] {
            let input = json!({
                "session_id": "s",
                "prompt": "be kinder",
                "cwd": ws,
                "tool_name": "Bash",
                "tool_input": {"command": "git commit -m x"},
            })
            .to_string();
            let (code, out) = run(&ws, &["hook", "claude-code", event], &input);
            assert_eq!(code, 0, "{event}: {out}");
            assert!(!out.contains("deny"), "{event}: {out}");
        }
        let (code, answer) = napl(&ws, &["postcommit"]);
        assert_eq!(code, 0, "{answer}");
        assert_eq!(answer["outcome"], "version-skew");
        assert_eq!(snapshot(&ws), before);

        write(&ws.join(PIN), INSIDE);
        let (_, status) = napl(&ws, &["status"]);
        let gaps = status["captureGaps"].as_array().unwrap();
        let skews = |part: &str| {
            gaps.iter().any(|gap| {
                gap["reason"] == "version-skew" && gap["detail"].as_str().unwrap().contains(part)
            })
        };
        assert!(skews("the version pin does not read"), "{status}");
        assert!(skews(BUILD), "{status}");
    }
}

fn judging(head: &str) -> Vec<Vec<&str>> {
    vec![
        vec!["ci", "intent-diff", "--base", head],
        vec!["ci", "spec-sync", "--base", head, "--base-policy-absent"],
        vec!["ci", "drift", "--base-policy-absent"],
        vec!["ci", "land"],
        vec!["spec-sync", "--base-policy-absent"],
    ]
}

#[test]
fn outside_the_range_the_checks_refuse_before_they_judge_and_status_shows_it() {
    let (_dir, ws, head) = workspace("pin-outside");
    write(&ws.join(PIN), OUTSIDE);
    let before = snapshot(&ws);
    let records = snapshot(&local_area(&ws));
    for args in judging(&head) {
        refused(&ws, &args, &[">=9.0.0"]);
    }
    let (code, status) = napl(&ws, &["status"]);
    assert_eq!(code, 0, "{status}");
    assert_eq!(status["pin"]["state"], "mismatch");
    assert_eq!(napl(&ws, &["log"]).0, 0);
    let names = tools();
    let (code, replies) = tool_calls(&ws, &names);
    assert_eq!(code, 24);
    for (name, reply) in names.iter().zip(&replies) {
        let refusal = &reply["structuredContent"]["refusal"];
        assert_eq!(refusal["code"], "unsupported-version", "{name}: {reply}");
    }
    assert_eq!(snapshot(&ws), before);
    assert_eq!(snapshot(&local_area(&ws)), records);
}

#[test]
fn a_pin_inside_the_range_answers_as_no_pin_does() {
    let (_dir, ws, head) = workspace("pin-inside");
    let mut asked = judging(&head);
    asked.extend([
        vec!["status"],
        vec!["log"],
        vec!["fsck"],
        vec!["show", head.as_str()],
        vec!["blame", "crates/a/src/api.rs"],
    ]);
    let answers =
        || -> Vec<(i32, String)> { asked.iter().map(|args| run(&ws, args, "")).collect() };
    std::fs::remove_file(ws.join(PIN)).unwrap();
    let without = answers();
    write(&ws.join(PIN), INSIDE);
    let within = answers();
    assert_eq!(without, within);
    for (code, out) in &within {
        assert_ne!(*code, 24, "{out}");
        assert!(!out.contains("\"pin\""), "{out}");
    }
    let (code, replies) = tool_calls(&ws, &["napl_state".to_string()]);
    assert_eq!(code, 0);
    assert_eq!(replies[0]["isError"], false, "{}", replies[0]);
}

fn committed(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let root = scratch.root.join("ws");
    std::fs::create_dir_all(&root).unwrap();
    let ws = repo::workspace(&root, ".");
    (scratch, ws)
}

fn past_the_pin() -> impl Iterator<Item = (&'static str, &'static str)> {
    [(OUTSIDE, ">=9.0.0")].into_iter().chain(UNREADABLE)
}

fn adopting(ws: &Path, answer: &str) -> Result<Value, CompilerError> {
    let mut input = Cursor::new(answer.to_string());
    napl::review::adopt(ws, "owner", &mut input, &mut Vec::new())
        .map(|done| serde_json::from_slice(&done.stdout).unwrap())
}

#[test]
fn adopt_is_refused_where_it_would_write_past_the_pin_and_nowhere_else() {
    let (_dir, ws) = committed("pin-adopt");
    let prompt = ws.join(repo::PROMPT);
    write(&prompt, &read(&prompt).replace("10000 cents", "1 cent"));
    repo::commit_all(&ws, "merged by hand");

    write(&ws.join(PIN), INSIDE);
    let within = adopting(&ws, "n\n").unwrap();
    assert_eq!(within["outcome"], "declined", "{within}");
    std::fs::remove_file(ws.join(PIN)).unwrap();
    assert_eq!(adopting(&ws, "n\n").unwrap(), within);

    for (pin, found) in past_the_pin() {
        write(&ws.join(PIN), pin);
        let before = snapshot(&ws);
        let records = snapshot(&local_area(&ws));
        let refusal = adopting(&ws, "y\n").unwrap_err();
        assert_eq!(refusal.code, OutcomeCode::UnsupportedVersion);
        let detail = &refusal.detail;
        assert!(detail.contains(found) && detail.contains(BUILD), "{detail}");
        if pin == OUTSIDE {
            let (code, answer) = napl(&ws, &["adopt"]);
            assert!(matches!(code, 24 | 37), "{answer}");
        } else {
            refused(&ws, &["adopt"], &[found]);
        }
        assert_eq!(snapshot(&ws), before);
        assert_eq!(snapshot(&local_area(&ws)), records);
    }

    write(&ws.join(PIN), INSIDE);
    let adopted = adopting(&ws, "y\n").unwrap();
    assert_eq!(adopted["outcome"], "adopted", "{adopted}");
    repo::commit_all(&ws, "adopt");
    write(&ws.join(PIN), OUTSIDE);
    let before = snapshot(&ws);
    let dry = adopting(&ws, "y\n").unwrap();
    assert_eq!(dry["outcome"], "nothing-to-adopt", "{dry}");
    assert_eq!(snapshot(&ws), before);
}

fn framed(messages: &[Value]) -> String {
    let open = json!({"id": 1, "jsonrpc": "2.0", "method": "initialize", "params": {}});
    let exit = json!({"jsonrpc": "2.0", "method": "exit"});
    std::iter::once(&open)
        .chain(messages)
        .chain([&exit])
        .map(|message| {
            let body = message.to_string();
            format!("Content-Length: {}\r\n\r\n{body}", body.len())
        })
        .collect()
}

fn unframed(mut rest: &str) -> Vec<Value> {
    let mut out = Vec::new();
    while let Some((header, tail)) = rest.split_once("\r\n\r\n") {
        let length: usize = header
            .trim_start_matches("Content-Length:")
            .trim()
            .parse()
            .unwrap();
        out.push(serde_json::from_str(&tail[..length]).unwrap());
        rest = &tail[length..];
    }
    out
}

fn answer(messages: &[Value], id: u64) -> Value {
    messages
        .iter()
        .find(|message| message["id"] == json!(id))
        .unwrap_or_else(|| panic!("no answer {id}: {messages:?}"))
        .clone()
}

fn served(cwd: &Path, messages: &[Value]) -> Vec<Value> {
    let (code, out) = run(cwd, &["lsp"], &framed(messages));
    assert_eq!(code, 0, "{out}");
    unframed(&out)
}

fn served_to_a_person(messages: &[Value]) -> Vec<Value> {
    let person = Probe {
        terminal: false,
        verifiable: true,
        markers: Vec::new(),
        ancestors: Vec::new(),
        elicitation: Vec::new(),
    };
    let mut output = Vec::new();
    napl::lsp::serve_with_presence(&mut Cursor::new(framed(messages)), &mut output, person);
    unframed(&String::from_utf8(output).unwrap())
}

#[test]
fn an_approval_in_the_editor_asks_the_pin_of_the_workspace_it_names() {
    let (dir, ws) = committed("pin-lsp");
    let (_other_dir, other) = committed("pin-lsp-other");
    write(&other.join(PIN), OUTSIDE);
    let plain = dir.root.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    repo::propose(&ws, "shipping", "Gift cards ship free.");

    let uri = format!("file://{}", ws.join(repo::PROMPT).display());
    let lens = json!({"id": 2, "jsonrpc": "2.0", "method": "textDocument/codeLens", "params": {"textDocument": {"uri": uri}}});
    let offered = answer(&served(&plain, std::slice::from_ref(&lens)), 2);
    let arguments = offered["result"]
        .as_array()
        .unwrap()
        .iter()
        .find(|lens| lens["command"]["command"] == "napl.approve")
        .unwrap_or_else(|| panic!("{offered}"))["command"]["arguments"]
        .clone();
    let execute = |arguments: &Value| json!({"id": 3, "jsonrpc": "2.0", "method": "workspace/executeCommand", "params": {"command": "napl.approve", "arguments": arguments}});
    let approve = [execute(&arguments), lens];

    for (pin, found) in past_the_pin() {
        write(&ws.join(PIN), pin);
        let before = snapshot(&ws);
        let records = snapshot(&local_area(&ws));
        for messages in [served(&plain, &approve), served_to_a_person(&approve)] {
            let refusal = answer(&messages, 3);
            let said = refusal["error"]["message"].as_str().unwrap();
            assert!(said.starts_with("unsupported-version: "), "{said}");
            assert!(said.contains(found) && said.contains(BUILD), "{said}");
            assert!(answer(&messages, 2)["result"].is_array(), "{messages:?}");
        }
        assert_eq!(snapshot(&ws), before);
        assert_eq!(snapshot(&local_area(&ws)), records);
    }

    let mut stale = arguments;
    stale[0]["shown"] = json!("stale");
    for pin in [Some(INSIDE), None] {
        match pin {
            Some(pin) => write(&ws.join(PIN), pin),
            None => std::fs::remove_file(ws.join(PIN)).unwrap(),
        }
        let said = answer(&served(&other, &[execute(&stale)]), 3).to_string();
        assert!(said.contains("review-refused"), "{said}");
    }
    let landed = answer(&served_to_a_person(&approve), 3);
    assert!(landed["result"]["landed"].is_string(), "{landed}");
}
