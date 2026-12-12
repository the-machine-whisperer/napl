use serde_json::json;
use std::env;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::net::{ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn log_path() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("NAPL_BENCH_HOOK_LOG") {
        return Some(PathBuf::from(explicit));
    }
    env::var("NAPL_BENCH_DATA_DIR")
        .ok()
        .map(|dir| PathBuf::from(dir).join("stub.log"))
}

pub fn record(path: &Path, harness: &str, event: &str, bytes: usize) -> io::Result<()> {
    let line = json!({"harness": harness, "event": event, "bytes": bytes});
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{line}")
}

pub fn run(args: &[String]) -> ExitCode {
    let mut body = Vec::new();
    let _ = io::stdin().read_to_end(&mut body);
    if let Some(path) = log_path() {
        let harness = args.first().map(String::as_str).unwrap_or("");
        let event = args.get(1).map(String::as_str).unwrap_or("");
        let _ = record(&path, harness, event, body.len());
    }
    ExitCode::SUCCESS
}

pub fn can_open_socket() -> bool {
    UdpSocket::bind("127.0.0.1:0").is_ok()
}

pub fn probe_socket() -> ExitCode {
    if can_open_socket() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

pub const CONTROL_NAME: &str = "napl-bench-control.invalid";

pub fn probe_resolve() -> ExitCode {
    let _ = (CONTROL_NAME, 80)
        .to_socket_addrs()
        .map(|found| found.count());
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hook::test_support::scratch;
    use std::fs;

    #[test]
    fn the_socket_probe_can_open_a_loopback_socket_here() {
        assert!(can_open_socket());
    }

    #[test]
    fn the_stub_appends_exactly_one_json_line_per_event() {
        let root = scratch("stub-record");
        let log = root.join("stub.log");
        record(&log, "codex", "prompt", 42).unwrap();
        record(&log, "codex", "stop", 7).unwrap();
        let text = fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["harness"], "codex");
        assert_eq!(first["bytes"], 42);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_unwritable_log_is_an_error_the_stub_swallows() {
        let root = scratch("stub-unwritable");
        assert!(record(&root.join("missing-dir").join("x.log"), "codex", "stop", 0).is_err());
        fs::remove_dir_all(&root).unwrap();
    }
}
