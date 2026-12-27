mod common;

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use common::{data_home, scratch};
use napl::review::{
    darwin_facts, parse_arguments, refusal, unsupported_system, walk_ancestors, Ancestor, Chain,
    Facts, Probe,
};
use serde_json::{json, Value};

fn refusal_of_an_approval(ws: &Path, envs: &[(&str, &str)]) -> String {
    let uri = format!("file://{}", ws.join("greeting.napl").display());
    let messages = [
        json!({"id": 1, "jsonrpc": "2.0", "method": "initialize", "params": {"capabilities": {}}}),
        json!({"id": 2, "jsonrpc": "2.0", "method": "workspace/executeCommand", "params": {"command": "napl.approve",
            "arguments": [{"uri": uri, "proposal": "p-0000000000000000", "shown": "0"}]}}),
        json!({"jsonrpc": "2.0", "method": "exit"}),
    ];
    let mut server = Command::new(env!("CARGO_BIN_EXE_napl"))
        .arg("lsp")
        .current_dir(ws)
        .env_clear()
        .env("XDG_DATA_HOME", data_home())
        .envs(envs.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    for message in messages {
        let body = message.to_string();
        write!(input, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    }
    drop(input);
    let output = String::from_utf8(server.wait_with_output().unwrap().stdout).unwrap();
    output
        .split("Content-Length:")
        .filter_map(|frame| frame.split_once("\r\n\r\n"))
        .map(|(_, body)| serde_json::from_str::<Value>(body).unwrap())
        .find(|reply| reply["id"] == 2)
        .and_then(|reply| reply["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| panic!("no refusal of a proposal that does not exist: {output}"))
}

#[test]
fn the_server_reads_its_own_facts_and_refuses_a_marked_environment() {
    let dir = scratch("presence-server");
    let ws = dir.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();

    let marked = refusal_of_an_approval(&ws, &[("CLAUDECODE", "1")]);
    assert!(
        marked.starts_with("review-refused (harness-markers)"),
        "{marked}"
    );

    let clean = refusal_of_an_approval(&ws, &[]);
    assert!(
        !clean.starts_with("review-refused")
            || clean.starts_with("review-refused (harness-ancestor)"),
        "a clean process passes the presence checks, unless an agent runs these tests: {clean}"
    );
}

fn procargs(count: i32, strings: &[&str]) -> Vec<u8> {
    let mut raw = count.to_ne_bytes().to_vec();
    raw.extend_from_slice(b"/usr/local/bin/napl\0\0\0\0");
    for string in strings {
        raw.extend_from_slice(string.as_bytes());
        raw.push(0);
    }
    raw
}

fn whole(found: &[&str]) -> Chain {
    Chain {
        found: found.iter().map(|entry| (*entry).to_string()).collect(),
        complete: true,
    }
}

fn reason(facts: Facts) -> Option<&'static str> {
    refusal(&Probe {
        terminal: true,
        verifiable: facts.verifiable,
        markers: facts.markers,
        ancestors: facts.ancestors,
        elicitation: Vec::new(),
    })
    .map(|(reason, _)| reason)
}

#[test]
fn a_macos_argument_buffer_gives_the_words_and_the_markers_and_a_broken_one_is_unverifiable() {
    let raw = procargs(
        2,
        &[
            "napl",
            "review",
            "_=/opt/claude",
            "CLAUDECODE=1",
            "CODEX_SANDBOX=",
            "",
            "executable_file=1",
        ],
    );
    assert_eq!(parse_arguments(&raw).unwrap().words, ["napl", "review"]);
    assert_eq!(darwin_facts(Some(&raw), whole(&[])).markers, ["CLAUDECODE"]);
    assert_eq!(
        parse_arguments(&procargs(1, &["napl", "_=/opt/claude"]))
            .unwrap()
            .words,
        ["napl"]
    );
    let empty_first_word = procargs(1, &["", "CLAUDECODE=1"]);
    assert_eq!(
        reason(darwin_facts(Some(&empty_first_word), whole(&[]))),
        Some("harness-markers")
    );
    assert_eq!(
        reason(darwin_facts(
            Some(&procargs(1, &["napl", "HOME=/h"])),
            whole(&[])
        )),
        None
    );

    let mut cut = procargs(1, &["napl", "CLAUDECODE=1"]);
    cut.pop();
    let mut no_path = 1i32.to_ne_bytes().to_vec();
    no_path.extend_from_slice(b"\0napl\0");
    for broken in [
        Vec::new(),
        vec![1, 0, 0],
        procargs(-1, &["napl"]),
        procargs(2, &["napl"]),
        cut,
        no_path,
    ] {
        assert_eq!(parse_arguments(&broken), None, "{broken:?}");
        assert_eq!(
            reason(darwin_facts(Some(&broken), whole(&[]))),
            Some("presence-unverifiable")
        );
    }
    assert_eq!(
        reason(darwin_facts(None, whole(&[]))),
        Some("presence-unverifiable")
    );
}

fn process(parent: u32, name: &str, words: &[&str]) -> Ancestor {
    Ancestor {
        parent,
        name: name.to_string(),
        superuser: false,
        executable: Some(format!("/opt/{name}")),
        words: Some(words.iter().map(|word| (*word).to_string()).collect()),
    }
}

fn withheld(parent: u32, superuser: bool, executable: &str) -> Ancestor {
    Ancestor {
        parent,
        name: executable.rsplit('/').next().unwrap().to_string(),
        superuser,
        executable: Some(executable.to_string()),
        words: None,
    }
}

fn judged(table: &[(u32, Ancestor)]) -> Option<&'static str> {
    let chain = walk_ancestors(100, |pid| {
        table
            .iter()
            .find(|(id, _)| *id == pid)
            .map(|(_, process)| process.clone())
    });
    reason(darwin_facts(Some(&procargs(1, &["napl"])), chain))
}

#[test]
fn an_ancestor_that_cannot_be_read_on_macos_never_passes_as_no_harness() {
    let terminal = |middle: Ancestor| {
        [
            (100, process(90, "napl", &["napl"])),
            (90, process(80, "zsh", &["-zsh"])),
            (80, middle),
            (70, process(1, "Terminal", &["Terminal"])),
        ]
    };
    assert_eq!(
        judged(&terminal(withheld(70, true, "/usr/bin/login"))),
        None
    );
    for unread in [
        withheld(70, false, "/usr/bin/login"),
        withheld(70, true, "/usr/bin/python3"),
        withheld(70, true, "/opt/homebrew/bin/login"),
        withheld(80, true, "/usr/bin/login"),
        process(60, "bash", &["bash"]),
    ] {
        assert_eq!(
            judged(&terminal(unread.clone())),
            Some("presence-unverifiable"),
            "{unread:?}"
        );
    }
    assert_eq!(judged(&[]), Some("presence-unverifiable"));
    let endless = |pid: u32| Some(process(pid + 1, "bash", &["bash"]));
    assert!(!walk_ancestors(100, endless).complete);

    for harness in [
        process(70, "claude", &[]),
        process(70, "2.1.0", &["claude"]),
        process(70, "node", &["node", "/usr/local/bin/codex"]),
    ] {
        assert_eq!(judged(&terminal(harness)), Some("harness-ancestor"));
    }
    let past_the_unread = [
        (100, process(90, "napl", &["napl"])),
        (90, withheld(80, false, "/bin/zsh")),
        (80, process(1, "gemini", &["gemini"])),
    ];
    assert_eq!(judged(&past_the_unread), Some("harness-ancestor"));
}

#[test]
fn a_system_that_is_neither_linux_nor_macos_says_so() {
    for system in ["windows", "freebsd"] {
        let detail = unsupported_system(system).unwrap();
        assert!(
            detail.contains("only on Linux and macOS") && detail.contains(system),
            "{detail}"
        );
    }
    assert_eq!(unsupported_system("linux"), None);
    assert_eq!(unsupported_system("macos"), None);
}
