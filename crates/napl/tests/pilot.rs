use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use napl::event_store::{layout, record, ulid};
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
        let root = std::env::temp_dir().join(format!("napl-pilot-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let project = root.join("project");
        std::fs::create_dir_all(project.join(".napl")).unwrap();
        std::fs::create_dir_all(project.join("app")).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::write(project.join("pricing.napl"), PRICING).unwrap();
        std::fs::write(project.join("app/cart.py"), CART).unwrap();
        Rig { root, project }
    }

    fn landed(label: &str) -> Rig {
        let rig = Rig::new(label);
        rig.run(&["add", "--module", "pricing"], "");
        rig.run(&["commit"], "");
        rig
    }

    fn output(&self, args: &[&str], input: &str) -> Output {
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

    fn hook(&self, event: &str, extra: Value) -> Option<Value> {
        let mut payload = json!({"session_id": "s1", "cwd": self.project});
        for (key, value) in extra.as_object().into_iter().flatten() {
            payload[key] = value.clone();
        }
        let output = self.run(&["hook", "claude-code", event], &payload.to_string());
        (!output.is_empty()).then(|| serde_json::from_str(&output).unwrap())
    }

    fn prompt(&self, turn: &str, text: &str) -> String {
        let reply = self
            .hook("prompt", json!({"prompt_id": turn, "prompt": text}))
            .unwrap();
        reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .split_once("this prompt is event ")
            .and_then(|(_, rest)| rest.get(..26))
            .unwrap()
            .to_string()
    }

    fn edit(&self, turn: &str, path: &str, from: &str, to: &str) {
        let file = self.project.join(path);
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, text.replace(from, to)).unwrap();
        self.hook(
            "post-tool",
            json!({"prompt_id": turn, "tool_name": "Edit", "tool_input": {"file_path": file}}),
        );
    }

    fn propose(&self, arguments: Value) -> Value {
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "napl_propose", "arguments": arguments}});
        let output = self.run(&["mcp"], &format!("{line}\n"));
        let reply: Value = serde_json::from_str(&output).unwrap();
        reply["result"]["structuredContent"].clone()
    }

    fn status(&self) -> Value {
        serde_json::from_str(&self.run(&["status"], "")).unwrap()
    }

    fn gaps(&self, reason: &str) -> Vec<Value> {
        self.status()["captureGaps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|gap| gap["reason"] == reason)
            .cloned()
            .collect()
    }

    fn proposals(&self) -> Vec<Value> {
        let listed: Value = serde_json::from_str(&self.run(&["proposal", "list"], "")).unwrap();
        listed["proposals"].as_array().unwrap().clone()
    }

    fn data(&self) -> PathBuf {
        let project = std::fs::canonicalize(&self.project).unwrap();
        layout::workspace_dir(&self.root.join("xdg"), &layout::workspace_id(&project))
    }
}

fn now_millis() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

fn seeded(segments: &Path, made: u64, serial: u64, records: &[(&str, Value)], tail: &[u8]) {
    std::fs::create_dir_all(segments).unwrap();
    let mut bytes = Vec::new();
    for (offset, (kind, extra)) in records.iter().enumerate() {
        let id = ulid::encode(
            made + offset as u64,
            u128::from(serial) * 10 + offset as u128,
        );
        let mut value = json!({"v": 1, "kind": kind, "id": id});
        for (key, entry) in extra.as_object().into_iter().flatten() {
            value[key] = entry.clone();
        }
        bytes.extend(record::frame(&value));
    }
    bytes.extend_from_slice(tail);
    let name = format!(
        "{}-2147483646.jsonl",
        ulid::encode(made, u128::from(serial))
    );
    std::fs::write(segments.join(name), bytes).unwrap();
}

fn jsonl_files(segments: &Path) -> usize {
    std::fs::read_dir(segments).unwrap().count()
}

fn add_sentence(section: &str, text: &str) -> Value {
    json!([{"op": "add-sentence", "section": section, "text": text}])
}

fn amended(id: &str, ops: &Value) -> Value {
    json!({"promptEventIds": [id], "disposition": "amended", "module": "pricing", "ops": ops})
}

