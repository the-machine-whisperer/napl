mod common;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use common::{scratch, write, Scratch};

const BIN: &str = env!("CARGO_BIN_EXE_napl");

const BUILD: &str = "cargo install --locked --force --git https://github.com/conciv-dev/napl napl";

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
        let written = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        let refused_unread = |err: &std::io::Error| err.kind() == std::io::ErrorKind::BrokenPipe;
        assert!(
            written.as_ref().err().is_none_or(refused_unread),
            "{written:?}"
        );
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
        let command = format!("napl hook claude-code {event}; exit 0");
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
    assert_eq!(pin, json!({"v": 1, "napl": "^0.1.0", "contract": 5}));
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
        "napl hook cursor prompt; exit 0"
    );
    let copilot: Value = serde_json::from_str(&rig.file(".github/hooks/napl.json")).unwrap();
    assert_eq!(
        copilot["hooks"]["agentStop"][0]["command"],
        "napl hook copilot stop; exit 0"
    );
    assert_eq!(
        copilot["hooks"]["preToolUse"][0]["bash"],
        "command -v napl >/dev/null 2>&1 || exit 0; napl hook copilot pre-tool; exit 0"
    );
    let codex: Value = serde_json::from_str(&rig.file(".codex/hooks.json")).unwrap();
    assert_eq!(
        codex["hooks"]["Stop"][0]["hooks"][0]["command"],
        "napl hook codex stop || exit 0"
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
        "\"command\": \"napl hook claude-code prompt; exit 0\",",
        "\"command\": \"echo theirs\"},\n                    {\"type\": \"command\", \"command\": \"napl hook claude-code prompt; exit 0\",",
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
        "{\"v\":1,\"napl\":\">=9.0.0\",\"contract\":5}\n",
    );

    for args in [vec!["commit"], vec!["precommit"], vec!["gc", "--apply"]] {
        let (code, refused) = rig.run(&args);
        assert_eq!(code, 24, "{args:?} {refused}");
        assert_eq!(refused["outcome"], "unsupported-version");
        assert_eq!(refused["install"], BUILD);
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
        refusal.contains(BUILD) && !refusal.contains("npm"),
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
        "{\"v\":1,\"napl\":\"^0.1.0\",\"contract\":5}\n",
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
fn a_hook_manager_is_incomplete_until_its_hooks_reach_napl() {
    for (label, file, contents, named, launcher) in [
        ("husky", ".husky/pre-commit", "npm test\n", "husky", None),
        (
            "lefthook",
            "lefthook.yml",
            "",
            "lefthook",
            Some("lefthook run"),
        ),
        (
            "pre-commit",
            ".pre-commit-config.yaml",
            "repos:\n",
            "pre-commit",
            Some("python -m pre_commit hook-impl --hook-type"),
        ),
    ] {
        let rig = Rig::new(&format!("manager-{label}"));
        rig.put(file, contents);
        let (code, out) = rig.run(&["init", "--git-hooks"]);
        assert_eq!(code, 1, "{out}");
        assert_eq!(out["outcome"], "incomplete");
        assert!(
            out["gitHooks"]["manager"]
                .as_str()
                .unwrap()
                .starts_with(named),
            "{out}"
        );
        let snippet = out["gitHooks"]["snippet"].as_str().unwrap().to_string();
        assert!(snippet.contains("napl precommit"));
        assert_eq!(out["gitHooks"]["written"], json!([]));
        assert!(!rig.repo.join(".git/hooks/pre-commit").exists());
        assert_eq!(rig.file(file), contents);
        let (_, report) = rig.doctor();
        assert_eq!(check(&report, "git-hooks")["status"], "note", "{report}");

        let Some(launcher) = launcher else {
            continue;
        };
        let (_, added) = snippet.split_once('\n').unwrap();
        rig.put(file, &format!("{contents}{added}"));
        let (code, out) = rig.run(&["init", "--git-hooks"]);
        assert_eq!(code, 1, "the manager's hooks are not installed yet: {out}");
        let (_, report) = rig.doctor();
        assert_eq!(check(&report, "git-hooks")["status"], "warn", "{report}");

        for name in ["pre-commit", "post-commit"] {
            let path = format!(".git/hooks/{name}");
            rig.put(&path, &format!("#!/bin/sh\n# {launcher} {name}\n"));
            assert!(rig
                .command("chmod", &rig.repo)
                .args(["+x", &path])
                .status()
                .unwrap()
                .success());
        }
        let (code, out) = rig.run(&["init", "--git-hooks"]);
        assert_eq!(code, 0, "{out}");
        assert_eq!(out["outcome"], "unchanged");
        let (_, report) = rig.doctor();
        assert_eq!(check(&report, "git-hooks")["status"], "pass", "{report}");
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
            managed.contains(&format!("napl hook codex {event} || exit 0\"")),
            "{event}"
        );
    }
}

