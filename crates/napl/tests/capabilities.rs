mod common;
#[path = "common/repo.rs"]
mod repo;

use std::path::{Path, PathBuf};

use common::{read, scratch, write, Scratch};
use napl::installers::harness::{Capabilities, CAPABILITIES};
use repo::{land, run, workspace, NAPL};
use serde_json::{json, Value};

const ALL: [&str; 4] = ["claude-code", "codex", "cursor", "copilot"];
const BEGIN: &str = "<!-- napl:state:begin v1 -->";
const END: &str = "<!-- napl:state:end -->";

fn cli(root: &Path, args: &[&str], input: &str) -> (i32, String) {
    let out = run(root, NAPL, args, &[], input);
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

fn ok(root: &Path, args: &[&str]) -> Value {
    let (code, out) = cli(root, args, "");
    assert_eq!(code, 0, "{args:?}: {out}");
    serde_json::from_str(&out).unwrap()
}

fn project(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let root = scratch.root.join("ws");
    std::fs::create_dir_all(root.join(".napl")).unwrap();
    (scratch, root)
}

fn install(root: &Path, harnesses: &[&str]) {
    let mut args = vec!["init"];
    for harness in harnesses {
        args.extend(["--agent", harness]);
    }
    ok(root, &args);
}

fn answers(root: &Path, harness: &str, event: &str) -> bool {
    let session = format!("{harness}-{event}");
    let payload = |prompt: &str| {
        json!({
            "session_id": session,
            "sessionId": session,
            "conversation_id": session,
            "cwd": root,
            "prompt": prompt,
        })
        .to_string()
    };
    if event == "stop" {
        cli(root, &["hook", harness, "prompt"], &payload("Add tax."));
    }
    let (code, out) = cli(root, &["hook", harness, event], &payload("Ship it."));
    assert_eq!(code, 0, "{out}");
    !out.is_empty()
}

fn row(name: &str, note: bool, subagents: bool) -> Value {
    json!({
        "name": name,
        "installed": true,
        "captures": true,
        "digest": true,
        "promptNote": note,
        "subagentDigest": subagents,
        "stopReminder": true,
        "preToolGate": true,
        "approval": false,
    })
}

#[test]
fn t1_status_says_what_each_set_up_harness_can_do() {
    let (_scratch, root) = project("capability-status");
    assert!(ok(&root, &["status"]).get("harnesses").is_none());

    install(&root, &ALL);
    let status = ok(&root, &["status"]);
    assert_eq!(
        status["harnesses"],
        json!([
            row("claude-code", true, true),
            row("codex", true, true),
            row("cursor", false, false),
            row("copilot", false, true),
        ]),
    );
    for held in status["harnesses"].as_array().unwrap() {
        let name = held["name"].as_str().unwrap();
        for (event, field) in [
            ("session-start", "digest"),
            ("subagent-start", "subagentDigest"),
            ("prompt", "promptNote"),
            ("stop", "stopReminder"),
        ] {
            assert_eq!(
                json!(answers(&root, name, event)),
                held[field],
                "{name} {event}"
            );
        }
    }

    let (code, table) = cli(&root, &["status", "--human"], "");
    assert_eq!(code, 0, "{table}");
    let cells = |line: &str| {
        line.split_whitespace()
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let line = |label: &str| {
        table
            .lines()
            .find(|line| line.starts_with(label))
            .map(cells)
    };
    assert_eq!(
        line("harness"),
        Some(cells(&format!("harness {}", ALL.join(" "))))
    );
    assert_eq!(
        line("promptNote"),
        Some(cells("promptNote yes yes no no")),
        "{table}"
    );

    write(
        &root.join(".cursor/hooks.json"),
        "{\"version\":1,\"hooks\":{}}",
    );
    let status = ok(&root, &["status"]);
    assert_eq!(
        status["harnesses"][2]["installed"],
        json!(false),
        "{status}"
    );
    assert_eq!(status["harnesses"][1]["installed"], json!(true), "{status}");
}

#[test]
fn t2_init_writes_the_state_block_and_removal_restores_every_byte() {
    for harness in ["codex", "cursor", "copilot"] {
        for (label, before) in [
            ("lf", Some("# Mine\n\nKeep this.\n")),
            ("crlf", Some("# Mine\r\n\r\nKeep this.\r\n")),
            ("open", Some("# Mine")),
            ("absent", None),
        ] {
            let (_scratch, root) = project(&format!("state-{harness}-{label}"));
            let file = root.join("AGENTS.md");
            if let Some(before) = before {
                write(&file, before);
            }
            install(&root, &[harness]);
            let text = read(&file);
            assert!(text.starts_with(before.unwrap_or_default()), "{text:?}");
            assert_eq!(text.matches(BEGIN).count(), 1, "{harness}: {text}");
            assert!(text.contains(END) && text.contains("modules: 0"), "{text}");
            assert_eq!(
                ok(&root, &["init", "--agent", harness])["outcome"],
                "unchanged"
            );
            ok(&root, &["init", "--agent", harness, "--remove"]);
            assert_eq!(
                std::fs::read_to_string(&file).ok().as_deref(),
                before,
                "{harness} {label}"
            );
        }
    }
    let (_scratch, root) = project("state-claude");
    install(&root, &["claude-code"]);
    assert!(!root.join("AGENTS.md").exists());
}

#[test]
fn t2_the_block_stays_while_a_harness_that_reads_it_stays() {
    for order in [["codex", "cursor"], ["cursor", "codex"]] {
        for (first, last) in [(order[0], order[1]), (order[1], order[0])] {
            let (_scratch, root) = project(&format!("state-{}-{first}", order[0]));
            write(&root.join("AGENTS.md"), "# Mine\n");
            for harness in order {
                install(&root, &[harness]);
            }
            ok(&root, &["init", "--agent", first, "--remove"]);
            assert!(
                read(&root.join("AGENTS.md")).contains(BEGIN),
                "{order:?} {first}"
            );
            ok(&root, &["init", "--agent", last, "--remove"]);
            assert_eq!(
                read(&root.join("AGENTS.md")),
                "# Mine\n",
                "{order:?} {first}"
            );

            std::fs::remove_file(root.join("AGENTS.md")).unwrap();
            for harness in order {
                install(&root, &[harness]);
            }
            ok(&root, &["init", "--agent", first, "--remove"]);
            ok(&root, &["init", "--agent", last, "--remove"]);
            assert!(!root.join("AGENTS.md").exists(), "{order:?} {first}");
        }
    }
}

fn spec(module: &str) -> String {
    format!("---\nmodule: {module}\nkind: spec\n---\n# {module} rules\n\nOne.\n")
}

#[test]
fn t2_landings_keep_the_block_current_and_never_bring_it_back() {
    let scratch = scratch("state-landing");
    let repo = scratch.root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let ws = workspace(&repo, "");
    let file = ws.join("AGENTS.md");
    let before = read(&file);
    install(&ws, &["codex"]);
    let landed = |module: &str| {
        write(
            &ws.join(format!("crates/{module}/{module}.napl")),
            &spec(module),
        );
        land(&ws, module);
    };

    landed("tax");
    assert!(read(&file).contains("modules: 2"), "{}", read(&file));
    ok(&ws, &["init", "--agent", "codex", "--remove"]);
    assert_eq!(read(&file), before);

    install(&ws, &["codex"]);
    let text = read(&file);
    let (kept, rest) = text.split_once(BEGIN).unwrap();
    let (_, after) = rest.split_once(&format!("{END}\n")).unwrap();
    let without = format!("{kept}{after}");
    write(&file, &without);
    landed("duty");
    assert_eq!(read(&file), without);
}

#[test]
fn t1_the_docs_table_says_what_the_table_in_the_code_says() {
    let page = read(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../apps/site/content/docs/agents.mdx"),
    );
    let rows: Vec<Vec<&str>> = page
        .lines()
        .skip_while(|line| !line.starts_with("| Capability"))
        .take_while(|line| line.starts_with('|'))
        .map(|line| line.trim_matches('|').split('|').map(str::trim).collect())
        .collect();
    let titles = ["Claude Code", "Codex", "Cursor", "Copilot", "Generic hook"];
    assert_eq!(rows[0][2..], titles);
    let documented: Vec<(&str, Vec<bool>)> = rows[2..]
        .iter()
        .map(|row| {
            let answers = row[2..]
                .iter()
                .map(|cell| cell.starts_with("yes"))
                .collect();
            (row[1].trim_matches('`'), answers)
        })
        .collect();
    let column = |field: &'static str, of: fn(&Capabilities) -> bool| {
        (field, CAPABILITIES.iter().map(of).collect::<Vec<bool>>())
    };
    assert_eq!(
        documented,
        [
            column("captures", |can| can.captures),
            column("digest", |can| can.digest),
            column("promptNote", |can| can.prompt_note),
            column("subagentDigest", |can| can.subagent_digest),
            column("stopReminder", |can| can.stop_reminder),
            column("preToolGate", |can| can.pre_tool_gate),
            column("approval", |can| can.approval),
        ],
    );
    assert_eq!(
        CAPABILITIES.map(|can| can.name),
        ["claude-code", "codex", "cursor", "copilot", "generic"],
    );
}
