#![cfg(feature = "proto")]

use serde_json::Value;
use std::io::Write;
use std::process::{Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_napl-redact");

fn run(args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(BIN)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the napl-redact binary starts");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(stdin.as_bytes())
        .expect("stdin accepts the payload");
    child.wait_with_output().expect("the binary finishes")
}

fn lines(output: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).expect("each output line is JSON"))
        .collect()
}

const REQUESTS: &str = concat!(
    "{\"id\": 0, \"text\": \"plain prose with nothing in it\"}\n",
    "{\"id\": 1, \"text\": \"mail bob.smith@site.org or call (415) 555-0132\"}\n",
    "\n",
    "{\"id\": 2, \"text\": \"tab\\tquote \\\" backslash \\\\ caf\\u00e9 and bob.smith@site.org\"}\n",
);

#[test]
fn rules_answers_every_request_once_with_byte_offsets() {
    let output = run(&["rules"], REQUESTS);
    assert_eq!(output.status.code(), Some(0));
    let answers = lines(&output);
    assert_eq!(answers.len(), 3);
    assert_eq!(answers[0]["hits"].as_array().map(Vec::len), Some(0));
    assert_eq!(answers[1]["id"], 1);
    assert_eq!(answers[1]["hits"][0]["tier"], "pii");
    assert_eq!(answers[1]["hits"][0]["rule"], "email");
    assert_eq!(answers[1]["hits"][0]["start"], 5);
    assert_eq!(answers[1]["hits"][0]["end"], 23);
    assert_eq!(answers[2]["hits"][0]["start"], 34);
}

#[test]
fn the_server_rescan_answers_exactly_as_the_client_scan_does() {
    let client = run(&["rules"], REQUESTS);
    let server = run(&["rules", "--server"], REQUESTS);
    assert_eq!(client.status.code(), Some(0));
    assert_eq!(client.stdout, server.stdout);
}

#[test]
fn malformed_input_exits_2_and_names_the_line() {
    for args in [vec!["rules"], vec!["rules", "--server"]] {
        let output = run(&args, "{\"id\": 0, \"text\": \"ok\"}\nnot json\n");
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains("input line 2"));
    }
}

#[test]
fn parity_counts_items_and_reports_no_difference() {
    let output = run(&["parity"], REQUESTS);
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("parity items=3 differing=0 rules_version=1"),
        "{stdout}"
    );
}

#[test]
fn parity_over_nothing_is_cannot_decide_and_a_line_without_text_is_a_usage_error() {
    assert_eq!(run(&["parity"], "").status.code(), Some(3));
    assert_eq!(run(&["parity"], "{\"id\": 1}\n").status.code(), Some(2));
}

#[test]
fn version_and_unknown_commands() {
    let version = run(&["version"], "");
    assert_eq!(String::from_utf8_lossy(&version.stdout).trim(), "1");
    assert_eq!(run(&["frobnicate"], "").status.code(), Some(2));
    assert_eq!(run(&[], "").status.code(), Some(2));
}