#[test]
fn a_rationale_is_redacted_before_it_is_stored_and_the_answer_names_the_rules() {
    let rig = Rig::landed("redact");
    std::fs::write(
        rig.project.join(".napl/redact.json"),
        "{\"v\":1,\"deny\":[\"Falcon\"]}",
    )
    .unwrap();
    let id = rig.prompt("t1", "Discounts must not go negative");
    let home = rig.root.join("home");
    let mut arguments = amended(
        &id,
        &add_sentence("discounts", "A discount never goes below zero."),
    );
    arguments["rationale"] = json!(format!(
        "Falcon asks, see bob.smith@site.org, key AKIAIOSFODNN7EXAMPLE, notes in {}/n.txt",
        home.display()
    ));

    let answered = rig.propose(arguments);

    assert_eq!(answered["outcome"], "proposed", "{answered}");
    assert_eq!(
        answered["redacted"],
        json!(["aws-access-key-id", "deny-list", "email", "home-directory"]),
        "{answered}"
    );
    let shown = rig.run(
        &["proposal", "show", answered["proposalId"].as_str().unwrap()],
        "",
    );
    let draft = std::fs::read_to_string(
        rig.data()
            .join("proposals")
            .join(format!("{}.json", answered["proposalId"].as_str().unwrap())),
    )
    .unwrap();
    for text in [answered.to_string(), shown, draft] {
        for secret in ["Falcon", "bob.smith", "AKIA", home.to_str().unwrap()] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
    }
}

#[test]
fn an_unclaimed_change_is_hinted_and_the_repeat_with_claims_replaces_the_draft() {
    let rig = Rig::landed("claims");
    let first = rig.prompt("t1", "A discount must never take the amount below zero");
    rig.edit(
        "t1",
        "app/cart.py",
        "return amount - amount * percent / 100",
        "return max(0, amount - amount * percent / 100)",
    );
    let ops = add_sentence("discounts", "A discount never takes the amount below zero.");

    let hinted = rig.propose(amended(&first, &ops));

    assert_eq!(hinted["outcome"], "proposed", "{hinted}");
    assert_eq!(
        hinted["unclaimed"],
        json!([{"path": "app/cart.py", "lines": [6, 6]}]),
        "{hinted}"
    );
    assert_eq!(
        hinted["attribution"],
        json!([{"sentence": {"promptLines": [15, 15]}, "path": "app/cart.py", "lines": [6, 6]}]),
        "{hinted}"
    );
    assert!(hinted["hint"].as_str().unwrap().contains("replaces"));

    let mut again = amended(&first, &ops);
    again["attribution"] = hinted["attribution"].clone();
    let claimed = rig.propose(again);

    assert_eq!(claimed["outcome"], "proposed", "{claimed}");
    assert!(claimed.get("unclaimed").is_none(), "{claimed}");
    let listed = rig.proposals();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["id"], claimed["proposalId"]);
    assert_ne!(claimed["proposalId"], hinted["proposalId"]);

    let second = rig.prompt("t2", "Totals are rounded to two decimals");
    rig.edit(
        "t2",
        "app/cart.py",
        "return sum(price for _, price in items)",
        "return round(sum(price for _, price in items), 2)",
    );
    let rounded = rig.propose(amended(
        &second,
        &add_sentence("totals", "A total is rounded to two decimals."),
    ));
    assert_eq!(
        rounded["unclaimed"],
        json!([{"path": "app/cart.py", "lines": [2, 2]}]),
        "a pending proposal's claim is not asked for again: {rounded}"
    );
    assert_eq!(rig.proposals().len(), 2);
}

#[test]
fn a_harness_generated_prompt_is_disposed_injects_nothing_and_never_blocks_stop() {
    let rig = Rig::new("harness");
    let generated = [
        "<task-notification>\n<task-id>b1</task-id>\n<status>completed</status>\n</task-notification>",
        "[SYSTEM NOTIFICATION - NOT USER INPUT]\nAn automated event.\n\n<task-notification>\n<task-id>b2</task-id>\n</task-notification>",
        "<command-message>deploy</command-message>\n<command-name>/deploy</command-name>",
    ];
    for (turn, text) in generated.iter().enumerate() {
        assert_eq!(
            rig.hook(
                "prompt",
                json!({"prompt_id": turn.to_string(), "prompt": text})
            ),
            None,
            "{text}"
        );
        assert_eq!(
            rig.hook("stop", json!({"prompt_id": turn.to_string()})),
            None
        );
    }
    assert!(rig.status().get("undispositioned").is_none());

    let quoted = "Why did this fail? <task-notification> mentions exit 1 </task-notification> here";
    rig.prompt("u1", quoted);
    rig.prompt("u2", "/deploy staging");
    rig.prompt(
        "u3",
        "<agent-message from=\"worker\">\nCap every discount at 50 percent.\n</agent-message>",
    );
    rig.prompt(
        "u4",
        "<command-name>/fix</command-name>\n<command-args>cap discounts at 50 percent</command-args>",
    );
    let blocked = rig.hook("stop", json!({"prompt_id": "u2"})).unwrap();
    assert_eq!(blocked["decision"], "block", "{blocked}");
    assert_eq!(rig.status()["undispositioned"].as_array().unwrap().len(), 4);
}

