mod common;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use common::{scratch, write, Scratch};

const BIN: &str = env!("CARGO_BIN_EXE_napl");

const HARNESS_NAMES: [&str; 4] = ["claude-code", "codex", "cursor", "copilot"];

struct Rig {
    scratch: Scratch,
    repo: PathBuf,
}

impl Rig {
    fn new(label: &str) -> Rig {
        let scratch = scratch(label);
        let repo = scratch.root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        write(
            &scratch.root.join("home/.gitconfig"),
            "[user]\n\tname = Dev\n\temail = dev@example.com\n[init]\n\tdefaultBranch = main\n",
        );
        let rig = Rig { scratch, repo };
        rig.git(&["init", "-q", "."]);
        rig
    }

    fn command(&self, program: &str, cwd: &Path) -> Command {
        let bin_dir = Path::new(BIN).parent().unwrap().display().to_string();
        let mut command = Command::new(program);
        command
            .current_dir(cwd)
            .env_clear()
            .env("HOME", self.scratch.root.join("home"))
            .env("XDG_DATA_HOME", self.scratch.root.join("data"))
            .env("PATH", format!("{bin_dir}:/usr/bin:/bin"));
        command
    }

    fn git(&self, args: &[&str]) -> (i32, String) {
        let out = self
            .command("git", &self.repo)
            .args(args)
            .output()
            .expect("git runs");
        (
            out.status.code().unwrap_or(-1),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    }

    fn run_with(&self, args: &[&str], stdin: &str) -> (i32, String) {
        let mut child = self
            .command(BIN, &self.repo)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the napl binary runs");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }

    fn run(&self, args: &[&str]) -> (i32, Value) {
        let (code, out) = self.run_with(args, "");
        let payload = serde_json::from_str(&out)
            .unwrap_or_else(|error| panic!("{args:?} printed {out:?}: {error}"));
        (code, payload)
    }

    fn doctor(&self) -> (i32, Value) {
        self.run(&["doctor", "--json"])
    }

    fn file(&self, path: &str) -> String {
        std::fs::read_to_string(self.repo.join(path))
            .unwrap_or_else(|error| panic!("{path}: {error}"))
    }

    fn put(&self, path: &str, contents: &str) {
        write(&self.repo.join(path), contents);
    }

    fn footprint(&self) -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        collect(&self.repo, &self.repo, &mut out);
        out
    }

    fn data_text(&self) -> String {
        let mut files = BTreeMap::new();
        let data = self.scratch.root.join("data");
        collect(&data, &data, &mut files);
        files
            .values()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .collect()
    }
}

fn collect(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.file_name().is_some_and(|name| name == ".git") {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        if path.is_dir() {
            out.insert(format!("{relative}/"), Vec::new());
            collect(root, &path, out);
        } else {
            out.insert(relative, std::fs::read(&path).unwrap());
        }
    }
}

fn check<'a>(report: &'a Value, id: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["id"] == id)
        .unwrap_or_else(|| panic!("no check {id}: {report}"))
}

const SETTINGS: &str = "{\n    \"permissions\": {\"allow\": [\"Read\"]},\n    \"hooks\": {\n        \"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"echo mine\"}]}],\n        \"PreToolUse\": []\n    }\n}\n";
const MCP: &str = "{\"mcpServers\":{\"zeta\":{\"command\":\"z\"},\"alpha\":{\"command\":\"a\"}}}";
const ATTRIBUTES: &str = "*.md text\n";

fn existing_project(rig: &Rig) {
    rig.put(".claude/settings.json", SETTINGS);
    rig.put(".mcp.json", MCP);
    rig.put(".gitattributes", ATTRIBUTES);
    rig.put("CLAUDE.md", "my own instructions\n");
}

