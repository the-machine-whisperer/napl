//! `napl agent` forwards to the usage proxy by process replacement.
//!
//! Every case here runs the real binary as a child process: exec replaces the
//! process, so an in-process driver could not observe it. The binary is copied
//! into a scratch directory first, which makes the sibling of the running
//! executable a location the test owns.
//!
//! The verb exists only in a build with the `agent` cargo feature, so the whole
//! file compiles to nothing without it.

#![cfg(feature = "agent")]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::{scratch, write, Scratch};

const BIN: &str = env!("CARGO_BIN_EXE_napl");

/// Copy the `napl` binary into a fresh directory and return that directory.
fn staged_binary(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let home = scratch.root.join("bin");
    std::fs::create_dir_all(&home).expect("bin directory is creatable");
    let copied = home.join("napl");
    std::fs::copy(BIN, &copied).expect("the napl binary is copyable");
    make_executable(&copied);
    (scratch, home)
}

/// Write an executable shell script.
fn stub(path: &Path, body: &str) {
    write(path, body);
    make_executable(path);
}

fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let mut permissions = std::fs::metadata(path)
        .expect("the file exists")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).expect("the file is chmod-able");
}

/// A stub that prints every argument it saw on its own line and exits 7.
const PRINTS_ARGV_AND_EXITS_7: &str =
    "#!/bin/sh\nfor arg in \"$@\"; do printf '%s\\n' \"$arg\"; done\nexit 7\n";

fn marker(name: &str) -> String {
    format!("#!/bin/sh\nprintf '{name}\\n'\nexit 0\n")
}

/// Run the staged `napl` with an explicit PATH and working directory. A sibling
/// test forking while the copy is still open for writing makes the kernel answer
/// busy for a moment, so that one answer is retried.
fn run(home: &Path, path_env: &Path, cwd: &Path, args: &[&str]) -> Output {
    let attempt = || {
        Command::new(home.join("napl"))
            .args(args)
            .current_dir(cwd)
            .env("PATH", path_env)
            .output()
    };
    (0..50)
        .find_map(|_| match attempt() {
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(std::time::Duration::from_millis(20));
                None
            }
            settled => Some(settled),
        })
        .expect("the staged napl binary stops being busy")
        .expect("the staged napl binary runs")
}

/// An empty directory usable as a PATH that resolves nothing.
fn empty_path(scratch: &Scratch) -> PathBuf {
    let dir = scratch.root.join("empty-path");
    std::fs::create_dir_all(&dir).expect("empty path directory is creatable");
    dir
}

#[test]
fn agent_execs_the_proxy_binary_with_the_agent_subcommand_prepended_and_arguments_verbatim() {
    let (scratch, home) = staged_binary("agent-verbatim");
    stub(&home.join("napl-usage-proxy"), PRINTS_ARGV_AND_EXITS_7);
    let path = empty_path(&scratch);

    let output = run(&home, &path, &scratch.root, &["agent", "--", "somecmd", "--flag"]);

    let seen: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.to_string())
        .collect();
    assert_eq!(
        seen,
        vec!["agent", "--", "somecmd", "--flag"],
        "child saw the agent subcommand followed by the arguments verbatim"
    );
    assert_eq!(output.status.code(), Some(7), "the proxy owns the exit code");
}

#[test]
fn a_sibling_binary_of_the_running_executable_wins_over_path() {
    let (scratch, home) = staged_binary("agent-sibling-wins");
    stub(&home.join("napl-usage-proxy"), &marker("sibling"));
    let path = scratch.root.join("path");
    std::fs::create_dir_all(&path).expect("path directory is creatable");
    stub(&path.join("napl-usage-proxy"), &marker("path"));

    let output = run(&home, &path, &scratch.root, &["agent", "--stop"]);

    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "sibling",
        "the sibling of the running executable executed"
    );
    assert_eq!(output.status.code(), Some(0));
}

#[test]
fn a_missing_proxy_binary_errors_naming_both_locations_tried_with_exit_2() {
    let (scratch, home) = staged_binary("agent-missing");
    let path = empty_path(&scratch);
    let workspace = scratch.root.join("ws");
    std::fs::create_dir_all(&workspace).expect("workspace directory is creatable");
    assert_eq!(
        run(&home, &path, &workspace, &["init"]).status.code(),
        Some(0),
        "the scratch workspace initializes"
    );
    let before = store_bytes(&workspace);

    let output = run(&home, &path, &workspace, &["agent", "--", "x"]);

    assert_eq!(output.status.code(), Some(2), "a missing proxy exits 2");
    assert!(output.stdout.is_empty(), "nothing is written to stdout");
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stderr).expect("the error is canonical JSON on stderr");
    assert_eq!(
        payload["siblingPath"],
        serde_json::json!(home.join("napl-usage-proxy").display().to_string()),
        "the sibling location tried is named"
    );
    assert_eq!(
        payload["pathLookup"],
        serde_json::json!("napl-usage-proxy"),
        "the PATH lookup tried is named"
    );
    assert_eq!(store_bytes(&workspace), before, "the store bytes are unchanged");
}

/// Every byte under a workspace's store, keyed by relative path.
fn store_bytes(workspace: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let root = workspace.join(".napl").join("store");
    let mut out = std::collections::BTreeMap::new();
    collect(&root, &root, &mut out);
    out
}

fn collect(
    root: &Path,
    dir: &Path,
    out: &mut std::collections::BTreeMap<String, Vec<u8>>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(root, &path, out);
        } else if let Ok(bytes) = std::fs::read(&path) {
            let key = path
                .strip_prefix(root)
                .expect("the path is under the store")
                .to_string_lossy()
                .into_owned();
            out.insert(key, bytes);
        }
    }
}
