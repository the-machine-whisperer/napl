mod common;

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use common::{data_home, local_area, napl, napl_json, scratch, write};
use napl::event_store::snapshot;
use napl::proposals::write_local_decision;
use serde_json::{json, Value};

const PRICING: &str = "---\nmodule: plantedmodule\ndeps: []\ntargets: [typescript]\n---\n# Pricing\n\nA quote takes order lines.\n\n## Shipping\n\nShipping is free from 10000 cents.\n";
const PLANTED: [&str; 8] = [
    "PLANTEDPROMPT",
    "PLANTEDSESSION",
    "PLANTEDSENTENCE",
    "planted-person",
    "plantedmodule",
    "planted_path",
    "planted-workspace",
    "planted.example",
];

fn spawn(workspace: &Path, args: &[&str], input: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .args(args)
        .current_dir(workspace)
        .env("XDG_DATA_HOME", data_home())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("napl starts");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("the input is written");
    let output = child.wait_with_output().expect("napl ends");
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn prompt(workspace: &Path, harness: &str, session: &str, text: &str) -> String {
    let payload = json!({"session_id": session, "prompt": text, "cwd": workspace});
    let reply = spawn(
        workspace,
        &["hook", harness, "prompt"],
        &payload.to_string(),
    );
    let reply: Value = serde_json::from_str(&reply).unwrap();
    common::injected_event_id(
        reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap(),
    )
}

fn line(id: u64, method: &str, params: Value) -> String {
    format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    )
}

fn propose(id: u64, arguments: Value) -> String {
    line(
        id,
        "tools/call",
        json!({"name": "napl_propose", "arguments": arguments}),
    )
}

fn amendment(event: &str, section: &str) -> Value {
    json!({
        "promptEventIds": [event],
        "disposition": "amended",
        "module": "plantedmodule",
        "rationale": "PLANTEDSENTENCE rationale",
        "ops": [{"op": "add-sentence", "section": section, "text": "PLANTEDSENTENCE is quoted."}],
    })
}

fn decide(workspace: &Path, outcome: &str, principal: &str, duration: Option<u64>, at: &str) {
    let mut decision = json!({
        "v": 1,
        "subject": {"kind": "proposal", "id": format!("planted_path-{outcome}-{principal}")},
        "outcome": outcome,
        "principal": principal,
        "surface": "tty",
        "at": at,
        "note": "PLANTEDSENTENCE note",
    });
    if let Some(duration) = duration {
        decision["durationMs"] = json!(duration);
    }
    write_local_decision(workspace, &decision).unwrap();
}

#[test]
fn the_weekly_export_counts_the_week_and_holds_nothing_below_project_level() {
    let dir = scratch("stats-export");
    let root = dir.root.join("planted-workspace");
    std::fs::create_dir_all(root.join(".napl")).unwrap();
    write(&root.join("planted_path/plantedmodule.napl"), PRICING);
    write(
        &root.join(".napl/remote.json"),
        "{\"v\":1,\"server\":\"https://planted.example\",\"project\":\"acme-quotes\"}\n",
    );
    napl(
        &root,
        &["config", "principal", "planted-person-a@planted.example"],
    );

    let first = prompt(
        &root,
        "claude-code",
        "PLANTEDSESSION-1",
        "PLANTEDPROMPT one",
    );
    let second = prompt(
        &root,
        "claude-code",
        "PLANTEDSESSION-1",
        "PLANTEDPROMPT two",
    );
    prompt(&root, "codex", "PLANTEDSESSION-2", "PLANTEDPROMPT three");
    spawn(&root, &["hook", "claude-code", "prompt"], "PLANTEDPROMPT {");

    let legacy = [
        line(1, "initialize", json!({"protocolVersion": "2025-11-25"})),
        propose(2, amendment(&first, "planted_path")),
        propose(3, amendment(&first, "shipping")),
        propose(
            4,
            json!({"promptEventIds": [second], "disposition": "no-spec-change", "reason": "PLANTEDSENTENCE"}),
        ),
    ]
    .concat();
    spawn(&root, &["mcp"], &legacy);
    let modern = line(
        1,
        "server/discover",
        json!({"_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
        }}),
    );
    spawn(&root, &["mcp"], &modern);

    let now = napl_json(&root, &["stats"]);
    let week = now["week"].as_str().unwrap().to_string();
    let at = napl::event_store::clock::rfc3339(napl::event_store::clock::now_millis());
    decide(
        &root,
        "approved",
        "planted-person-a@planted.example",
        Some(4_000),
        &at,
    );
    let solo = napl_json(&root, &["stats"]);
    assert_eq!(solo["activePrincipals"], "lt2");
    decide(
        &root,
        "rejected",
        "planted-person-b@planted.example",
        Some(31_000),
        &at,
    );
    decide(
        &root,
        "approved",
        "planted-person-c@planted.example",
        None,
        "2001-01-01T00:00:00.000Z",
    );

    let exported = napl_json(&root, &["stats", "--export", &week]);
    let path = Path::new(exported["path"].as_str().unwrap()).to_path_buf();
    let written = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(written.as_bytes(), napl(&root, &["stats"]).stdout);
    for planted in PLANTED {
        assert!(!written.contains(planted), "{planted} leaked: {written}");
    }
    assert!(!written.contains(&first), "{written}");

    let mut report: Value = serde_json::from_str(&written).unwrap();
    assert_eq!(report["napl"], env!("CARGO_PKG_VERSION"));
    report["napl"] = json!("VERSION");
    report["week"] = json!("WEEK");
    let golden: Value = serde_json::from_str(include_str!("snapshots/stats-export.json")).unwrap();
    assert_eq!(report, golden, "{report:#}");

    let empty = napl_json(&root, &["stats", "--export", "2001-W02"]);
    std::fs::remove_file(empty["path"].as_str().unwrap()).unwrap();
    assert_eq!(napl(&root, &["stats", "--export", "2001-02"]).exit_code, 2);
}

#[test]
fn snapshot_gaps_are_counted_by_stats_and_doctor_says_what_to_do() {
    let dir = scratch("stats-snapshot-gaps");
    let root = dir.root.join("ws");
    std::fs::create_dir_all(root.join(".napl")).unwrap();
    let blocked = local_area(&root).join(snapshot::SNAPSHOTS);
    std::fs::create_dir_all(local_area(&root)).unwrap();
    write(&blocked, "a file where the snapshots go");
    prompt(&root, "claude-code", "s1", "compare nothing");
    std::fs::remove_file(&blocked).unwrap();
    for number in 0..=snapshot::FILE_CAP {
        std::fs::File::create(root.join(format!("file-{number}"))).unwrap();
    }
    prompt(&root, "claude-code", "s2", "too many files");

    let counted = napl_json(&root, &["stats"]);
    let by_type = &counted["captureGaps"]["byType"];
    assert_eq!(by_type["snapshot-failed"], 1, "{counted}");
    assert_eq!(by_type["snapshot-too-large"], 1, "{counted}");
    assert_eq!(by_type["other"], 0, "{counted}");

    let report: Value = serde_json::from_slice(&napl(&root, &["doctor", "--json"]).stdout).unwrap();
    let events = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["id"] == "events")
        .unwrap();
    assert_eq!(events["status"], "warn", "{report}");
    let fix = events["fix"].as_str().unwrap();
    assert!(fix.contains("snapshot-too-large: "), "{fix}");
    assert!(fix.contains(".gitignore"), "{fix}");
    assert!(fix.contains("snapshot-failed: "), "{fix}");
    assert!(!fix.contains("were not captured"), "{fix}");
}