#[test]
fn init_merges_into_existing_settings_is_a_noop_the_second_time_and_removes_to_the_original_bytes()
{
    let rig = Rig::new("install-roundtrip");
    existing_project(&rig);
    let original = rig.footprint();

    let (code, first) = rig.run(&["init", "--agent", "claude-code"]);
    assert_eq!(code, 0, "{first}");
    assert_eq!(first["outcome"], "installed");

    let settings: Value = serde_json::from_str(&rig.file(".claude/settings.json")).unwrap();
    assert_eq!(settings["permissions"]["allow"], json!(["Read"]));
    assert_eq!(
        settings["hooks"]["Stop"][0]["hooks"][0]["command"],
        "echo mine"
    );
    for (native, event) in [
        ("SessionStart", "session-start"),
        ("UserPromptSubmit", "prompt"),
        ("PreToolUse", "pre-tool"),
        ("PostToolUse", "post-tool"),
        ("SubagentStart", "subagent-start"),
        ("SubagentStop", "subagent-stop"),
        ("Stop", "stop"),
        ("SessionEnd", "session-end"),
    ] {
        let command = format!("napl hook claude-code {event}");
        let groups = settings["hooks"][native].as_array().unwrap();
        assert!(
            groups
                .iter()
                .any(|group| group["hooks"][0]["command"] == command.as_str()),
            "{native} runs {command}: {settings}"
        );
    }
    let text = rig.file(".claude/settings.json");
    assert!(
        text.find("\"permissions\"").unwrap() < text.find("\"hooks\"").unwrap(),
        "the user's order is kept: {text}"
    );
    let mcp = rig.file(".mcp.json");
    assert!(
        mcp.find("zeta").unwrap() < mcp.find("alpha").unwrap(),
        "{mcp}"
    );
    let mcp: Value = serde_json::from_str(&mcp).unwrap();
    assert_eq!(mcp["mcpServers"]["napl"]["args"], json!(["mcp"]));
    assert!(rig.file(".claude/rules/napl.md").contains("napl_propose"));
    assert!(rig.file(".gitattributes").starts_with(ATTRIBUTES));
    assert!(rig
        .file(".gitattributes")
        .contains(".napl/store/proposals/** -text\n"));
    let pin: Value = serde_json::from_str(&rig.file(".napl/requires.json")).unwrap();
    assert_eq!(pin, json!({"v": 1, "napl": "^0.1.0", "contract": 4}));
    assert_eq!(rig.file("CLAUDE.md"), "my own instructions\n");

    let installed = rig.footprint();
    let (code, second) = rig.run(&["init", "--agent", "claude-code"]);
    assert_eq!(code, 0, "{second}");
    assert_eq!(second["outcome"], "unchanged");
    assert_eq!(second["changed"], json!([]));
    assert_eq!(rig.footprint(), installed);

    let (code, removed) = rig.run(&["init", "--agent", "claude-code", "--remove"]);
    assert_eq!(code, 0, "{removed}");
    assert_eq!(removed["outcome"], "removed");
    assert_eq!(rig.footprint(), original);
    let (_, again) = rig.run(&["init", "--agent", "claude-code", "--remove"]);
    assert_eq!(again["outcome"], "unchanged");
}