fn set_hooks_path(rig: &Rig, value: &str) {
    assert_eq!(rig.git(&["config", "core.hooksPath", value]).0, 0);
}

fn refused_policy_commit(rig: &Rig) -> String {
    rig.put(".napl/policy.json", "{\"v\":1,\"mode\":\"auto\"}\n");
    assert_eq!(rig.git(&["add", ".napl/policy.json"]).0, 0);
    let (code, log) = rig.git(&["commit", "-qm", "policy"]);
    assert_ne!(code, 0, "{log}");
    log
}

#[test]
fn git_hooks_follow_a_hooks_path_inside_the_repository_and_say_so_when_they_cannot() {
    let rig = Rig::new("hooks-path-inside");
    set_hooks_path(&rig, ".githooks");
    let (code, out) = rig.run(&["init", "--git-hooks"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["outcome"], "installed");
    assert_eq!(
        out["gitHooks"]["written"],
        json!(["pre-commit", "post-commit"])
    );
    assert!(!rig.repo.join(".git/hooks/pre-commit").exists());
    assert!(refused_policy_commit(&rig).contains("policy-changed-undecided"));
    let (_, report) = rig.doctor();
    assert_eq!(check(&report, "git-hooks")["status"], "pass", "{report}");

    set_hooks_path(&rig, "elsewhere");
    let (_, report) = rig.doctor();
    assert_eq!(check(&report, "git-hooks")["status"], "note", "{report}");

    set_hooks_path(&rig, ".githooks");
    let (code, out) = rig.run(&["init", "--git-hooks", "--remove"]);
    assert_eq!(code, 0, "{out}");
    assert!(!rig.repo.join(".githooks/pre-commit").exists());

    let outside = rig.scratch.root.join("home/global-hooks");
    set_hooks_path(&rig, outside.to_str().unwrap());
    let (code, out) = rig.run(&["init", "--git-hooks"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["outcome"], "incomplete");
    assert_eq!(out["gitHooks"]["written"], json!([]));
    assert!(out["gitHooks"]["snippet"]
        .as_str()
        .unwrap()
        .contains("napl precommit"));
    assert!(!outside.exists());

    set_hooks_path(&rig, ".githooks");
    rig.put(".githooks/pre-commit", "#!/bin/sh\necho mine\n");
    let (code, out) = rig.run(&["init", "--git-hooks"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["outcome"], "incomplete");
    assert!(out["gitHooks"]["existing"][0]["snippet"]
        .as_str()
        .unwrap()
        .contains("napl precommit"));
}

#[test]
fn a_hook_manager_on_a_hooks_path_is_complete_only_once_git_reaches_napl() {
    let rig = Rig::new("hooks-path-husky");
    set_hooks_path(&rig, ".husky/_");
    for name in ["pre-commit", "post-commit"] {
        rig.put(&format!(".husky/_/{name}"), "#!/bin/sh\n");
        rig.put(&format!(".husky/{name}"), "npm test\n");
        assert_eq!(
            rig.command("chmod", &rig.repo)
                .args(["+x", &format!(".husky/_/{name}")])
                .status()
                .unwrap()
                .code(),
            Some(0)
        );
    }
    let (code, out) = rig.run(&["init", "--git-hooks"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["outcome"], "incomplete");
    assert!(out["gitHooks"]["snippet"]
        .as_str()
        .unwrap()
        .starts_with("add to .husky/pre-commit:"));

    rig.put(".husky/pre-commit", "napl precommit\n");
    rig.put(".husky/post-commit", "napl postcommit\n");
    let (code, out) = rig.run(&["init", "--git-hooks"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["outcome"], "unchanged");
    let (_, report) = rig.doctor();
    assert_eq!(check(&report, "git-hooks")["status"], "pass", "{report}");

    assert_eq!(rig.git(&["config", "--unset", "core.hooksPath"]).0, 0);
    let (code, out) = rig.run(&["init", "--git-hooks"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["outcome"], "incomplete");
    let (_, report) = rig.doctor();
    assert_eq!(check(&report, "git-hooks")["status"], "warn", "{report}");
}

#[test]
fn doctor_reads_disable_all_hooks_in_the_user_settings() {
    let rig = Rig::new("doctor-user-disabled");
    let (code, out) = rig.run(&["init", "--agent", "claude-code"]);
    assert_eq!(code, 0, "{out}");
    write(
        &rig.scratch.root.join("home/.claude/settings.json"),
        "{\"disableAllHooks\": true}\n",
    );
    let (code, report) = rig.doctor();
    assert_eq!(code, 1, "{report}");
    let hooks = check(&report, "hooks:claude-code");
    assert_eq!(hooks["status"], "fail");
    assert!(hooks["detail"]
        .as_str()
        .unwrap()
        .ends_with("home/.claude/settings.json sets disableAllHooks"));

    rig.put(
        ".claude/settings.local.json",
        "{\"disableAllHooks\": false}\n",
    );
    let (code, report) = rig.doctor();
    assert_eq!(code, 0, "{report}");
}

fn commands(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) if text.contains("napl hook ") => out.push(text.clone()),
        Value::Array(items) => items.iter().for_each(|item| commands(item, out)),
        Value::Object(members) => members
            .iter()
            .filter(|(key, _)| key.as_str() != "powershell")
            .for_each(|(_, item)| commands(item, out)),
        _ => {}
    }
}

#[cfg(unix)]
#[test]
fn an_installed_hook_lets_the_action_proceed_and_a_second_init_upgrades_old_entries() {
    let rig = Rig::new("fail-open");
    let stub = rig.scratch.root.join("stub");
    write(&stub.join("napl"), "#!/bin/sh\nexit 2\n");
    assert_eq!(
        rig.command("chmod", &rig.repo)
            .arg("+x")
            .arg(stub.join("napl"))
            .status()
            .unwrap()
            .code(),
        Some(0)
    );
    let files = [
        ".claude/settings.json",
        ".codex/hooks.json",
        ".cursor/hooks.json",
        ".github/hooks/napl.json",
    ];
    let mut args = vec!["init"];
    for name in HARNESS_NAMES {
        args.extend(["--agent", name]);
    }
    let (code, out) = rig.run(&args);
    assert_eq!(code, 0, "{out}");
    let current: Vec<String> = files.iter().map(|file| rig.file(file)).collect();
    for text in &current {
        let mut found = Vec::new();
        commands(&serde_json::from_str(text).unwrap(), &mut found);
        assert_eq!(found.len(), 8, "{text}");
        for command in found {
            for path in [format!("{}:/usr/bin:/bin", stub.display()), String::new()] {
                let status = rig
                    .command("/bin/sh", &rig.repo)
                    .env("PATH", path)
                    .args(["-c", &command])
                    .stderr(Stdio::null())
                    .status()
                    .unwrap();
                assert_eq!(status.code(), Some(0), "{command}");
            }
        }
    }

    for (file, text) in files.iter().zip(&current) {
        rig.put(
            file,
            &text
                .replace("; exit 0\"", "\"")
                .replace(" || exit 0\"", "\"")
                .replace("; exit 0 }", " }")
                .replace("}; exit 0\"", "}\""),
        );
    }
    let (_, report) = rig.doctor();
    for name in HARNESS_NAMES {
        let hooks = check(&report, &format!("hooks:{name}"));
        assert_eq!(hooks["status"], "warn", "{report}");
        assert_eq!(hooks["fix"], format!("run napl init --agent {name}"));
    }
    let (code, out) = rig.run(&args);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["outcome"], "installed");
    for (file, text) in files.iter().zip(&current) {
        assert_eq!(&rig.file(file), text, "{file}");
    }
    let (_, report) = rig.doctor();
    for name in HARNESS_NAMES {
        assert_eq!(check(&report, &format!("hooks:{name}"))["status"], "pass");
    }
}

#[test]
fn every_install_advice_points_to_building_from_source() {
    let rig = Rig::new("source-build");
    let (code, out) = rig.run(&["init"]);
    assert_eq!(code, 0, "{out}");
    rig.put(
        ".napl/requires.json",
        "{\"v\":1,\"napl\":\">=9.0.0\",\"contract\":5}\n",
    );
    let out = rig
        .command(BIN, &rig.repo)
        .env("PATH", "/usr/bin:/bin")
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(check(&report, "pin")["fix"], BUILD);
    assert!(check(&report, "install")["fix"]
        .as_str()
        .unwrap()
        .contains("cargo install --locked --force --git https://github.com/conciv-dev/napl napl"));
    assert!(!report.to_string().contains("npm"), "{report}");
}

fn listed_names(rig: &Rig) -> Vec<String> {
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}});
    let (code, out) = rig.run_with(&["mcp"], &format!("{request}\n"));
    assert_eq!(code, 0, "{out}");
    let reply: Value = serde_json::from_str(out.lines().next().unwrap()).unwrap();
    let tools = reply["result"]["tools"].as_array().unwrap();
    let mut names = Vec::new();
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        names.push(name.to_string());
        if !["napl_state", "napl_propose"].contains(&name) {
            continue;
        }
        let properties = tool["inputSchema"]["properties"].as_object().unwrap();
        names.extend(properties.keys().cloned());
        let dispositions = properties
            .get("disposition")
            .and_then(|schema| schema["enum"].as_array());
        names.extend(
            dispositions
                .into_iter()
                .flatten()
                .map(|one| one.as_str().unwrap().to_string()),
        );
    }
    names
}

