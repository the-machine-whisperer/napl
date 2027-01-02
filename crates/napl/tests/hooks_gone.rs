mod common;

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use common::{data_home, scratch, write, Scratch};
use serde_json::{json, Value};

const REASON: &str = "hooks-missing";

struct Rig {
    _scratch: Scratch,
    ws: PathBuf,
    home: PathBuf,
}

struct Ran {
    code: i32,
    out: Value,
    err: String,
}

impl Rig {
    fn new(label: &str) -> Rig {
        let scratch = scratch(label);
        let ws = scratch.root.join("ws");
        let home = scratch.root.join("home");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let rig = Rig {
            _scratch: scratch,
            ws,
            home,
        };
        rig.ok(&["init"]);
        rig
    }

    fn run(&self, args: &[&str], stdin: &str) -> Ran {
        let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
            .args(args)
            .current_dir(&self.ws)
            .env("HOME", &self.home)
            .env("XDG_DATA_HOME", data_home())
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        Ran {
            code: output.status.code().unwrap(),
            out: serde_json::from_slice(&output.stdout).unwrap_or(Value::Null),
            err: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn ok(&self, args: &[&str]) -> Value {
        let ran = self.run(args, "");
        assert_eq!(ran.code, 0, "napl {args:?}: {} {}", ran.out, ran.err);
        ran.out
    }

    fn commit(&self) -> Ran {
        self.run(&["precommit"], "")
    }

    fn quiet_commit(&self) {
        let ran = self.commit();
        assert_eq!(ran.code, 0, "{} {}", ran.out, ran.err);
        assert_eq!(ran.err, "");
    }

    fn prompt(&self, harness: &str) {
        let payload = json!({"session_id": "s", "prompt": "do it", "cwd": self.ws}).to_string();
        let ran = self.run(&["hook", harness, "prompt"], &payload);
        assert_eq!(ran.code, 0, "{}", ran.err);
    }

    fn gaps(&self) -> Vec<String> {
        self.ok(&["status"])["captureGaps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|gap| gap["reason"] == REASON)
            .map(|gap| gap["detail"].as_str().unwrap().to_string())
            .collect()
    }

    fn file(&self, path: &str, contents: &str) {
        write(&self.ws.join(path), contents);
    }

    fn user_file(&self, path: &str, contents: &str) {
        write(&self.home.join(path), contents);
    }
}

fn hook_file(harness: &str) -> &'static str {
    match harness {
        "claude-code" => ".claude/settings.json",
        "codex" => ".codex/hooks.json",
        "cursor" => ".cursor/hooks.json",
        _ => ".github/hooks/napl.json",
    }
}

fn pause() {
    std::thread::sleep(Duration::from_millis(60));
}

fn induced(harness: &str) {
    let rig = Rig::new(&format!("hooks-gone-{harness}"));
    rig.ok(&["init", "--agent", harness]);
    rig.quiet_commit();
    assert_eq!(rig.gaps(), Vec::<String>::new());

    rig.file(hook_file(harness), "{}\n");
    rig.quiet_commit();
    let gaps = rig.gaps();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert!(gaps[0].starts_with(&format!("{harness}: ")), "{}", gaps[0]);
    assert!(
        gaps[0].contains(&format!("napl hook {harness} prompt")),
        "{}",
        gaps[0]
    );
    assert_eq!(rig.ok(&["stats"])["captureGaps"]["byType"][REASON], 1);

    rig.quiet_commit();
    assert_eq!(rig.gaps().len(), 1);

    rig.ok(&["init", "--agent", harness]);
    rig.quiet_commit();
    assert_eq!(rig.gaps().len(), 1);

    rig.file(hook_file(harness), "{}\n");
    rig.quiet_commit();
    assert_eq!(rig.gaps().len(), 2);
}

#[test]
fn claude_code_with_its_hooks_removed_leaves_a_gap_at_the_next_commit() {
    induced("claude-code");
}

#[test]
fn codex_with_its_hooks_removed_leaves_a_gap_at_the_next_commit() {
    induced("codex");
}

#[test]
fn cursor_and_copilot_with_their_hooks_removed_leave_a_gap() {
    induced("cursor");
    induced("copilot");
}

#[test]
fn hooks_that_came_back_and_captured_between_two_commits_are_counted_again() {
    let rig = Rig::new("hooks-gone-between");
    rig.ok(&["init", "--agent", "claude-code"]);
    rig.file(".claude/settings.json", "{}\n");
    rig.quiet_commit();
    assert_eq!(rig.gaps().len(), 1);

    rig.ok(&["init", "--agent", "claude-code"]);
    pause();
    rig.prompt("claude-code");
    pause();
    rig.file(".claude/settings.json", "{}\n");
    rig.commit();
    assert_eq!(rig.gaps().len(), 2);
    rig.commit();
    assert_eq!(rig.gaps().len(), 2);
}

#[test]
fn events_from_hooks_napl_cannot_see_do_not_repeat_the_gap() {
    let rig = Rig::new("hooks-gone-unseen");
    rig.ok(&["init", "--agent", "claude-code"]);
    rig.file(".claude/settings.json", "{}\n");
    rig.quiet_commit();
    pause();
    rig.prompt("claude-code");
    rig.commit();
    assert_eq!(rig.gaps().len(), 1);
}

#[test]
fn an_earlier_hook_event_alone_says_the_workspace_was_set_up() {
    let rig = Rig::new("hooks-gone-event");
    rig.quiet_commit();
    rig.prompt("codex");
    rig.commit();
    let gaps = rig.gaps();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert!(gaps[0].starts_with("codex: "), "{}", gaps[0]);
}

#[test]
fn a_refused_commit_stays_refused_with_the_same_exit_code_and_still_records() {
    let rig = Rig::new("hooks-gone-refused");
    rig.prompt("claude-code");
    rig.file(
        ".napl/policy.json",
        "{\"v\":1,\"commitGate\":\"undispositioned\"}\n",
    );
    let first = rig.commit();
    assert_ne!(first.code, 0, "{}", first.out);
    assert_eq!(rig.gaps().len(), 1);
    assert_eq!(rig.commit().code, first.code);
}

#[test]
fn a_workspace_never_set_up_for_a_harness_records_nothing() {
    let rig = Rig::new("hooks-gone-never");
    rig.file(".mcp.json", "{\"mcpServers\":{\"other\":{}}}\n");
    rig.file(".claude/settings.json", "{\"model\":\"x\"}\n");
    rig.quiet_commit();
    assert_eq!(rig.gaps(), Vec::<String>::new());
}

#[test]
fn hooks_in_the_local_or_user_configuration_record_nothing() {
    for (harness, place) in [
        ("claude-code", "local"),
        ("claude-code", "user"),
        ("codex", "user"),
        ("codex", "user-toml"),
        ("cursor", "user"),
        ("copilot", "user"),
    ] {
        let rig = Rig::new(&format!("hooks-gone-{harness}-{place}"));
        rig.ok(&["init", "--agent", harness]);
        let held = std::fs::read_to_string(rig.ws.join(hook_file(harness))).unwrap();
        rig.file(hook_file(harness), "{}\n");
        match (harness, place) {
            (_, "local") => rig.file(".claude/settings.local.json", &held),
            (_, "user-toml") => rig.user_file(
                ".codex/config.toml",
                "[[hooks.UserPromptSubmit]]\n[[hooks.UserPromptSubmit.hooks]]\ntype = \"command\"\ncommand = \"napl hook codex prompt || exit 0\"\n",
            ),
            ("copilot", _) => rig.user_file(".copilot/hooks/napl.json", &held),
            _ => rig.user_file(hook_file(harness), &held),
        }
        rig.quiet_commit();
        assert_eq!(rig.gaps(), Vec::<String>::new(), "{harness} {place}");
    }
}

#[test]
fn the_napl_plugin_brings_the_hooks_so_nothing_is_recorded() {
    let rig = Rig::new("hooks-gone-plugin");
    rig.prompt("claude-code");
    rig.user_file(
        ".claude/settings.json",
        "{\"enabledPlugins\":{\"napl@napl\":true}}\n",
    );
    rig.commit();
    assert_eq!(rig.gaps(), Vec::<String>::new());
}

#[test]
fn a_configuration_that_cannot_be_read_records_nothing_and_says_so() {
    for (label, project, path) in [
        ("settings", true, ".claude/settings.json"),
        ("server", true, ".mcp.json"),
        ("user", false, ".claude/settings.json"),
    ] {
        let rig = Rig::new(&format!("hooks-gone-broken-{label}"));
        rig.ok(&["init", "--agent", "claude-code"]);
        rig.file(".claude/settings.json", "{}\n");
        if project {
            rig.file(path, "{ not json\n");
        } else {
            rig.user_file(path, "{ not json\n");
        }
        let ran = rig.commit();
        assert_eq!(ran.code, 0, "{label}");
        assert!(ran.err.contains(path), "{label}: {}", ran.err);
        assert!(ran.err.contains("no capture gap"), "{label}: {}", ran.err);
        assert_eq!(rig.gaps(), Vec::<String>::new(), "{label}");
    }
}
