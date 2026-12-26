//! A git repository holding a napl workspace, and the programs that drive it.

#![allow(dead_code)]

use std::io::{Cursor, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use napl::review::conduct;
use serde_json::{json, Value};

use crate::common::{capture_prompt, data_home, napl, read, write};

pub const NAPL: &str = env!("CARGO_BIN_EXE_napl");

pub const PRICING: &str = "---\nmodule: pricing\nkind: spec\n---\n# Pricing\n\n## Shipping {#shipping}\n\nShipping is free from 10000 cents.\n\nParcels leave on weekdays.\n\n## Returns {#returns}\n\nReturns are accepted within 30 days.\n";

pub const PROMPT: &str = "crates/pricing/pricing.napl";

pub fn run(dir: &Path, program: &str, args: &[&str], envs: &[(&str, &str)], input: &str) -> Output {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(dir)
        .env("XDG_DATA_HOME", data_home())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.org")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.org")
        .env_remove("GITHUB_OUTPUT")
        .env_remove("GITHUB_STEP_SUMMARY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in envs {
        command.env(name, value);
    }
    let mut child = command
        .spawn()
        .unwrap_or_else(|err| panic!("{program}: {err}"));
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let output = run(dir, "git", args, &[], "");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

pub fn ci(workspace: &Path, args: &[&str], input: &str) -> (i32, Value) {
    let mut words = vec!["ci"];
    words.extend_from_slice(args);
    let output = run(workspace, NAPL, &words, &[], input);
    let printed = if output.stdout.is_empty() {
        &output.stderr
    } else {
        &output.stdout
    };
    let body = serde_json::from_slice(printed).unwrap_or_else(|err| {
        panic!(
            "napl ci {args:?} printed no JSON ({err}): {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output.status.code().unwrap(), body)
}

pub fn land(workspace: &Path, module: &str) {
    let staged = napl(workspace, &["add", "--module", module]);
    let body: Value = serde_json::from_slice(&staged.stdout).unwrap();
    assert_eq!(staged.exit_code, 0, "{body}");
    let record = body["record"].as_str().unwrap().to_string();
    let committed = napl(workspace, &["commit", "--staged", &record]);
    assert_eq!(
        committed.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&committed.stdout)
    );
}

pub fn workspace(repo: &Path, below: &str) -> PathBuf {
    let ws = repo.join(below);
    std::fs::create_dir_all(&ws).unwrap();
    git(repo, &["init", "--quiet", "-b", "main"]);
    let init = napl(&ws, &["init"]);
    assert_eq!(
        init.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&init.stdout)
    );
    write(&ws.join(PROMPT), PRICING);
    land(&ws, "pricing");
    commit_all(repo, "base");
    ws
}

pub fn commit_all(repo: &Path, message: &str) -> String {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "--quiet", "-m", message]);
    git(repo, &["rev-parse", "HEAD"])
}

pub fn spec_head(ws: &Path) -> String {
    read(&ws.join(".napl/store/HEAD")).trim().to_string()
}

pub fn propose(ws: &Path, section: &str, text: &str) -> String {
    propose_in(ws, "pricing", section, text)
}

pub fn propose_in(ws: &Path, module: &str, section: &str, text: &str) -> String {
    let mut session = napl::mcp::Session::new(Some(ws.to_path_buf()));
    let event = capture_prompt(ws, text);
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "napl_propose", "arguments": {
        "promptEventIds": [event], "disposition": "amended", "module": module, "rationale": text,
        "ops": [{"op": "add-sentence", "section": section, "text": text}],
    }}});
    let reply = napl::mcp::handle_line(&mut session, &call.to_string()).unwrap();
    reply["result"]["structuredContent"]["proposalId"]
        .as_str()
        .unwrap_or_else(|| panic!("{reply}"))
        .to_string()
}

pub fn approve(ws: &Path, section: &str, text: &str) {
    approve_in(ws, "pricing", section, text);
}

pub fn approve_in(ws: &Path, module: &str, section: &str, text: &str) {
    let id = propose_in(ws, module, section, text);
    let reviewed = conduct(ws, "me", &mut Cursor::new("y\n"), &mut Vec::new()).unwrap();
    assert_eq!(
        reviewed["decisions"][0]["proposal"],
        json!(id),
        "{reviewed}"
    );
    assert!(reviewed["decisions"][0]["landed"].is_string(), "{reviewed}");
}

pub fn pr_diff(repo: &Path, base: &str) -> String {
    let range = format!("{base}...HEAD");
    let output = run(
        repo,
        "git",
        &[
            "diff",
            "--unified=0",
            "--no-renames",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &range,
        ],
        &[],
        "",
    );
    String::from_utf8(output.stdout).unwrap()
}
