//! `napl ci drift` says whether a judge ran, and the documented judge step, run
//! as printed with stand-ins for the download, the package install and the agent.

#![cfg(unix)]

mod common;
#[path = "common/repo.rs"]
mod repo;

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{data_home, napl, read, scratch, write, Scratch};
use repo::{commit_all, git, pr_diff, run, NAPL};
use serde_json::{json, Value};

const PROMPT: &str = "crates/refunds/refunds.napl";
const SPEC: &str = "---\nmodule: refunds\nkind: anchored\ncovers: [\"app/**\"]\n---\n# Refunds\n\nA refund is issued within one day.\n\nAn audit line is written for a refund.\n";
const CODE: &str = "def refund(total):\n    checked = total\n    return checked\n\n\ndef audit(total):\n    print(total)\n";

fn repository(label: &str) -> (Scratch, PathBuf, String) {
    let dir = scratch(label);
    let root = dir.root.join("ws");
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "--quiet", "-b", "main"]);
    let ok = |args: &[&str]| {
        let output = napl(&root, args);
        assert_eq!(
            output.exit_code,
            0,
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    };
    ok(&["init"]);
    write(&root.join(PROMPT), SPEC);
    write(&root.join("app/refunds.py"), CODE);
    write(&root.join("notes.txt"), "notes\n");
    let claims = dir.root.join("claims.json");
    write(
        &claims,
        &json!([
            {"sentence": {"promptLines": [8, 8]}, "path": "app/refunds.py", "lines": [1, 3]},
            {"sentence": {"promptLines": [10, 10]}, "path": "app/refunds.py", "lines": [6, 7]},
        ])
        .to_string(),
    );
    ok(&[
        "add",
        "--module",
        "refunds",
        "--attribution",
        claims.to_str().unwrap(),
    ]);
    ok(&["commit"]);
    let base = commit_all(&root, "base");
    (dir, root, base)
}

fn drift(root: &Path, base: &str) -> Value {
    let diff = pr_diff(root, base);
    let output = run(
        root,
        NAPL,
        &["ci", "drift", "--base-policy-absent", "--hunks", "-"],
        &[],
        &diff,
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "no JSON ({err}): {}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn mcp(root: &Path, calls: &[(&str, Value)]) -> Vec<Value> {
    let mut child = Command::new(NAPL)
        .arg("mcp")
        .current_dir(root)
        .env("XDG_DATA_HOME", data_home())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let replies = calls
        .iter()
        .enumerate()
        .map(|(id, (name, arguments))| {
            let call = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
            writeln!(input, "{call}").unwrap();
            let mut line = String::new();
            output.read_line(&mut line).unwrap();
            let reply: Value = serde_json::from_str(&line).unwrap();
            reply["result"]["structuredContent"].clone()
        })
        .collect();
    drop(input);
    child.wait().unwrap();
    replies
}

fn judged(root: &Path, scope: Value, verdict: &str) {
    let bundle = mcp(root, &[("napl_drift_bundle", json!({"scope": scope}))])
        .pop()
        .unwrap();
    let verdicts: Vec<Value> = bundle["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{bundle}"))
        .iter()
        .map(|item| json!({"sentenceRef": item["sentenceRef"], "verdict": verdict, "evidence": "read"}))
        .collect();
    let recorded = mcp(
        root,
        &[(
            "napl_drift_verdict",
            json!({"bundleId": bundle["bundleId"], "verdicts": verdicts, "judge": {"harness": "stand-in"}}),
        )],
    )
    .pop()
    .unwrap();
    assert_eq!(recorded["recorded"], json!(verdicts.len()), "{recorded}");
}

