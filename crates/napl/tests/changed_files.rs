use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use napl::event_store::{layout, snapshot};
use serde_json::{json, Value};

const NAPL: &str = env!("CARGO_BIN_EXE_napl");
const PRICING: &str = "---\nmodule: pricing\nkind: anchored\ncovers: [\"app/**/*.py\"]\n---\n\n# Totals\n\nThe total of a cart is the sum of its item prices.\n\n# Discounts\n\nA discount takes a percentage off an amount.\n";
const CART: &str = "def total(items):\n    return sum(price for _, price in items)\n\n\ndef discount(amount, percent):\n    return amount - amount * percent / 100\n";

struct Rig {
    root: PathBuf,
    project: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Rig {
    fn new(label: &str) -> Rig {
        let root =
            std::env::temp_dir().join(format!("napl-changed-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let project = root.join("project");
        std::fs::create_dir_all(project.join(".napl")).unwrap();
        std::fs::create_dir_all(project.join("app")).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::write(project.join("pricing.napl"), PRICING).unwrap();
        std::fs::write(project.join(".gitignore"), "*.log\nbuild/\n").unwrap();
        std::fs::write(project.join("app/cart.py"), CART).unwrap();
        Rig { root, project }
    }

    fn output(&self, args: &[&str], input: &str) -> std::process::Output {
        let mut child = Command::new(NAPL)
            .args(args)
            .current_dir(&self.project)
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_DATA_HOME", self.root.join("xdg"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn run(&self, args: &[&str], input: &str) -> String {
        let output = self.output(args, input);
        assert!(
            output.status.success(),
            "{args:?}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn hook(&self, session: &str, event: &str, extra: Value) -> Option<Value> {
        let mut payload = json!({"session_id": session, "cwd": self.project});
        for (key, value) in extra.as_object().into_iter().flatten() {
            payload[key] = value.clone();
        }
        let output = self.run(&["hook", "claude-code", event], &payload.to_string());
        (!output.is_empty()).then(|| serde_json::from_str(&output).unwrap())
    }

    fn prompt(&self, session: &str, turn: &str, text: &str) -> String {
        let reply = self.hook(
            session,
            "prompt",
            json!({"prompt_id": turn, "prompt": text}),
        );
        reply.unwrap()["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .split_once("this prompt is event ")
            .and_then(|(_, rest)| rest.get(..26))
            .unwrap()
            .to_string()
    }

    fn tool(&self, name: &str, arguments: Value) -> Value {
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
        let output = self.run(&["mcp"], &format!("{line}\n"));
        let reply: Value = serde_json::from_str(&output).unwrap();
        reply["result"]["structuredContent"].clone()
    }

    fn edited(&self, id: &str) -> Vec<String> {
        let state = self.tool("napl_state", json!({}));
        let events = state["undispositioned"].as_array().unwrap();
        let event = events
            .iter()
            .find(|event| event["promptEventId"] == json!(id))
            .unwrap_or_else(|| panic!("{id} is not listed: {state}"));
        let mut paths: Vec<String> = event["editedPaths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|path| path.as_str().unwrap().to_string())
            .collect();
        paths.sort();
        paths
    }

    fn shell(&self, path: &str, content: &str) {
        let file = self.project.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, content).unwrap();
    }

    fn data(&self) -> PathBuf {
        let project = std::fs::canonicalize(&self.project).unwrap();
        layout::workspace_dir(&self.root.join("xdg"), &layout::workspace_id(&project))
    }

    fn snapshots(&self) -> Vec<PathBuf> {
        let dir = self.data().join(snapshot::SNAPSHOTS);
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().path())
            .collect()
    }
}

#[test]
fn a_shell_edit_is_in_edited_paths_and_in_the_unclaimed_lines_of_the_proposal() {
    let rig = Rig::new("shell");
    rig.run(&["add", "--module", "pricing"], "");
    rig.run(&["commit"], "");

    rig.shell("app/sub/.gitignore", "*.cache\n");
    let id = rig.prompt("s1", "t1", "Discounts never go negative");
    rig.shell(
        "app/cart.py",
        &CART.replace(
            "return amount - amount * percent / 100",
            "return max(0, amount - amount * percent / 100)",
        ),
    );
    rig.shell("debug.log", "ignored by git\n");
    rig.shell("build/out.py", "ignored = True\n");
    rig.shell("app/sub/run.cache", "ignored below\n");
    rig.shell("other/.napl/HEAD", "");
    rig.shell("other/theirs.py", "another_workspace = True\n");

    assert_eq!(rig.edited(&id), ["app/cart.py"]);
    for file in rig.snapshots() {
        let stored = std::fs::read_to_string(&file).unwrap();
        assert!(!stored.contains("return sum"), "{stored}");
    }
    let answer = rig.tool(
        "napl_propose",
        json!({"promptEventIds": [id], "disposition": "amended", "module": "pricing",
            "ops": [{"op": "add-sentence", "section": "discounts", "text": "A discount never goes below zero."}]}),
    );
    assert_eq!(
        answer["unclaimed"],
        json!([{"path": "app/cart.py", "lines": [6, 6]}]),
        "{answer}"
    );

    let later = rig.prompt("s1", "t2", "Tidy the cart");
    rig.shell("app/tidy.py", "tidy = True\n");
    let blocked = rig.hook("s1", "stop", json!({"prompt_id": "t2"})).unwrap();
    assert_eq!(blocked["decision"], "block", "{blocked}");
    assert_eq!(
        rig.hook(
            "s1",
            "stop",
            json!({"prompt_id": "t2", "stop_hook_active": true})
        ),
        None
    );
    rig.shell("app/by_hand.py", "after = 'the turn'\n");
    assert_eq!(rig.edited(&later), ["app/tidy.py"]);
}

#[test]
fn a_change_is_listed_for_every_session_and_every_turn_that_could_have_made_it() {
    let rig = Rig::new("sessions");
    let one = rig.prompt("s1", "a1", "Change the cart");
    let two = rig.prompt("s2", "b1", "Add shipping");
    rig.shell("app/shared.py", "shared = 1\n");
    assert_eq!(rig.edited(&one), ["app/shared.py"]);
    assert_eq!(rig.edited(&two), ["app/shared.py"]);
    assert!(rig.hook("s2", "stop", json!({"prompt_id": "b1"})).is_some());

    let waiting = json!({"prompt_id": "a1", "stop_hook_active": true,
        "background_tasks": [{"id": "task-1", "type": "shell", "status": "running"}]});
    assert_eq!(rig.hook("s1", "stop", waiting), None);
    rig.shell("app/background.py", "built = True\n");
    let notice = "<task-notification>\n<task-id>task-1</task-id>\n</task-notification>";
    let quiet = json!({"prompt_id": "a2", "prompt": notice});
    assert_eq!(rig.hook("s1", "prompt", quiet), None);
    std::fs::remove_file(rig.project.join("app/cart.py")).unwrap();
    assert!(rig.hook("s1", "stop", json!({"prompt_id": "a2"})).is_none());

    assert_eq!(
        rig.edited(&one),
        ["app/background.py", "app/cart.py", "app/shared.py"]
    );

    rig.prompt("s3", "c1", "Never stopped");
    let aged = SystemTime::now() - Duration::from_secs(91 * 24 * 60 * 60);
    for file in rig.snapshots() {
        std::fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(aged)
            .unwrap();
    }
    assert!(!rig.snapshots().is_empty());
    rig.hook("s4", "session-start", json!({}));
    assert!(rig.snapshots().is_empty(), "{:?}", rig.snapshots());
}

#[test]
fn an_unwritable_data_directory_still_exits_zero_and_the_response_says_so() {
    let rig = Rig::new("unwritable");
    std::fs::create_dir_all(rig.root.join("xdg")).unwrap();
    std::fs::write(rig.root.join("xdg/napl"), "a file where the store goes").unwrap();

    for (event, said) in [
        ("session-start", "napl is not recording prompts here"),
        ("prompt", "napl did not record this prompt"),
    ] {
        let reply = rig
            .hook("s1", event, json!({"prompt": "Add shipping"}))
            .unwrap();
        for field in [
            &reply["hookSpecificOutput"]["additionalContext"],
            &reply["systemMessage"],
        ] {
            assert!(field.as_str().unwrap().contains(said), "{reply}");
        }
    }
    let stopped = rig.hook("s1", "stop", json!({})).unwrap();
    assert!(stopped["systemMessage"]
        .as_str()
        .unwrap()
        .contains("napl did not record this turn"));
    assert!(stopped.get("decision").is_none(), "{stopped}");
    assert_eq!(rig.hook("s1", "post-tool", json!({})), None);

    std::fs::remove_file(rig.root.join("xdg/napl")).unwrap();
    rig.prompt("s1", "t1", "Add shipping");
    let segments = layout::segments_dir(&rig.data());
    let recorded = std::fs::read_dir(&segments).unwrap().count();
    let allow = |mode| {
        std::fs::set_permissions(&segments, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(0o300);
    let reply = rig.hook("s1", "prompt", json!({"prompt": "Add tax"}));
    allow(0o700);
    assert!(reply.unwrap()["systemMessage"]
        .as_str()
        .unwrap()
        .contains("napl did not record this prompt"));
    assert_eq!(std::fs::read_dir(&segments).unwrap().count(), recorded);
}

#[test]
fn a_workspace_past_the_file_cap_records_a_gap_and_no_snapshot() {
    let rig = Rig::new("cap");
    let bulk = rig.project.join("bulk");
    std::fs::create_dir_all(&bulk).unwrap();
    for number in 0..=snapshot::FILE_CAP {
        std::fs::File::create(bulk.join(format!("{number}"))).unwrap();
    }

    let id = rig.prompt("s1", "t1", "Change the cart");

    let status: Value = serde_json::from_str(&rig.run(&["status"], "")).unwrap();
    let gaps = status["captureGaps"].as_array().unwrap();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!(gaps[0]["reason"], snapshot::TOO_LARGE_GAP);
    assert!(gaps[0]["detail"].as_str().unwrap().ends_with(&id));
    assert!(rig.snapshots().is_empty());
}