#[test]
fn every_harness_is_told_each_tool_argument_and_disposition_as_the_server_spells_them() {
    let rig = Rig::new("instructions-names");
    for harness in HARNESS_NAMES {
        let (code, report) = rig.run(&["init", "--agent", harness]);
        assert_eq!(code, 0, "{report}");
    }
    let names = listed_names(&rig);
    assert!(names.len() > 20, "{names:?}");
    for path in [
        ".claude/rules/napl.md",
        "AGENTS.md",
        ".cursor/rules/napl.mdc",
        ".github/instructions/napl.instructions.md",
    ] {
        let text = rig.file(path);
        let missing: Vec<&String> = names
            .iter()
            .filter(|name| !text.contains(&format!("`{name}`")))
            .collect();
        assert!(missing.is_empty(), "{path} leaves out {missing:?}");
    }
}

#[test]
fn init_replaces_an_earlier_napl_block_and_keeps_one_edited_by_hand() {
    let rig = Rig::new("install-codex-block");
    rig.put("AGENTS.md", "# House rules\n");
    let install = ["init", "--agent", "codex"];
    let (code, out) = rig.run(&install);
    assert_eq!(code, 0, "{out}");
    let current = rig.file("AGENTS.md");
    let heading = "## napl keeps this project's requirements";
    let earlier = |text: &str| text.replacen(heading, "## napl, as an earlier build said it", 1);
    let mut record: Value = serde_json::from_str(&rig.file(".napl/install.json")).unwrap();
    let segment = record["harnesses"]["codex"]["AGENTS.md"]["text"][0]
        .as_str()
        .map(earlier)
        .unwrap();
    record["harnesses"]["codex"]["AGENTS.md"]["text"][0] = json!(segment);
    rig.put(".napl/install.json", &record.to_string());
    let around = |block: &str| {
        format!(
            "{}\nMine, after the block.\r\n",
            block.replace("# House", "# Our")
        )
    };
    rig.put("AGENTS.md", &around(&earlier(&current)));

    let (code, out) = rig.run(&install);
    assert_eq!(
        (code, out["outcome"].as_str()),
        (0, Some("installed")),
        "{out}"
    );
    assert_eq!(rig.file("AGENTS.md"), around(&current));
    let (_, again) = rig.run(&install);
    assert_eq!(again["outcome"], "unchanged", "{again}");
    assert_eq!(again["kept"], json!([]));

    let edited = around(&current).replacen(heading, "## our own heading", 1);
    rig.put("AGENTS.md", &edited);
    let (code, out) = rig.run(&install);
    assert_eq!(
        (code, out["outcome"].as_str()),
        (0, Some("unchanged")),
        "{out}"
    );
    assert_eq!(out["kept"][0]["path"], "AGENTS.md");
    let reason = out["kept"][0]["reason"].as_str().unwrap();
    assert!(
        reason.contains("run napl init --agent codex again"),
        "{reason}"
    );
    assert_eq!(rig.file("AGENTS.md"), edited);

    rig.put("AGENTS.md", &around(&current));
    let (code, out) = rig.run(&["init", "--agent", "codex", "--remove"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        rig.file("AGENTS.md"),
        "# Our rules\n\nMine, after the block.\r\n"
    );
}

#[cfg(unix)]
struct Script {
    scratch: Scratch,
    bin: PathBuf,
    prefix: PathBuf,
}

#[cfg(unix)]
impl Script {
    fn new(label: &str) -> Script {
        let scratch = scratch(label);
        let bin = scratch.root.join("bin");
        let prefix = scratch.root.join("prefix");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&prefix).unwrap();
        Script {
            scratch,
            bin,
            prefix,
        }
    }

    fn tool(&self, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let path = self.bin.join(name);
        write(&path, &format!("#!/bin/sh\n{body}"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn older(&self) {
        write(&self.prefix.join("napl"), "older napl\n");
        write(&self.prefix.join("napl-sync"), "older napl-sync\n");
    }

    fn installed(&self) -> BTreeMap<String, String> {
        std::fs::read_dir(&self.prefix)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    std::fs::read_to_string(entry.path()).unwrap_or_default(),
                )
            })
            .collect()
    }

    fn run(&self, path: &str, envs: &[(&str, &str)]) -> (bool, String) {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh");
        let output = Command::new("/bin/sh")
            .arg(script)
            .env_remove("NAPL_LOCAL_ASSET")
            .env_remove("NAPL_VERSION")
            .env("PATH", path)
            .env("NAPL_INSTALL", &self.prefix)
            .env("FAKE_LOG", self.scratch.root.join("urls"))
            .envs(envs.iter().copied())
            .output()
            .unwrap();
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    fn path(&self) -> String {
        format!("{}:{}", self.bin.display(), std::env::var("PATH").unwrap())
    }

    fn urls(&self) -> Vec<String> {
        std::fs::read_to_string(self.scratch.root.join("urls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

#[cfg(unix)]
fn pair(napl: &str, sync: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("napl".to_owned(), napl.to_owned()),
        ("napl-sync".to_owned(), sync.to_owned()),
    ])
}

#[cfg(unix)]
const CURL: &str = r#"out=''; url=''; ask=''
while [ $# -gt 0 ]; do
  case "$1" in -o) out="$2"; shift ;; -w) ask=1; shift ;; https://*) url="$1" ;; esac
  shift
done
if [ -n "$ask" ]; then printf 'https://github.com/conciv-dev/napl/releases/tag/v9.9.9'; exit 0; fi
printf '%s\n' "$url" >>"$FAKE_LOG"
case "$url" in */napl-sync-*) [ -z "${FAIL_SYNC:-}" ] || exit 22 ;; esac
printf 'new %s' "${url##*/}" >"$out"
"#;

#[cfg(unix)]
#[test]
fn install_sh_installs_both_local_assets_or_leaves_the_install_as_it_was() {
    let rig = Script::new("install-sh-local");
    let assets = rig.scratch.root.join("assets");
    let asset = assets.join("napl-x86_64-unknown-linux-gnu");
    let sync = assets.join("napl-sync-x86_64-unknown-linux-gnu");
    write(&asset, "new napl\n");
    write(&sync, "new napl-sync\n");
    let local = [("NAPL_LOCAL_ASSET", asset.to_str().unwrap())];

    let (ok, log) = rig.run(&rig.path(), &local);
    assert!(ok, "{log}");
    assert_eq!(rig.installed(), pair("new napl\n", "new napl-sync\n"));

    rig.older();
    std::fs::remove_file(&sync).unwrap();
    let (ok, log) = rig.run(&rig.path(), &local);
    assert!(!ok && log.contains("nothing was installed"), "{log}");
    assert_eq!(rig.installed(), pair("older napl\n", "older napl-sync\n"));
}

#[cfg(unix)]
#[test]
fn install_sh_takes_both_downloads_from_one_release_or_changes_nothing() {
    let rig = Script::new("install-sh-download");
    rig.tool("curl", CURL);
    rig.older();

    let (ok, log) = rig.run(&rig.path(), &[("FAIL_SYNC", "1")]);
    assert!(!ok && log.contains("nothing was installed"), "{log}");
    assert_eq!(rig.installed(), pair("older napl\n", "older napl-sync\n"));

    rig.tool(
        "mv",
        "for last; do :; done\ncase \"$last\" in */napl-sync) exit 1 ;; esac\nexec /bin/mv \"$@\"\n",
    );
    let (ok, log) = rig.run(&rig.path(), &[]);
    assert!(!ok && log.contains("napl was put back"), "{log}");
    assert_eq!(rig.installed(), pair("older napl\n", "older napl-sync\n"));

    std::fs::remove_file(rig.bin.join("mv")).unwrap();
    let (ok, log) = rig.run(&rig.path(), &[]);
    assert!(ok, "{log}");
    let installed = rig.installed();
    assert_eq!(installed.len(), 2, "{installed:?}");
    assert!(installed["napl"].starts_with("new napl-"), "{installed:?}");
    assert!(
        installed["napl-sync"].starts_with("new napl-sync-"),
        "{installed:?}"
    );
    assert!(
        rig.urls()
            .iter()
            .all(|url| url.contains("/releases/download/v9.9.9/")),
        "{:?}",
        rig.urls()
    );
}

#[cfg(unix)]
#[test]
fn install_sh_finds_the_latest_release_with_wget_alone() {
    let rig = Script::new("install-sh-wget");
    for name in [
        "basename", "chmod", "cp", "dirname", "grep", "mkdir", "mktemp", "mv", "rm", "tail", "tr",
        "uname",
    ] {
        let found = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
            .unwrap();
        std::os::unix::fs::symlink(found, rig.bin.join(name)).unwrap();
    }
    rig.tool(
        "wget",
        r#"case "$*" in
*--spider*) echo 'Adding URL: https://github.com/conciv-dev/napl/releases/tag/v9.9.9' >&2 ;;
*) printf '%s\n' "$2" >>"$FAKE_LOG"; printf 'new %s' "${2##*/}" >"$4" ;;
esac
"#,
    );

    let (ok, log) = rig.run(&rig.bin.display().to_string(), &[]);
    assert!(ok, "{log}");
    assert_eq!(rig.installed().len(), 2);
    assert!(
        rig.urls().len() == 2
            && rig
                .urls()
                .iter()
                .all(|url| url.contains("/releases/download/v9.9.9/")),
        "{:?}",
        rig.urls()
    );
}
