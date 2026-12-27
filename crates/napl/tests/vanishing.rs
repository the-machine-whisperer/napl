//! A file or folder that goes away while `napl status` is walking the workspace.

#![cfg(unix)]

mod common;

use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use common::{napl, napl_json, scratch, write, Scratch};
use napl::store_view::ObjectSource as _;
use serde_json::{json, Value};

fn module(name: &str, folder: &str) -> String {
    format!("---\nmodule: {name}\nkind: anchored\ncovers: [\"{folder}/**\"]\n---\n# {name}\n\nThe {name} code holds one number.\n")
}

fn workspace(label: &str) -> (Scratch, PathBuf) {
    let dir = scratch(label);
    let ws = dir.root.join("ws");
    for folder in ["alpha", "zeta"] {
        write(&ws.join(folder).join("code.py"), "NUMBER = 1\n");
    }
    assert_eq!(napl(&ws, &["init"]).exit_code, 0);
    for name in ["alpha", "zeta"] {
        write(
            &ws.join(name).join(format!("{name}.napl")),
            &module(name, name),
        );
        napl_json(&ws, &["add", "--module", name]);
        napl_json(&ws, &["commit"]);
    }
    (dir, ws)
}

fn recorded_prompt(ws: &Path, name: &str) -> (PathBuf, Vec<u8>) {
    let log = napl_json(ws, &["log"]);
    let landed = log["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["module"] == name)
        .unwrap_or_else(|| panic!("{log}"));
    let state = napl_json(ws, &["show", landed["newState"].as_str().unwrap()]);
    let blob = state["body"]["prompt"].as_str().unwrap().to_string();
    let envelope = napl::disk::open(ws).envelope(&blob).unwrap().unwrap();
    let loose = ws
        .join(".napl/store/objects")
        .join(&blob[..2])
        .join(&blob[2..]);
    (loose, envelope)
}

fn status_while(
    ws: &Path,
    (gate, object): &(PathBuf, Vec<u8>),
    while_held: impl FnOnce(),
) -> (bool, Value, String) {
    std::fs::create_dir_all(gate.parent().unwrap()).unwrap();
    let name = std::ffi::CString::new(gate.as_os_str().as_bytes()).unwrap();
    let made = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
    assert_eq!(made, 0, "mkfifo: {}", std::io::Error::last_os_error());

    let child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .arg("status")
        .current_dir(ws)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (opened, reader_waits) = mpsc::channel();
    let fifo = gate.clone();
    std::thread::spawn(move || {
        opened
            .send(std::fs::OpenOptions::new().write(true).open(fifo))
            .ok();
    });
    let mut writer = reader_waits
        .recv_timeout(Duration::from_secs(60))
        .expect("napl status reads the gated object")
        .unwrap();
    while_held();
    std::fs::remove_file(gate).unwrap();
    writer.write_all(object).unwrap();
    drop(writer);
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let body = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    (output.status.success(), body, stderr)
}

fn findings_of(report: &Value) -> Vec<Value> {
    report["driftFindings"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[test]
fn a_folder_that_vanishes_after_the_walk_listed_it_is_absent() {
    let (_scratch, ws) = workspace("vanishing-folder");
    write(&ws.join("zeta/code.py"), "NUMBER = 2\n");
    let before = findings_of(&napl_json(&ws, &["status"]));
    assert!(
        before.iter().any(|one| one["module"] == "zeta"),
        "{before:?}"
    );

    let gate = recorded_prompt(&ws, "alpha");
    let gone = ws.join("zeta");
    let (ok, report, stderr) = status_while(&ws, &gate, || {
        std::fs::remove_dir_all(&gone).unwrap();
    });

    assert!(ok, "{stderr} {report}");
    assert_eq!(
        findings_of(&report),
        findings_of(&napl_json(&ws, &["status"])),
        "as if it had never been there"
    );
}

#[test]
fn a_read_error_that_is_not_a_vanished_entry_names_the_path() {
    for (label, path) in [
        ("unreadable-file", "alpha/code.py"),
        ("unreadable-folder", "alpha"),
    ] {
        let (_scratch, ws) = workspace(label);
        let full = ws.join(path);
        let kept = std::fs::metadata(&full).unwrap().permissions();
        std::fs::set_permissions(&full, std::fs::Permissions::from_mode(0o000)).unwrap();
        let answer = napl(&ws, &["status"]);
        std::fs::set_permissions(&full, kept).unwrap();

        let said = json!(String::from_utf8_lossy(&answer.stdout)).to_string();
        assert_ne!(answer.exit_code, 0, "{said}");
        assert!(said.contains(path), "{said}");
    }
}
