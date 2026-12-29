mod common;
#[cfg(unix)]
#[path = "common/repo.rs"]
mod repo;

#[cfg(unix)]
mod gate {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use napl::event_store::{record, ulid};
    use serde_json::{json, Value};

    use crate::common::{injected_event_id, local_area, scratch, write};
    use crate::repo::{run, workspace, NAPL};

    const DAY_MILLIS: u64 = 24 * 60 * 60 * 1000;
    const OLDER: &str = "Offer gift wrapping at checkout";
    const DECIDED: &str = "Make shipping cheaper for members";

    fn hook_as(ws: &Path, harness: &str, event: &str, payload: &Value) -> Option<Value> {
        let output = run(
            ws,
            NAPL,
            &["hook", harness, event],
            &[],
            &payload.to_string(),
        );
        assert!(output.status.success());
        (!output.stdout.is_empty()).then(|| serde_json::from_slice(&output.stdout).unwrap())
    }

    fn hook(ws: &Path, event: &str, extra: Value) -> Option<Value> {
        let mut payload = json!({"session_id": "s1", "cwd": ws});
        for (key, value) in extra.as_object().into_iter().flatten() {
            payload[key] = value.clone();
        }
        hook_as(ws, "claude-code", event, &payload)
    }

    fn shell(ws: &Path, command: &str) -> Option<Value> {
        hook(
            ws,
            "pre-tool",
            json!({"tool_name": "Bash", "tool_input": {"command": command}}),
        )
    }

