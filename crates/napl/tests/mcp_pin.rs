//! The version pin, asked by the MCP resources and prompts, through `napl mcp` over stdio.

mod common;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{data_home, scratch, write, Scratch};
use serde_json::{json, Value};

const PIN: &str = ".napl/requires.json";
const MODERN: &str = "2026-07-28";
const MODULE: &str = "napl://module/a";
const FIXED: [&str; 3] = [
    "napl://state/digest",
    "napl://drift/latest",
    "napl://agents-block",
];
const OPEN: [Option<&str>; 3] = [
    None,
    Some("{\"contract\":5,\"napl\":\"^0.1.0\",\"v\":1}\n"),
    Some("{\"contract\":4,\"napl\":\"^0.1.0\",\"v\":1}\n"),
];
const CLOSED: [&str; 3] = [
    "{\"contract\":5,\"napl\":\">=9.0.0\",\"v\":1}\n",
    "{\"contract\":5,\"napl\":\"^0.1.0\",\"v\":2}\n",
    "{\"v\":1,",
];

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
    let output = child.wait_with_output().unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
    )
}

fn workspace() -> (Scratch, PathBuf) {
    let scratch = scratch("mcp-pin");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    assert_eq!(run(&ws, &["init"], "").0, 0);
    write(
        &ws.join("crates/a/a.napl"),
        "---\nmodule: a\ndeps: []\ntargets: [rust]\n---\n# a\n\nThe a.\n",
    );
    write(&ws.join("crates/a/src/api.rs"), "pub fn a() {}\n");
    for args in [vec!["add", "--module", "a", "--no-verify"], vec!["commit"]] {
        let (code, answer) = run(&ws, &args, "");
        assert_eq!(code, 0, "{args:?}: {answer}");
    }
    (scratch, ws)
}

fn pinned(ws: &Path, pin: Option<&str>) {
    match pin {
        Some(text) => write(&ws.join(PIN), text),
        None => std::fs::remove_file(ws.join(PIN)).unwrap_or_default(),
    }
}

fn asked() -> Vec<(&'static str, Value)> {
    let mut asked = vec![("resources/list", json!({}))];
    for uri in FIXED.iter().chain([&MODULE]) {
        asked.push(("resources/read", json!({"uri": uri})));
    }
    asked.push(("prompts/get", json!({"name": "napl-reconcile"})));
    asked.push((
        "tools/call",
        json!({"name": "napl_context", "arguments": {}}),
    ));
    asked
}

fn ungapped(line: &str) -> String {
    let parts = line.split("\\n");
    let kept: Vec<&str> = parts
        .filter(|part| !part.starts_with("capture gaps"))
        .collect();
    kept.join("\\n")
}

fn replies(ws: &Path, modern: bool) -> (i32, Vec<Value>) {
    let mut input = String::new();
    for (id, (method, mut params)) in asked().into_iter().enumerate() {
        if modern {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": MODERN,
                "io.modelcontextprotocol/clientCapabilities": {},
            });
        }
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        input.push_str(&format!("{message}\n"));
    }
    let (code, stdout) = run(ws, &["mcp"], &input);
    let replies = stdout
        .lines()
        .map(|line| serde_json::from_str(&ungapped(line)).unwrap())
        .collect();
    (code, replies)
}

fn uris(reply: &Value) -> Vec<&str> {
    reply["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|one| one["uri"].as_str().unwrap())
        .collect()
}

#[test]
fn a_pin_that_refuses_napl_context_refuses_resource_reads_and_the_prompt() {
    let (_scratch, ws) = workspace();
    for (pin, modern) in CLOSED.iter().flat_map(|pin| [(pin, false), (pin, true)]) {
        pinned(&ws, Some(pin));
        let (code, replies) = replies(&ws, modern);
        assert_eq!(code, 24, "{pin}");
        assert_eq!(replies.len(), asked().len(), "{pin}");
        let tool = replies.last().unwrap();
        let text = &tool["result"]["structuredContent"]["refusal"]["hint"];
        assert!(text.as_str().unwrap().contains(PIN), "{tool}");
        assert_eq!(uris(&replies[0]), FIXED, "{pin} modern={modern}");
        for reply in &replies[1..replies.len() - 1] {
            assert_eq!(reply["error"]["code"], -32603, "{pin}: {reply}");
            assert_eq!(&reply["error"]["message"], text, "{pin}: {reply}");
            assert!(reply.get("result").is_none(), "{pin}: {reply}");
        }
    }
}

#[test]
fn no_pin_a_pin_in_range_and_contract_4_serve_resources_and_the_prompt() {
    let (_scratch, ws) = workspace();
    for modern in [false, true] {
        pinned(&ws, None);
        let (code, unpinned) = replies(&ws, modern);
        assert_eq!(code, 0);
        assert!(uris(&unpinned[0]).contains(&MODULE), "{}", unpinned[0]);
        for reply in &unpinned {
            assert!(reply.get("error").is_none(), "{reply}");
        }
        for pin in OPEN {
            pinned(&ws, pin);
            let (code, replies) = replies(&ws, modern);
            assert_eq!(code, 0, "{pin:?}");
            assert_eq!(replies, unpinned, "{pin:?} modern={modern}");
        }
    }
}