fn script(root: &Path, name: &str, base: &str, temp: &Path) -> String {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../action/scripts")
        .join(name);
    let path = format!(
        "{}:{}",
        Path::new(NAPL).parent().unwrap().display(),
        std::env::var("PATH").unwrap()
    );
    let summary = temp.join("summary.md");
    let _ = std::fs::remove_file(&summary);
    std::fs::create_dir_all(temp).unwrap();
    let head = git(root, &["rev-parse", "HEAD"]);
    let output = run(
        root,
        "bash",
        &[script.to_str().unwrap()],
        &[
            ("PATH", path.as_str()),
            ("RUNNER_TEMP", temp.to_str().unwrap()),
            ("GITHUB_STEP_SUMMARY", summary.to_str().unwrap()),
            ("PR_BASE_SHA", base),
            ("PR_HEAD_SHA", &head),
        ],
        "",
    );
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    read(&summary)
}

#[test]
fn d1_drift_says_whether_a_judge_ran_for_the_sentences_the_pull_request_touches() {
    let (dir, root, base) = repository("judge-d1");
    let temp = dir.root.join("runner-temp");
    write(
        &root.join("app/refunds.py"),
        &CODE.replace("checked = total\n", "checked = total - 0\n"),
    );
    commit_all(&root, "change the refund");

    assert_eq!(drift(&root, &base)["judge"], "off");
    let summary = script(&root, "drift.sh", &base, &temp);
    assert!(summary.contains("judge: off"), "{summary}");

    judged(&root, json!({"paths": ["app/refunds.py"]}), "consistent");
    let body = drift(&root, &base);
    assert_eq!(
        body["judge"],
        json!({"stand": 1, "wait": 0, "missing": 0}),
        "the untouched audit sentence is not counted: {body}"
    );

    judged(&root, json!({}), "code-deviates");
    let body = drift(&root, &base);
    assert_eq!(
        body["judge"],
        json!({"stand": 1, "wait": 1, "missing": 0}),
        "{body}"
    );
    let summary = script(&root, "drift.sh", &base, &temp);
    assert!(
        summary.contains("judge: 1 stand, 1 of them waiting for a person, 0 missing"),
        "{summary}"
    );

    write(
        &root.join(PROMPT),
        &SPEC.replace("within one day", "within two days"),
    );
    commit_all(&root, "change the sentence");
    assert_eq!(
        drift(&root, &base)["judge"],
        "off",
        "a verdict on the old sentence is not about the new one"
    );

    write(&root.join(PROMPT), SPEC);
    write(
        &root.join("app/refunds.py"),
        &CODE.replace("print(total)", "print(total, 1)"),
    );
    commit_all(&root, "change the audit instead");
    let body = drift(&root, &base);
    assert_eq!(
        body["judge"],
        json!({"stand": 0, "wait": 0, "missing": 1}),
        "only the audit sentence is touched, and its code moved since the verdict: {body}"
    );

    write(&root.join("app/refunds.py"), CODE);
    write(&root.join("notes.txt"), "other notes\n");
    commit_all(&root, "only notes");
    assert_eq!(drift(&root, &base)["judge"], "off");
}

const CURL: &str = r#"#!/usr/bin/env bash
while [ $# -gt 0 ]; do
  [ "$1" = -o ] && out="$2"
  shift
done
ln -s "$STAND_IN_NAPL" "$out"
"#;

const NPM: &str = r#"#!/usr/bin/env bash
printf '%s\n' "$*" >>"$STAND_IN/npm"
"#;

const AGENT: &str = r#"#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >"$STAND_IN/agent-arguments"
while [ $# -gt 0 ]; do
  case "$1" in
  --mcp-config) config="$2" ;;
  --allowedTools) allowed="$2" ;;
  esac
  shift