    fn denial(reply: Option<Value>) -> String {
        let reply = reply.expect("the gate answers");
        let output = &reply["hookSpecificOutput"];
        assert_eq!(output["hookEventName"], "PreToolUse", "{reply}");
        assert_eq!(output["permissionDecision"], "deny", "{reply}");
        output["permissionDecisionReason"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn prompt(ws: &Path, text: &str) -> String {
        let reply = hook(ws, "prompt", json!({"prompt": text})).unwrap();
        injected_event_id(
            reply["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap(),
        )
    }

    fn tool(ws: &Path, name: &str, arguments: Value) -> Value {
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
        let output = run(ws, NAPL, &["mcp"], &[], &format!("{line}\n"));
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        reply["result"]["structuredContent"].clone()
    }

    fn cli(ws: &Path, args: &[&str]) -> Value {
        let output = run(ws, NAPL, args, &[], "");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn policy(ws: &Path, text: &str) {
        write(&ws.join(".napl/policy.json"), text);
    }

    fn precommit_reason(ws: &Path) -> String {
        let output = run(
            ws,
            NAPL,
            &["precommit"],
            &[("CLAUDE_CODE_SESSION_ID", "s1"), ("CODEX_THREAD_ID", "")],
            "",
        );
        let printed = if output.stdout.is_empty() {
            &output.stderr
        } else {
            &output.stdout
        };
        let body: Value = serde_json::from_slice(printed).unwrap();
        assert_ne!(output.status.code(), Some(0), "{body}");
        body["detail"].as_str().unwrap().to_string()
    }

    fn gaps(ws: &Path, reason: &str) -> Vec<String> {
        cli(ws, &["status"])["captureGaps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|gap| gap["reason"] == reason)
            .map(|gap| gap["detail"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn h1_the_pre_tool_event_blocks_a_commit_or_push_that_precommit_would_refuse() {
        let scratch = scratch("gate");
        let ws = workspace(&scratch.root.join("main"), "");
        let older = prompt(&ws, OLDER);
        hook(&ws, "stop", json!({}));
        hook(&ws, "stop", json!({"stop_hook_active": true}));
        let running = prompt(&ws, "Commit the work");

        assert_eq!(shell(&ws, "git commit -m x"), None, "off by default");
        policy(&ws, r#"{"v":1,"preToolGate":"off"}"#);
        assert_eq!(shell(&ws, "git commit -m x"), None);
        policy(&ws, r#"{"v":1,"preToolGate":"commit"}"#);

        let reason = denial(shell(&ws, "git commit -m x"));
        assert_eq!(reason, precommit_reason(&ws));
        assert!(reason.starts_with("1 prompt(s)"), "{reason}");

        let elsewhere = scratch.root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let away = elsewhere.to_str().unwrap();
        let here = ws.to_str().unwrap();
        let heredoc = "git add -A && git commit -m \"$(cat <<'EOF'\nIt's done (mostly\n\nEOF\n)\"";
        for command in [
            "git push",
            "cd crates && git -C .. commit -am 'a ) quote'",
            "GIT_AUTHOR_NAME=x env -u Y git -c user.name=z push origin main",
            heredoc,
            "bash -lc \"cd crates/pricing && git commit -m x\"",
            "echo start; (git commit --amend --no-edit) 2>&1 | tail -1",
            "test -f a || \"git\" 'commit' -m \"--dry-run\"",
        ] {
            assert!(shell(&ws, command).is_some(), "blocked: {command}");
        }
        assert!(shell(&elsewhere, &format!("cd {here} && git push")).is_none());
        for command in [
            "git status && git log -1".to_string(),
            "echo git commit".to_string(),
            "echo \"; git commit\" # git push".to_string(),
            "cat <<EOF\ngit commit\nEOF".to_string(),
            "git commit --dry-run".to_string(),
            "git push -n".to_string(),
            format!("cd {away} && git commit -m x"),
            format!("git -C {away} push"),
            "cd $SOMEWHERE && git commit -m x".to_string(),
            "git commit -m 'unterminated".to_string(),
        ] {
            assert_eq!(shell(&ws, &command), None, "allowed: {command}");
        }
        assert!(hook(
            &ws,
            "pre-tool",
            json!({"tool_name": "Write", "tool_input": {"command": "git commit"}}),
        )
        .is_none());

        let call = json!({"tool_name": "Bash", "tool_input": {"command": "git push"}, "session_id": "s1", "cwd": &ws});
        let codex = hook_as(&ws, "codex", "pre-tool", &call).unwrap();
        assert_eq!(codex["hookSpecificOutput"]["permissionDecision"], "deny");
        let cursor = hook_as(
            &ws,
            "cursor",
            "pre-tool",
            &json!({"tool_name": "Shell", "tool_input": {"command": "git push"}, "conversation_id": "c1", "cwd": &ws}),
        )
        .unwrap();
        assert_eq!(cursor["permission"], "deny");
        assert!(cursor["agent_message"]
            .as_str()
            .unwrap()
            .starts_with("2 prompt(s)"));
        let copilot = hook_as(
            &ws,
            "copilot",
            "pre-tool",
            &json!({"toolName": "bash", "toolArgs": "{\"command\":\"git commit\"}", "sessionId": "p1", "cwd": &ws}),
        )
        .unwrap();
        assert_eq!(copilot["permissionDecision"], "deny");
        assert!(copilot["permissionDecisionReason"].is_string());
        assert_eq!(hook_as(&ws, "generic", "pre-tool", &call), None);

        policy(&ws, r#"{"v":1,"preToolGate":"commit","commitGate":"off"}"#);
        assert_eq!(shell(&ws, "git commit -m x"), None);
        assert!(gaps(&ws, "hook-response-failed").is_empty());
        policy(&ws, "{not json");
        assert_eq!(shell(&ws, "git commit -m x"), None);
        assert_eq!(gaps(&ws, "hook-response-failed").len(), 1);

        policy(&ws, r#"{"v":1,"preToolGate":"commit"}"#);
        tool(
            &ws,
            "napl_propose",
            json!({"promptEventIds": [older], "disposition": "transient", "reason": "a question"}),
        );
        assert_eq!(
            shell(&ws, "git commit -m x"),
            None,
            "only {running} is open"
        );
    }

    fn newer_segments(ws: &Path, after: &str, count: usize, records_each: usize) {
        let dir = local_area(ws).join("segments");
        let made = ulid::millis_of(after).unwrap();
        for segment in 0..count {
            let millis = made + 1 + segment as u64;
            let mut bytes = Vec::new();
            for serial in 0..records_each {
                let stop = json!({"v": 1, "harness": "claude-code", "event": "stop", "session": "filler",
                    "note": "x".repeat(200)});
                bytes.extend(record::frame(&record::event(
                    &ulid::encode(millis, serial as u128),
                    stop,
                )));
            }
            let name = format!("{}-2147483646.jsonl", ulid::encode(millis, 0));
            std::fs::write(dir.join(name), bytes).unwrap();
        }
    }

    fn gated_store(root: &Path) -> (PathBuf, String) {
        let ws = workspace(root, "");
        policy(&ws, r#"{"v":1,"preToolGate":"commit"}"#);
        let reply = hook(&ws, "prompt", json!({"session_id": "old", "prompt": OLDER})).unwrap();
        let open = injected_event_id(
            reply["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap(),
        );
        (ws, open)
    }

    #[test]
    fn h4_the_gate_finds_the_newest_prompt_of_many_segments_and_judges_no_older_than_it_reads() {
        let scratch = scratch("gate-many");
        let (ws, open) = gated_store(&scratch.root.join("main"));
        let dir = local_area(&ws).join("segments");
        let made = ulid::millis_of(&open).unwrap();
        for segment in 0..5000 {
            let millis = made - 60_000 + segment;
            let id = ulid::encode(millis, 0);
            let stop =
                json!({"v": 1, "harness": "claude-code", "event": "stop", "session": "filler"});
            std::fs::write(
                dir.join(format!("{id}-2147483646.jsonl")),
                record::frame(&record::event(&id, stop)),
            )
            .unwrap();
        }
        let reason = denial(shell(&ws, "git commit -m x"));
        assert!(reason.contains("prompt(s)"), "{reason}");

        newer_segments(&ws, &open, 4096, 1);
        assert_eq!(shell(&ws, "git commit -m x"), None);
        assert!(gaps(&ws, "hook-response-failed").is_empty());
        assert!(precommit_reason(&ws).contains("prompt(s)"));
    }

    #[test]
    fn h4_a_store_too_large_to_read_in_the_time_allows_the_commit() {
        let scratch = scratch("gate-large");
        let (ws, open) = gated_store(&scratch.root.join("main"));
        assert!(shell(&ws, "git commit -m x").is_some(), "small: blocked");
        newer_segments(&ws, &open, 8, 12_000);
        assert_eq!(shell(&ws, "git commit -m x"), None);
        assert!(gaps(&ws, "hook-response-failed").is_empty());
        assert!(precommit_reason(&ws).contains("prompt(s)"));
    }

    fn files_in(dir: &Path) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().path())
            .collect();
        found.sort();
        found
    }

    fn aged(id: &str, days: u64, serial: &mut u128) -> String {
        *serial += 1;
        ulid::encode(ulid::millis_of(id).unwrap() - days * DAY_MILLIS, *serial)
    }

    fn age(ws: &Path, days: u64) {
        let data = local_area(ws);
        for area in ["proposals", "proposal-status"] {
            for path in files_in(&data.join(area)) {
                let file = std::fs::File::options().write(true).open(&path).unwrap();
                let held = file.metadata().unwrap().modified().unwrap();
                file.set_modified(held - Duration::from_millis(days * DAY_MILLIS))
                    .unwrap();
            }
        }
        let mut serial = u128::from(days) << 32;
        let mut renamed = std::collections::BTreeMap::<String, String>::new();
        let dir = data.join("segments");
        for path in files_in(&dir) {
            let mut bytes = Vec::new();
            for line in std::fs::read(&path)
                .unwrap()
                .split(|byte| *byte == b'\n')
                .filter(|line| !line.is_empty())
            {
                let mut value = record::parse_line(line).unwrap();
                let id = value["id"].as_str().unwrap().to_string();
                let new = renamed
                    .entry(id.clone())
                    .or_insert_with(|| aged(&id, days, &mut serial))
                    .clone();
                value["id"] = json!(new);
                if let Some(target) = value["event"].as_str().and_then(|old| renamed.get(old)) {
                    value["event"] = json!(target.clone());
                }
                bytes.extend(record::frame(&value));
            }
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let (made, writer) = name.split_at(26);
            std::fs::remove_file(&path).unwrap();
            std::fs::write(
                dir.join(format!("{}{writer}", aged(made, days, &mut serial))),
                bytes,
            )
            .unwrap();
        }
    }

    fn stored(ws: &Path, text: &str) -> bool {
        files_in(&local_area(ws).join("segments"))
            .iter()
            .any(|path| std::fs::read_to_string(path).unwrap().contains(text))
    }

    fn waiting(ws: &Path) -> usize {
        cli(ws, &["status"])["undispositioned"]
            .as_array()
            .map_or(0, Vec::len)
    }

    fn drafts(ws: &Path) -> usize {
        files_in(&local_area(ws).join("proposals")).len()
    }

    fn seeded(root: &Path, held: &str) -> PathBuf {
        let ws = workspace(root, "");
        prompt(&ws, OLDER);
        let decided = prompt(&ws, DECIDED);
        tool(
            &ws,
            "napl_propose",
            json!({"promptEventIds": [decided], "disposition": "amended", "module": "pricing",
                "ops": [{"op": "add-sentence", "section": "shipping", "text": "Members get free shipping."}]}),
        );
        policy(&ws, held);
        ws
    }

    #[test]
    fn h2_the_sweep_keeps_what_the_policy_says_and_never_drops_a_waiting_prompt_early() {
        let scratch = scratch("retention");
        let ws = seeded(
            &scratch.root.join("short"),
            r#"{"v":1,"localRetentionDays":7}"#,
        );
        age(&ws, 8);
        hook(&ws, "session-start", json!({}));
        assert_eq!(drafts(&ws), 0);
        let expired = gaps(&ws, "draft-expired");
        assert!(expired[0].contains("after 7 days"), "{expired:?}");
        assert!(!stored(&ws, DECIDED), "a decided prompt goes at 7 days");
        assert!(stored(&ws, OLDER), "a waiting prompt stays");
        assert_eq!(waiting(&ws), 1);
        assert!(gaps(&ws, "prompt-expired").is_empty());
        age(&ws, 83);
        hook(&ws, "session-start", json!({}));
        assert!(!stored(&ws, OLDER));
        assert_eq!(gaps(&ws, "prompt-expired").len(), 1);

        let unread = seeded(&scratch.root.join("unread"), "{not json");
        age(&unread, 80);
        hook(&unread, "session-start", json!({}));
        assert_eq!(drafts(&unread), 1);
        assert!(stored(&unread, DECIDED));

        let long = seeded(
            &scratch.root.join("long"),
            r#"{"v":1,"localRetentionDays":200}"#,
        );
        age(&long, 100);
        hook(&long, "session-start", json!({}));
        assert_eq!(drafts(&long), 1);
        assert!(stored(&long, DECIDED) && stored(&long, OLDER));
    }
}

#[cfg(windows)]
#[test]
fn h3_the_data_directory_is_under_local_app_data() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let scratch = common::scratch("windows-data");
    let base = scratch.root.join("local");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .args(["hook", "claude-code", "prompt"])
        .current_dir(&ws)
        .env_remove("XDG_DATA_HOME")
        .env("LOCALAPPDATA", &base)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"s1","prompt":"Add a retry"}"#)
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert!(base.join("napl").join("workspaces").is_dir());
}
