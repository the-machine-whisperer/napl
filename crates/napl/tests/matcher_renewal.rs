mod common;
#[cfg(unix)]
#[path = "common/repo.rs"]
mod repo;

#[cfg(unix)]
mod matcher {
    use std::path::Path;

    use serde_json::{json, Value};

    use crate::common::{local_area, read, scratch, write};
    use crate::repo::{git, run, workspace, NAPL};

    const SETTINGS: &str = ".claude/settings.json";
    const BOTH: &str = "\"matcher\": \"Bash|PowerShell\"";
    const OLD: &str = "\"matcher\": \"Bash\"";
    const MINE: &str = "{\n  \"permissions\": {\"allow\": []},\n  \"hooks\": {\n    \"PreToolUse\": [\n      {\"matcher\": \"Bash\", \"hooks\": [{\"type\": \"command\", \"command\": \"./guard.sh\"}]}\n    ]\n  },\n  \"model\": \"mine\"\n}\n";

    fn init(ws: &Path, extra: &[&str]) -> Value {
        let mut args = vec!["init", "--agent", "claude-code"];
        args.extend_from_slice(extra);
        let output = run(ws, NAPL, &args, &[], "");
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn settings(ws: &Path) -> String {
        read(&ws.join(SETTINGS))
    }

    fn selects(matcher: Option<&str>, tool: &str) -> bool {
        match matcher {
            None | Some("" | "*") => true,
            Some(names) => {
                assert!(
                    names
                        .chars()
                        .all(|held| held.is_ascii_alphanumeric() || "_- ,|".contains(held)),
                    "a list of exact tool names: {names}"
                );
                names.split(['|', ',']).any(|name| name.trim() == tool)
            }
        }
    }

    fn fire(ws: &Path, event: &str, tool: Option<&str>, extra: Value) -> Vec<Value> {
        let mut payload = json!({"session_id": "s1", "cwd": ws, "hook_event_name": event});
        for (key, value) in extra.as_object().into_iter().flatten() {
            payload[key] = value.clone();
        }
        let held: Value = serde_json::from_str(&settings(ws)).unwrap();
        let bin = Path::new(NAPL).parent().unwrap().display().to_string();
        let path = format!("{bin}:{}", std::env::var("PATH").unwrap());
        held["hooks"][event]
            .as_array()
            .unwrap()
            .iter()
            .filter(|group| tool.is_none_or(|tool| selects(group["matcher"].as_str(), tool)))
            .flat_map(|group| group["hooks"].as_array().unwrap())
            .filter_map(|handler| {
                let output = run(
                    ws,
                    "sh",
                    &["-c", handler["command"].as_str().unwrap()],
                    &[("PATH", &path)],
                    &payload.to_string(),
                );
                assert!(output.status.success(), "{output:?}");
                (!output.stdout.is_empty()).then(|| serde_json::from_slice(&output.stdout).unwrap())
            })
            .collect()
    }

    fn call(ws: &Path, tool: &str, command: &str) -> Vec<Value> {
        fire(
            ws,
            "PreToolUse",
            Some(tool),
            json!({"tool_name": tool, "tool_input": {"command": command}}),
        )
    }

    fn captured(ws: &Path, tool: &str) -> bool {
        let needle = format!("\"name\":\"{tool}\"");
        std::fs::read_dir(local_area(ws).join("segments"))
            .into_iter()
            .flatten()
            .any(|entry| {
                std::fs::read_to_string(entry.unwrap().path())
                    .unwrap()
                    .contains(&needle)
            })
    }

    #[test]
    fn m1_a_fresh_init_captures_and_gates_a_powershell_call() {
        let scratch = scratch("powershell");
        let ws = workspace(&scratch.root.join("main"), "");
        init(&ws, &[]);
        write(
            &ws.join(".napl/policy.json"),
            r#"{"v":1,"preToolGate":"commit"}"#,
        );
        fire(
            &ws,
            "UserPromptSubmit",
            None,
            json!({"prompt": "Offer gift wrapping at checkout"}),
        );
        fire(&ws, "Stop", None, json!({}));
        fire(&ws, "Stop", None, json!({"stop_hook_active": true}));
        fire(
            &ws,
            "UserPromptSubmit",
            None,
            json!({"prompt": "Commit the work"}),
        );

        for tool in ["PowerShell", "Bash"] {
            let replies = call(&ws, tool, "cd crates; git -C .. commit -m x");
            assert_eq!(replies.len(), 1, "{tool}: {replies:?}");
            assert_eq!(
                replies[0]["hookSpecificOutput"]["permissionDecision"], "deny",
                "{tool}: {replies:?}"
            );
            assert!(captured(&ws, tool), "{tool}");
        }
    }

    #[test]
    fn m2_a_second_init_renews_napls_old_matcher_and_nothing_else() {
        let scratch = scratch("renewal");
        let ws = scratch.root.join("repo");
        write(&ws.join(SETTINGS), MINE);
        git(&ws, &["init", "--quiet", "-b", "main"]);
        init(&ws, &[]);
        let fresh = settings(&ws);
        assert_eq!(fresh.matches(BOTH).count(), 1, "{fresh}");
        let old = fresh.replace(BOTH, OLD);

        for earlier in [old.clone(), old.replace("; exit 0", "")] {
            write(&ws.join(SETTINGS), &earlier);
            let renewed = init(&ws, &[]);
            assert_eq!(settings(&ws), fresh, "{renewed}");
            assert_eq!(init(&ws, &[])["outcome"], "unchanged");
            assert_eq!(settings(&ws), fresh);
        }

        for hand in ["Bash|Read", "*", "PowerShell"] {
            let edited = fresh.replace(BOTH, &format!("\"matcher\": \"{hand}\""));
            write(&ws.join(SETTINGS), &edited);
            init(&ws, &[]);
            assert_eq!(settings(&ws), edited, "{hand}");
        }

        let mut shared: Value = serde_json::from_str(&old).unwrap();
        shared["hooks"]["PreToolUse"][1]["hooks"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type": "command", "command": "./mine.sh"}));
        let shared = serde_json::to_string_pretty(&shared).unwrap();
        write(&ws.join(SETTINGS), &shared);
        init(&ws, &[]);
        assert_eq!(settings(&ws), shared, "a group with a foreign hook stays");

        write(&ws.join(SETTINGS), &old);
        init(&ws, &[]);
        init(&ws, &["--remove"]);
        assert_eq!(settings(&ws), MINE);

        let by_hand = scratch.root.join("by-hand");
        write(
            &by_hand.join(SETTINGS),
            "{\"hooks\": {\"PreToolUse\": [{\"matcher\": \"Bash\", \"hooks\": [{\"type\": \"command\", \"command\": \"napl hook claude-code pre-tool; exit 0\"}]}]}}\n",
        );
        git(&by_hand, &["init", "--quiet", "-b", "main"]);
        init(&by_hand, &[]);
        let held: Value = serde_json::from_str(&settings(&by_hand)).unwrap();
        assert_eq!(held["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
        assert_eq!(held["hooks"]["PreToolUse"][0]["matcher"], "Bash");
    }
}