done
: "${ANTHROPIC_API_KEY:?}"
paths="$(sed -n '/^Changed files:$/,$p' | tail -n +2 | jq -Rsc 'split("\n") | map(select(. != ""))')"
command="$(jq -r .mcpServers.napl.command "$config")"
mapfile -t arguments < <(jq -r '.mcpServers.napl.args[]' "$config")
coproc SERVER { "$command" "${arguments[@]}"; }
server=$SERVER_PID
call() {
  [[ ",$allowed," == *",mcp__napl__$1,"* ]]
  jq -cn --arg name "$1" --argjson arguments "$2" \
    '{jsonrpc: "2.0", id: 1, method: "tools/call", params: {name: $name, arguments: $arguments}}' >&"${SERVER[1]}"
  IFS= read -r reply <&"${SERVER[0]}"
  reply="$(jq -c .result.structuredContent <<<"$reply")"
}
call napl_drift_bundle "{\"scope\":{\"paths\":$paths}}"
call napl_drift_verdict "$(jq -c '{bundleId, judge: {harness: "stand-in"},
  verdicts: [.items[] | {sentenceRef, verdict: "consistent", evidence: "read"}]}' <<<"$reply")"
exec {SERVER[1]}>&-
wait "$server"
"#;

fn step_script(workflow: &str) -> String {
    let step = workflow
        .split("      - name: Judge semantic drift\n")
        .nth(1)
        .expect("the example workflow has the judge step");
    step.split("        run: |\n")
        .nth(1)
        .unwrap()
        .lines()
        .take_while(|line| line.is_empty() || line.starts_with("          "))
        .map(|line| format!("{}\n", line.get(10..).unwrap_or_default()))
        .collect::<String>()
        .trim_end()
        .to_string()
        + "\n"
}

#[test]
fn d2_the_documented_judge_step_runs_as_printed_and_drift_counts_its_verdicts() {
    let (dir, root, base) = repository("judge-d2");
    let temp = dir.root.join("runner-temp");
    std::fs::create_dir_all(&temp).unwrap();
    write(
        &root.join("app/refunds.py"),
        &CODE.replace("checked = total\n", "checked = total - 0\n"),
    );
    commit_all(&root, "change the refund");

    let action = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../action");
    let workflow = read(&action.join("example-workflow.yml"));
    let step = step_script(&workflow);
    let indented: String = step
        .lines()
        .map(|line| {
            if line.is_empty() {
                "\n".to_string()
            } else {
                format!("    {line}\n")
            }
        })
        .collect();
    assert!(
        read(&action.join("README.md")).contains(&indented),
        "the README prints the step of the example workflow"
    );
    let drift_job = workflow
        .split("\n  drift:\n")
        .nth(1)
        .unwrap()
        .split("\n  update-branch:\n")
        .next()
        .unwrap();
    assert!(
        drift_job.find("name: Judge semantic drift").unwrap()
            < drift_job.find("mode: drift").unwrap(),
        "the judge runs before drift"
    );

    let summary = script(&root, "drift.sh", &base, &temp);
    assert!(summary.contains("judge: off"), "{summary}");

    let bin = dir.root.join("bin");
    for (name, body) in [("curl", CURL), ("npm", NPM), ("claude", AGENT)] {
        write(&bin.join(name), body);
        std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let script_file = dir.root.join("judge-step.sh");
    write(&script_file, &step);
    let digest = run(&root, "sha256sum", &[NAPL], &[], "");
    let digest = String::from_utf8(digest.stdout).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let output = run(
        &root,
        "bash",
        &["-e", script_file.to_str().unwrap()],
        &[
            ("PATH", path.as_str()),
            ("RUNNER_TEMP", temp.to_str().unwrap()),
            ("ANTHROPIC_API_KEY", "the-team-key"),
            ("NAPL_VERSION", "v1.2.3"),
            ("NAPL_SHA256", digest.split_whitespace().next().unwrap()),
            ("PR_BASE_SHA", &base),
            ("STAND_IN", dir.root.to_str().unwrap()),
            ("STAND_IN_NAPL", NAPL),
        ],
        "",
    );
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let summary = script(&root, "drift.sh", &base, &temp);
    assert!(
        summary.contains("judge: 1 stand, 0 of them waiting for a person, 0 missing"),
        "{summary}"
    );
}