#[test]
fn every_harness_installs_together_passes_doctor_and_leaves_nothing_behind() {
    let rig = Rig::new("install-all");
    rig.put("AGENTS.md", "# House rules\n");
    rig.put(
        ".codex/config.toml",
        "model = \"o4\"\n\n[mcp_servers.docs]\ncommand = \"docs\"\n",
    );
    let original = rig.footprint();
    let mut args = vec!["init"];
    for name in HARNESS_NAMES {
        args.extend(["--agent", name]);
    }

    let (code, out) = rig.run(&args);
    assert_eq!(code, 0, "{out}");
    let cursor: Value = serde_json::from_str(&rig.file(".cursor/hooks.json")).unwrap();
    assert_eq!(cursor["version"], 1);
    assert_eq!(
        cursor["hooks"]["beforeSubmitPrompt"][0]["command"],
        "napl hook cursor prompt"
    );
    let copilot: Value = serde_json::from_str(&rig.file(".github/hooks/napl.json")).unwrap();
    assert_eq!(
        copilot["hooks"]["agentStop"][0]["command"],
        "napl hook copilot stop"
    );
    assert_eq!(
        copilot["hooks"]["preToolUse"][0]["bash"],
        "command -v napl >/dev/null 2>&1 || exit 0; napl hook copilot pre-tool"
    );
    let codex: Value = serde_json::from_str(&rig.file(".codex/hooks.json")).unwrap();
    assert_eq!(
        codex["hooks"]["Stop"][0]["hooks"][0]["command"],
        "napl hook codex stop"
    );
    let toml = rig.file(".codex/config.toml");
    assert!(
        toml.contains("[mcp_servers.docs]") && toml.contains("[mcp_servers.napl]"),
        "{toml}"
    );
    assert!(rig
        .file("AGENTS.md")
        .starts_with("# House rules\n\n<!-- napl:instructions:begin -->"));
    assert!(rig.file(".cursor/rules/napl.mdc").starts_with("---\n"));
    assert!(rig
        .file(".github/instructions/napl.instructions.md")
        .contains("applyTo: \"**\""));

    let (code, report) = rig.doctor();
    assert_eq!(code, 0, "{report}");
    for name in HARNESS_NAMES {
        assert_eq!(check(&report, &format!("hooks:{name}"))["status"], "pass");
        assert_eq!(check(&report, &format!("mcp:{name}"))["status"], "pass");
    }

    args.push("--remove");
    let (code, out) = rig.run(&args);
    assert_eq!(code, 0, "{out}");
    assert_eq!(rig.footprint(), original);
}