#[test]
fn a_server_that_saw_no_hook_event_records_the_gap_once() {
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "napl_state", "arguments": {}}});
    let hooked = Rig::new("lifetime-hooked");
    hooked.hook("session-start", json!({}));
    hooked.run(&["mcp"], &format!("{line}\n"));
    assert!(hooked.gaps("no-hook-events").is_empty());

    let silent = Rig::new("lifetime-silent");
    let hour_ago = now_millis() - 3_600_000;
    seeded(
        &layout::segments_dir(&silent.data()),
        hour_ago,
        1,
        &[("started", json!({})), ("event", json!({"event": {}}))],
        b"",
    );
    silent.run(&["mcp"], &format!("{line}\n{line}\n"));
    assert_eq!(silent.gaps("no-hook-events").len(), 1);
}

#[test]
fn session_start_drops_drafts_older_than_ninety_days() {
    let rig = Rig::landed("retention");
    let id = rig.prompt("t1", "Discounts never go negative");
    let kept = rig.propose(amended(
        &id,
        &add_sentence("discounts", "A discount is never negative."),
    ));
    let old = rig.propose(amended(
        &id,
        &add_sentence("totals", "A total is never negative."),
    ));
    let drafts = rig.data().join("proposals");
    let file =
        |answer: &Value| drafts.join(format!("{}.json", answer["proposalId"].as_str().unwrap()));
    let aged = SystemTime::now() - Duration::from_secs(91 * 24 * 60 * 60);
    std::fs::File::options()
        .write(true)
        .open(file(&old))
        .unwrap()
        .set_modified(aged)
        .unwrap();

    rig.hook("session-start", json!({}));

    assert!(!file(&old).exists());
    assert!(file(&kept).exists());
    let listed = rig.proposals();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["id"], kept["proposalId"]);
}

#[test]
fn precommit_signals_a_covered_change_that_no_prompt_event_lists() {
    let rig = Rig::new("unattributed");
    std::fs::write(rig.project.join("app/extra.py"), "x = 1\n").unwrap();
    std::fs::write(rig.project.join("app/untouched.py"), "y = 1\n").unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let id = rig.prompt("t1", "Change the cart");
    std::thread::sleep(Duration::from_millis(20));
    rig.edit("t1", "app/cart.py", "percent / 100", "percent / 100.0");
    std::fs::write(rig.project.join("app/shell.py"), "z = 1\n").unwrap();
    rig.propose(json!({"promptEventIds": [id], "disposition": "no-spec-change"}));
    assert_eq!(rig.hook("stop", json!({"prompt_id": "t1"})), None);
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(rig.project.join("app/extra.py"), "x = 2\n").unwrap();
    let staged = "app/cart.py\napp/extra.py\napp/shell.py\napp/untouched.py\n";

    rig.run(&["precommit"], staged);
    rig.run(&["precommit"], staged);

    let gaps = rig.gaps("unattributed-change");
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    let detail = gaps[0]["detail"].as_str().unwrap();
    assert!(detail.ends_with("lists them: app/extra.py"), "{detail}");
}

#[test]
fn session_start_compacts_old_segments_and_status_reads_the_same() {
    let rig = Rig::new("compaction");
    let segments = layout::segments_dir(&rig.data());
    let base = now_millis() - 3 * 3_600_000;
    for serial in 0..200u64 {
        let event = json!({"event": {"event": "prompt", "session": "old", "prompt": format!("prompt {serial}"), "at": "t"}});
        seeded(
            &segments,
            base + serial * 100,
            serial,
            &[("started", json!({})), ("event", event)],
            b"",
        );
    }
    seeded(
        &segments,
        base + 50_000,
        900,
        &[("started", json!({}))],
        b"half a rec",
    );
    let before = rig.status();
    assert_eq!(before["undispositioned"].as_array().unwrap().len(), 200);
    assert_eq!(jsonl_files(&segments), 201);

    rig.hook("session-start", json!({}));

    assert!(jsonl_files(&segments) <= 4, "{}", jsonl_files(&segments));
    let after = rig.status();
    assert_eq!(after["undispositioned"], before["undispositioned"]);
    assert_eq!(after["captureGaps"], before["captureGaps"]);
}
