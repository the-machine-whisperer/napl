use napl_store as _;
use sha2 as _;
use std::process::Command;

#[test]
fn a_stand_in_server_that_answers_late_fails_on_every_bar() {
    let ran = Command::new(env!("CARGO_BIN_EXE_napl-bench"))
        .args(["mcp", "--n", "1", "--stand-in-delay-ms", "2100"])
        .output()
        .expect("run napl-bench");
    let out = String::from_utf8_lossy(&ran.stdout);
    let line: serde_json::Value =
        serde_json::from_str(out.lines().last().unwrap_or_default()).expect("a summary line");
    assert_eq!(ran.status.code(), Some(1), "{line}");
    assert_eq!(line["status"], "fail");
    for tool in ["napl_state", "napl_propose", "napl_check"] {
        assert!(
            line["reason"].as_str().unwrap_or_default().contains(tool),
            "{line}"
        );
    }
}