#[test]
fn a_file_that_cannot_be_parsed_is_left_alone_and_named() {
    let rig = Rig::new("install-unparseable");
    let broken = "{ \"mcpServers\": {}, // mine\n}\n";
    rig.put(".mcp.json", broken);
    rig.put(".claude/settings.json", "{\"hooks\": []}\n");

    let (code, out) = rig.run(&["init", "--agent", "claude-code"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["outcome"], "incomplete");
    let skipped: Vec<&str> = out["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert_eq!(skipped, vec![".claude/settings.json", ".mcp.json"]);
    assert_eq!(rig.file(".mcp.json"), broken);
    assert_eq!(rig.file(".claude/settings.json"), "{\"hooks\": []}\n");
    assert!(rig.file(".claude/rules/napl.md").contains("napl_state"));
}

#[cfg(unix)]
#[test]
fn neither_a_symbolic_link_nor_the_install_record_reaches_outside_the_workspace() {
    let rig = Rig::new("install-outside");
    let outside = rig.scratch.root.join("home/.profile");
    write(&outside, "export KEEP=1\n");
    std::os::unix::fs::symlink(&outside, rig.repo.join("AGENTS.md")).unwrap();

    let (code, out) = rig.run(&["init", "--agent", "codex"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["skipped"][0]["path"], "AGENTS.md");
    assert_eq!(
        std::fs::read_to_string(&outside).unwrap(),
        "export KEEP=1\n"
    );

    let record = rig
        .file(".napl/install.json")
        .replace(".codex/hooks.json", "../home/.profile");
    rig.put(".napl/install.json", &record);
    let (code, out) = rig.run(&["init", "--agent", "codex", "--remove"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(
        std::fs::read_to_string(&outside).unwrap(),
        "export KEEP=1\n"
    );
}

#[test]
fn remove_keeps_what_someone_added_after_the_install() {
    let rig = Rig::new("install-edited");
    existing_project(&rig);
    let (code, out) = rig.run(&["init", "--agent", "claude-code"]);
    assert_eq!(code, 0, "{out}");

    let mut settings = rig.file(".claude/settings.json");
    settings = settings.replacen(
        "\"permissions\"",
        "\"model\": \"x\",\n    \"permissions\"",
        1,
    );
    settings = settings.replacen(
        "\"command\": \"napl hook claude-code prompt\",",
        "\"command\": \"echo theirs\"},\n                    {\"type\": \"command\", \"command\": \"napl hook claude-code prompt\",",
        1,
    );
    rig.put(".claude/settings.json", &settings);
    let attributes = format!("{}*.png binary\n", rig.file(".gitattributes"));
    rig.put(".gitattributes", &attributes);

    let (code, out) = rig.run(&["init", "--agent", "claude-code", "--remove"]);
    assert_eq!(code, 0, "{out}");
    let left: Value = serde_json::from_str(&rig.file(".claude/settings.json")).unwrap();
    assert_eq!(left["model"], "x");
    assert_eq!(left["hooks"]["Stop"].as_array().unwrap().len(), 1);
    assert_eq!(left["hooks"]["PreToolUse"], json!([]));
    assert_eq!(
        left["hooks"]["UserPromptSubmit"][0]["hooks"],
        json!([{"type": "command", "command": "echo theirs"}])
    );
    assert!(!rig.file(".claude/settings.json").contains("napl hook"));
    assert_eq!(rig.file(".gitattributes"), "*.md text\n*.png binary\n");
}

#[test]
fn doctor_passes_after_init_and_names_the_fix_when_a_hook_line_is_deleted() {
    let rig = Rig::new("doctor-hooks");
    let (code, out) = rig.run(&["init", "--agent", "claude-code"]);
    assert_eq!(code, 0, "{out}");
    let (code, report) = rig.doctor();
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["outcome"], "healthy");

    let settings = rig.file(".claude/settings.json");
    let without: String = settings
        .lines()
        .filter(|line| !line.contains("napl hook claude-code prompt"))
        .map(|line| format!("{line}\n"))
        .collect();
    assert!(serde_json::from_str::<Value>(&without).is_ok(), "{without}");
    rig.put(".claude/settings.json", &without);

    let (code, report) = rig.doctor();
    assert_eq!(code, 1, "{report}");
    let hooks = check(&report, "hooks:claude-code");
    assert_eq!(hooks["status"], "fail");
    assert_eq!(hooks["detail"], "hooks missing for: prompt");
    assert_eq!(hooks["fix"], "run napl init --agent claude-code");

    let (code, out) = rig.run(&["init", "--agent", "claude-code"]);
    assert_eq!(code, 0, "{out}");
    let (code, report) = rig.doctor();
    assert_eq!(code, 0, "{report}");
}

#[test]
fn doctor_warns_when_the_plugin_and_the_repository_both_register_the_hooks() {
    let rig = Rig::new("doctor-plugin");
    write(
        &rig.scratch.root.join("home/.claude/settings.json"),
        "{\"enabledPlugins\": {\"napl@somewhere\": true}}\n",
    );
    let (code, out) = rig.run(&["init"]);
    assert_eq!(code, 0, "{out}");
    let (code, report) = rig.doctor();
    assert_eq!(code, 0, "{report}");
    assert_eq!(check(&report, "plugin:claude-code")["status"], "note");

    let (code, out) = rig.run(&["init", "--agent", "claude-code"]);
    assert_eq!(code, 0, "{out}");
    let (code, report) = rig.doctor();
    assert_eq!(code, 0, "{report}");
    assert_eq!(check(&report, "plugin:claude-code")["status"], "warn");
}

#[test]
fn the_pin_refuses_store_writes_precommit_and_mcp_and_lets_hooks_through_with_a_gap() {
    let rig = Rig::new("pin");
    let (code, out) = rig.run(&["init"]);
    assert_eq!(code, 0, "{out}");
    rig.put(
        ".napl/requires.json",
        "{\"v\":1,\"napl\":\">=9.0.0\",\"contract\":4}\n",
    );

    for args in [vec!["commit"], vec!["precommit"], vec!["gc", "--apply"]] {
        let (code, refused) = rig.run(&args);
        assert_eq!(code, 24, "{args:?} {refused}");
        assert_eq!(refused["outcome"], "unsupported-version");
        assert_eq!(refused["install"], "npm install -g \"napl-lang@>=9.0.0\"");
        assert!(refused["detail"].as_str().unwrap().contains(">=9.0.0"));
    }
    let (code, status) = rig.run(&["status"]);
    assert_eq!(code, 0, "reading stays open: {status}");
    assert_eq!(status["pin"]["state"], "mismatch");

    let call = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"napl_state\",\"arguments\":{}}}\n";
    let (code, out) = rig.run_with(&["mcp"], call);
    assert_eq!(code, 24, "{out}");
    let replies: Vec<Value> = out
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies[0]["result"]["serverInfo"]["name"], "napl");
    assert_eq!(replies[1]["result"]["isError"], true);
    let refusal = replies[1]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        refusal.contains("npm install -g \"napl-lang@>=9.0.0\""),
        "{refusal}"
    );

    let (code, out) = rig.run_with(
        &["hook", "claude-code", "prompt"],
        "{\"session_id\":\"s\",\"prompt\":\"hello\"}",
    );
    assert_eq!(code, 0, "{out}");
    assert!(rig.data_text().contains("version-skew"));

    rig.put(
        ".napl/requires.json",
        "{\"v\":1,\"napl\":\"^0.1.0\",\"contract\":4}\n",
    );
    let (code, status) = rig.run(&["status"]);
    assert_eq!(code, 0, "{status}");
    assert!(status.get("pin").is_none(), "{status}");
    let (code, _) = rig.run(&["commit"]);
    assert_eq!(code, 0);
}

#[test]
fn the_bug_report_carries_checks_and_gaps_and_no_prompt_text() {
    let rig = Rig::new("bundle");
    let (code, out) = rig.run(&["init", "--agent", "codex"]);
    assert_eq!(code, 0, "{out}");
    let secret = "ZEBRA-PROMPT-TEXT";
    let good = format!("{{\"session_id\":\"sess-ZEBRA\",\"prompt\":\"{secret}\",\"transcript_path\":\"/t/ZEBRA\"}}");
    rig.run_with(&["hook", "codex", "prompt"], &good);
    rig.run_with(
        &["hook", "codex", "prompt"],
        &format!("{{\"prompt\":\"{secret}"),
    );

    let report = rig.scratch.root.join("report.json");
    let (code, out) = rig.run(&["doctor", "--json", "--bundle", report.to_str().unwrap()]);
    assert_eq!(code, 0, "{out}");
    let text = std::fs::read_to_string(&report).unwrap();
    assert!(!text.contains("ZEBRA"), "{text}");
    let home = rig.scratch.root.join("home");
    assert!(!text.contains(home.to_str().unwrap()), "{text}");
    assert!(!text.contains("dev@example.com"), "{text}");
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["events"]["records"], 1);
    assert_eq!(parsed["captureGaps"][0]["reason"], "malformed-payload");
    assert_eq!(parsed["installed"], json!(["codex"]));
    assert_eq!(check(&parsed, "hooks:codex")["status"], "pass");

    let (code, _) = rig.run_with(&["doctor", "--bundle", report.to_str().unwrap()], "");
    assert_eq!(code, 26, "an existing file is never overwritten");
}

#[test]
fn git_hooks_run_napl_and_never_replace_a_hook_that_is_there() {
    let rig = Rig::new("git-hooks");
    let (code, out) = rig.run(&["init", "--git-hooks"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        out["gitHooks"]["written"],
        json!(["pre-commit", "post-commit"])
    );

    rig.put("notes.txt", "a\n");
    assert_eq!(rig.git(&["add", "notes.txt"]).0, 0);
    let (code, log) = rig.git(&["commit", "-qm", "notes"]);
    assert_eq!(code, 0, "{log}");

    rig.put(".napl/policy.json", "{\"v\":1,\"mode\":\"auto\"}\n");
    assert_eq!(rig.git(&["add", ".napl/policy.json"]).0, 0);
    let (code, log) = rig.git(&["commit", "-qm", "policy"]);
    assert_ne!(code, 0, "an undecided policy change is refused: {log}");
    assert!(log.contains("policy-changed-undecided"), "{log}");

    let (code, out) = rig.run(&["init", "--git-hooks", "--remove"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        out["gitHooks"]["removed"],
        json!(["pre-commit", "post-commit"])
    );
    assert!(!rig.repo.join(".git/hooks/pre-commit").exists());

    rig.put(".git/hooks/pre-commit", "#!/bin/sh\necho mine\n");
    let (code, out) = rig.run(&["init", "--git-hooks"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(rig.file(".git/hooks/pre-commit"), "#!/bin/sh\necho mine\n");
    assert_eq!(out["gitHooks"]["written"], json!(["post-commit"]));
    assert!(out["gitHooks"]["existing"][0]["snippet"]
        .as_str()
        .unwrap()
        .contains("napl precommit"));
}

#[test]
fn a_hook_manager_gets_a_snippet_and_napl_writes_no_hook() {
    for (label, file, contents, named) in [
        ("husky", ".husky/pre-commit", "npm test\n", "husky"),
        ("lefthook", "lefthook.yml", "pre-commit: {}\n", "lefthook"),
        (
            "pre-commit",
            ".pre-commit-config.yaml",
            "repos: []\n",
            "pre-commit",
        ),
        (
            "hooks-path",
            ".git/config",
            "[core]\n\thooksPath = githooks\n",
            "core.hooksPath",
        ),
    ] {
        let rig = Rig::new(&format!("manager-{label}"));
        rig.put(file, contents);
        let (code, out) = rig.run(&["init", "--git-hooks"]);
        assert_eq!(code, 0, "{out}");
        assert!(
            out["gitHooks"]["manager"]
                .as_str()
                .unwrap()
                .starts_with(named),
            "{out}"
        );
        assert!(out["gitHooks"]["snippet"]
            .as_str()
            .unwrap()
            .contains("napl precommit"));
        assert_eq!(out["gitHooks"]["written"], json!([]));
        assert!(!rig.repo.join(".git/hooks/pre-commit").exists());
        assert_eq!(rig.file(file), contents);
    }
}

#[test]
fn a_workspace_below_the_repository_root_keeps_its_git_hooks_pointed_at_it() {
    let rig = Rig::new("git-hooks-nested");
    let nested = rig.repo.join("tools/spec");
    std::fs::create_dir_all(&nested).unwrap();
    let out = rig
        .command(BIN, &nested)
        .args(["init", "--git-hooks"])
        .output()
        .unwrap();
    assert!(out.status.success());
    write(&nested.join(".napl/policy.json"), "{\"v\":1}\n");
    assert_eq!(rig.git(&["add", "tools/spec/.napl/policy.json"]).0, 0);
    let (code, log) = rig.git(&["commit", "-qm", "policy"]);
    assert_ne!(code, 0, "{log}");
    assert!(log.contains("policy-changed-undecided"), "{log}");
}

#[test]
fn a_shipped_snippet_names_the_same_hooks_the_installer_writes() {
    let rig = Rig::new("plugin-parity");
    let (code, out) = rig.run(&["init", "--agent", "claude-code", "--agent", "codex"]);
    assert_eq!(code, 0, "{out}");
    let plugins = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
    let shipped = |path: &str| -> Value {
        serde_json::from_str(&std::fs::read_to_string(plugins.join(path)).unwrap()).unwrap()
    };
    let installed = |path: &str| -> Value { serde_json::from_str(&rig.file(path)).unwrap() };
    assert_eq!(
        shipped("claude-code/hooks/hooks.json")["hooks"],
        installed(".claude/settings.json")["hooks"]
    );
    assert_eq!(shipped("codex/hooks.json"), installed(".codex/hooks.json"));
    assert_eq!(
        shipped("claude-code/.mcp.json")["mcpServers"]["napl"],
        installed(".mcp.json")["mcpServers"]["napl"]
    );
    let snippet = std::fs::read_to_string(plugins.join("codex/config.toml")).unwrap();
    assert_eq!(snippet, rig.file(".codex/config.toml"));
    let managed = std::fs::read_to_string(plugins.join("codex/requirements.toml")).unwrap();
    for event in [
        "session-start",
        "prompt",
        "pre-tool",
        "post-tool",
        "subagent-start",
        "subagent-stop",
        "stop",
        "session-end",
    ] {
        assert!(
            managed.contains(&format!("napl hook codex {event}\"")),
            "{event}"
        );
    }
}
