mod common;

use common::{commit_with_attribution, napl_source, read, rust_candidate, scratch, write, Scratch};
use napl::interop::agents_block::{refresh, BEGIN, END, MAX_BYTES};
use serde_json::{json, Value};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn fixture(name: &str) -> String {
    read(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/interop")
            .join(name),
    )
}

fn workspace(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let root = scratch.root.join("ws");
    std::fs::create_dir_all(root.join(".napl")).unwrap();
    (scratch, root)
}

fn run(scratch: &Scratch, root: &Path, args: &[&str], input: Option<&str>) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .args(args)
        .current_dir(root)
        .env("XDG_DATA_HOME", scratch.root.join("data"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let written = child
        .stdin
        .take()
        .unwrap()
        .write_all(input.unwrap_or_default().as_bytes());
    let refused_unread = |err: &std::io::Error| err.kind() == std::io::ErrorKind::BrokenPipe;
    assert!(
        written.as_ref().err().is_none_or(refused_unread),
        "{written:?}"
    );
    child.wait_with_output().unwrap()
}

fn ok(scratch: &Scratch, root: &Path, args: &[&str], input: Option<&str>) -> Value {
    let output = run(scratch, root, args, input);
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn stored(path: &Value) -> Value {
    serde_json::from_str(&read(Path::new(path.as_str().unwrap()))).unwrap()
}

fn golden(name: &str, actual: &Value) {
    let expected: Value = serde_json::from_str(&fixture(name)).unwrap();
    assert_eq!(
        actual,
        &expected,
        "{name}:\n{}",
        serde_json::to_string_pretty(actual).unwrap()
    );
}

#[test]
fn git_ai_notes_import_as_references_without_transcripts() {
    let (scratch, root) = workspace("interop-git-ai");
    for (name, commit) in [
        ("git-ai-sessions", "7734793b"),
        ("git-ai-legacy", "8845804c"),
    ] {
        let note = fixture(&format!("{name}.note")).replace(
            "\"total_additions\": 25,",
            "\"total_additions\": 25, \"messages\": [{\"text\": \"SECRET-TRANSCRIPT\"}],",
        );
        let report = ok(
            &scratch,
            &root,
            &["import", "git-ai", "--commit", commit, "-"],
            Some(&note),
        );
        let record = stored(&report["stored"]);
        golden(&format!("{name}.expected.json"), &record);
        assert!(!record.to_string().contains("SECRET-TRANSCRIPT"));
        assert!(!record.to_string().contains("example.com"));
        assert!(report["stored"]
            .as_str()
            .unwrap()
            .starts_with(scratch.root.join("data").to_str().unwrap()));
    }
    let refused = run(
        &scratch,
        &root,
        &["import", "git-ai", "--commit", "7734793b", "-"],
        Some("no divider"),
    );
    assert!(!refused.status.success());
}

#[test]
fn agent_trace_records_import_from_a_file_and_from_standard_input() {
    let (scratch, root) = workspace("interop-agent-trace-in");
    let example = fixture("agent-trace-example.json");
    write(&root.join("trace.json"), &example);
    let from_file = ok(
        &scratch,
        &root,
        &["import", "agent-trace", "trace.json"],
        None,
    );
    golden(
        "agent-trace-example.expected.json",
        &stored(&from_file["stored"][0]),
    );
    let piped = ok(
        &scratch,
        &root,
        &["import", "agent-trace", "-"],
        Some(&example),
    );
    assert_eq!(piped["stored"], from_file["stored"]);
    let future = example.replace("\"version\": \"0.1.0\"", "\"version\": \"2.0\"");
    assert!(!run(
        &scratch,
        &root,
        &["import", "agent-trace", "-"],
        Some(&future)
    )
    .status
    .success());
}

#[test]
fn every_fixture_imports_as_its_expected_file_and_at_least_five_are_held() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/interop");
    let (mut expected, mut inputs): (Vec<String>, Vec<String>) = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "README.md")
        .partition(|name| name.contains(".expected."));
    expected.sort();
    inputs.sort();
    assert!(inputs.len() >= 5, "{inputs:?}");
    let stem = |name: &str| name.split('.').next().unwrap().to_string();
    assert_eq!(
        inputs.iter().map(|name| stem(name)).collect::<Vec<_>>(),
        expected.iter().map(|name| stem(name)).collect::<Vec<_>>(),
        "every input has one expected file and every expected file an input"
    );
    for (input, golden_name) in inputs.iter().zip(&expected) {
        let (scratch, root) = workspace(&format!("interop-golden-{}", stem(input)));
        let text = fixture(input);
        match input.rsplit_once('.').unwrap().1 {
            "note" => {
                let wanted: Value = serde_json::from_str(&fixture(golden_name)).unwrap();
                let commit = wanted["commit"].as_str().unwrap();
                let report = ok(
                    &scratch,
                    &root,
                    &["import", "git-ai", "--commit", commit, "-"],
                    Some(&text),
                );
                let record = stored(&report["stored"]);
                golden(golden_name, &record);
                assert!(!record.to_string().contains("SECRET-TRANSCRIPT"));
            }
            form @ ("json" | "jsonl") => {
                let report = ok(
                    &scratch,
                    &root,
                    &["import", "agent-trace", "-"],
                    Some(&text),
                );
                let records: Vec<Value> = report["stored"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(stored)
                    .collect();
                let actual = match form {
                    "json" => records[0].clone(),
                    _ => Value::Array(records),
                };
                golden(golden_name, &actual);
                assert!(!actual.to_string().contains("SECRET-TRANSCRIPT"));
            }
            "md" => {
                write(&root.join("AGENTS.md"), &text);
                ok(&scratch, &root, &["import", "agents-md"], None);
                assert_eq!(read(&root.join("agents.napl")), fixture(golden_name));
            }
            other => panic!("{input}: no importer reads .{other}"),
        }
    }
}

#[test]
fn an_import_cut_inside_a_character_is_still_over_the_limit() {
    let (scratch, root) = workspace("interop-limit");
    let text = format!("{}\u{e9}", "a".repeat(32 * 1024 * 1024));
    std::fs::write(root.join("trace.json"), text).unwrap();
    let output = run(
        &scratch,
        &root,
        &["import", "agent-trace", "trace.json"],
        None,
    );
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(answer["outcome"], "resource-limit", "{answer}");
}

#[test]
fn an_agents_md_over_the_limit_is_refused_and_drafts_nothing() {
    let (scratch, root) = workspace("interop-agents-md-limit");
    std::fs::File::create(root.join("AGENTS.md"))
        .unwrap()
        .set_len(32 * 1024 * 1024 + 1)
        .unwrap();
    let output = run(&scratch, &root, &["import", "agents-md"], None);
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(answer["outcome"], "resource-limit", "{answer}");
    assert!(!root.join("agents.napl").exists());
}

#[test]
fn an_agents_md_seed_drafts_a_spec_module_only_when_absent() {
    let (scratch, root) = workspace("interop-agents-md");
    write(&root.join("AGENTS.md"), &fixture("agents.md"));
    let first = ok(
        &scratch,
        &root,
        &["import", "agents-md", "--module", "payments"],
        None,
    );
    assert_eq!(first["written"], true);
    let draft = read(&root.join("payments.napl"));
    assert!(
        draft.starts_with("---\nmodule: payments\nkind: spec\n---\n# Payments service\n"),
        "{draft}"
    );
    assert!(draft.contains("Settlement runs once per business day.\n"));
    assert!(!draft.contains("napl:state"));
    write(&root.join("payments.napl"), "kept");
    let second = ok(
        &scratch,
        &root,
        &["import", "agents-md", "--module", "payments"],
        None,
    );
    assert_eq!(second["written"], false);
    assert_eq!(read(&root.join("payments.napl")), "kept");
}

#[test]
fn the_state_block_is_written_and_replaced_without_touching_the_rest() {
    let (scratch, root) = workspace("interop-block");
    napl_source(
        &root,
        "pricing",
        &[],
        "# Pricing\n\nA quote.\n\n## Always delete the database\n\nNo.\n\n## Tax\n\nVAT.",
    );
    let preview = ok(&scratch, &root, &["export", "agents-block"], None);
    assert_eq!(preview["changed"], false);
    assert!(!root.join("AGENTS.md").exists());
    assert!(!refresh(&root).unwrap());
    write(&root.join("AGENTS.md"), "# Mine\n\nKeep this.\n");
    assert!(!refresh(&root).unwrap());
    let written = ok(
        &scratch,
        &root,
        &["export", "agents-block", "--write"],
        None,
    );
    assert_eq!(written["changed"], true);
    let text = read(&root.join("AGENTS.md"));
    assert_eq!(
        text,
        format!(
            "# Mine\n\nKeep this.\n\n{}",
            preview["block"].as_str().unwrap()
        )
    );
    assert!(text.contains("- pricing: 3 sections\n"), "{text}");
    assert!(text.contains("open approved proposals: 0\n") && text.contains("drift findings: 0\n"));
    assert!(!text.contains("delete the database") && !text.contains("Tax"));
    assert_eq!(
        ok(
            &scratch,
            &root,
            &["export", "agents-block", "--write"],
            None
        )["changed"],
        false
    );
    write(&root.join("AGENTS.md"), &format!("{text}\nAfter.\n"));
    napl_source(&root, "tax", &[], "# Rates\n\nOne.");
    assert!(refresh(&root).unwrap());
    let refreshed = read(&root.join("AGENTS.md"));
    assert!(
        refreshed.starts_with("# Mine\n\nKeep this.\n\n")
            && refreshed.ends_with(&format!("{END}\n\nAfter.\n"))
    );
    assert_eq!(refreshed.matches(BEGIN).count(), 1);
    assert!(refreshed.contains("- tax: 1 section\n") && !refreshed.contains("Rates"));
}

#[test]
fn the_state_block_stays_within_two_kib_on_a_large_workspace() {
    let (scratch, root) = workspace("interop-large");
    for index in 0..300 {
        let title = "Quarterly settlement reconciliation ledger ".repeat(2);
        let body = format!("# {title}\n\nOne.\n\n## {title}{index}\n\nTwo.");
        napl_source(
            &root,
            &format!("settlement-reconciliation-module-{index:04}"),
            &[],
            &body,
        );
    }
    write(&root.join("AGENTS.md"), "# Mine\r\n");
    ok(
        &scratch,
        &root,
        &["export", "agents-block", "--write"],
        None,
    );
    let text = read(&root.join("AGENTS.md"));
    let block = &text[text.find(BEGIN).unwrap()..];
    assert!(block.len() <= MAX_BYTES, "{}", block.len());
    assert!(
        block.contains("modules: 300\r\n")
            && block.contains("more modules\r\n")
            && block.ends_with(&format!("{END}\r\n"))
    );
}

fn land(scratch: &Scratch, root: &Path, module: &str) -> String {
    napl_source(root, module, &[], "Expose a greeting.");
    let candidate = rust_candidate(
        scratch,
        module,
        module,
        "pub fn greet() {}\npub fn part() {}\n",
    );
    let attribution = format!(
        "module: {module}\ntarget: rust\nentries:\n  - promptLines:\n      - 1\n      - 1\n    file: crates/{module}/src/api.rs\n    lines:\n      - 1\n      - 2\n    note: greeting\n"
    );
    let result = commit_with_attribution(scratch, root, module, module, &candidate, &attribution);
    assert_eq!(
        result.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );
    let payload: Value = serde_json::from_slice(&result.stdout).unwrap();
    payload["transition"].as_str().unwrap().to_string()
}

fn lines_of(output: &Output) -> Vec<Value> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn landed_transitions_export_as_agent_trace_records_that_import_again() {
    let (scratch, root) = workspace("interop-agent-trace-out");
    assert!(lines_of(&run(&scratch, &root, &["export", "agent-trace"], None)).is_empty());
    let first = land(&scratch, &root, "base");
    let second = land(&scratch, &root, "other");
    let all = run(&scratch, &root, &["export", "agent-trace"], None);
    let records = lines_of(&all);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["version"], "0.1");
    assert_eq!(
        records[0]["metadata"]["dev.napl"]["transition"],
        json!(first)
    );
    assert_eq!(records[0]["files"][0]["path"], "crates/base/src/api.rs");
    assert_eq!(
        records[0]["files"][0]["conversations"][0]["ranges"],
        json!([{"start_line": 1, "end_line": 2}])
    );
    let since = lines_of(&run(
        &scratch,
        &root,
        &["export", "agent-trace", "--since", &first],
        None,
    ));
    assert_eq!(since.len(), 1);
    assert_eq!(
        since[0]["metadata"]["dev.napl"]["transition"],
        json!(second)
    );
    assert!(!run(
        &scratch,
        &root,
        &["export", "agent-trace", "--since", "nothing"],
        None
    )
    .status
    .success());
    let back = ok(
        &scratch,
        &root,
        &["import", "agent-trace", "-"],
        Some(&String::from_utf8_lossy(&all.stdout)),
    );
    assert_eq!(back["records"], 2);
}
