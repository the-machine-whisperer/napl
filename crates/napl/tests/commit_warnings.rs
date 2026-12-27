//! The warnings the commit gate prints about staged code, each through a real
//! `git commit` with the installed hook.

#![cfg(unix)]

mod common;
#[path = "common/repo.rs"]
mod repo;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{capture_prompt, data_home, napl, napl_json, read, scratch, write, Scratch};
use repo::{ci, git, pr_diff, run, spec_head, workspace, NAPL};
use serde_json::{json, Value};

const CODE: &str = "\"\"\"Refund rules.\"\"\"\n\nLIMIT = 50\n\n\ndef refund(order, amount):\n    if amount > order.total:\n        raise ValueError(\"too much\")\n    order.balance -= amount\n    return order\n\n\ndef receipt(order):\n    return f\"refunded {order.id}\"\n";

const SPEC: &str = "---\nmodule: refunds\nkind: anchored\ncovers: [\"app/**\"]\n---\n# Refunds\n\nA refund above the order total is refused.\n\nA refund lowers the balance.\n\nA receipt names the order.\n";

const REFUNDS: &str = "app/refunds.py";

struct Commit {
    ok: bool,
    stderr: String,
    body: Value,
}

impl Commit {
    fn found(&self, code: &str) -> Vec<Value> {
        self.body["findings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|finding| finding["code"] == code)
            .cloned()
            .collect()
    }

    fn lines(&self, code: &str) -> Vec<&str> {
        let marker = format!("napl precommit: {code}:");
        self.stderr
            .lines()
            .filter(|line| line.starts_with(&marker))
            .collect()
    }
}

fn commit(ws: &Path) -> Commit {
    let bin = Path::new(NAPL).parent().unwrap().display().to_string();
    let output = Command::new("git")
        .args(["commit", "--quiet", "--allow-empty", "-m", "change"])
        .current_dir(ws)
        .env("PATH", format!("{bin}:/usr/bin:/bin"))
        .env("XDG_DATA_HOME", data_home())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.org")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.org")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let body = stderr
        .lines()
        .chain(String::from_utf8_lossy(&output.stdout).lines())
        .find_map(|line| serde_json::from_str(line).ok())
        .unwrap_or(Value::Null);
    Commit {
        ok: output.status.success(),
        stderr,
        body,
    }
}

fn gate(ws: &Path) -> Commit {
    let done = commit(ws);
    assert!(done.ok, "a warning never refuses: {}", done.stderr);
    git(ws, &["reset", "--soft", "HEAD~1"]);
    done
}

fn land(ws: &Path, claims: &Value) {
    let file = ws.join("../claims.json");
    write(&file, &claims.to_string());
    let file = file.to_str().unwrap();
    napl_json(ws, &["add", "--module", "refunds", "--attribution", file]);
    napl_json(ws, &["commit"]);
}

fn repository(label: &str) -> (Scratch, PathBuf) {
    let dir = scratch(label);
    let root = dir.root.join("ws");
    std::fs::create_dir_all(&root).unwrap();
    let ws = workspace(&root, ".");
    assert_eq!(napl(&ws, &["init", "--git-hooks"]).exit_code, 0);
    write(&ws.join(REFUNDS), CODE);
    write(&ws.join("requirements/refunds.napl"), SPEC);
    land(
        &ws,
        &json!([
            {"sentence": {"promptLines": [8, 8]}, "path": REFUNDS, "lines": [7, 8]},
            {"sentence": {"promptLines": [10, 10]}, "path": REFUNDS, "lines": [9, 9]},
            {"sentence": {"promptLines": [12, 12]}, "path": REFUNDS, "lines": [13, 14]},
        ]),
    );
    git(&ws, &["add", "-A"]);
    let done = commit(&ws);
    assert!(done.ok, "{}", done.stderr);
    assert!(done.body.get("findings").is_none(), "{}", done.stderr);
    (dir, ws)
}

fn edit(ws: &Path, path: &str, from: &str, to: &str) {
    let text = read(&ws.join(path));
    assert!(text.contains(from), "{path} holds no {from:?}");
    write(&ws.join(path), &text.replace(from, to));
}

fn sentence(ws: &Path, text: &str) -> Value {
    napl_json(ws, &["status", "--module", "refunds"])["plan"]["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .find(|sentence| sentence["text"] == text)
        .unwrap()["id"]
        .clone()
}

fn claims_only(ws: &Path, lines: [u32; 2]) -> String {
    let claim = json!({"sentence": sentence(ws, "A refund above the order total is refused."), "path": REFUNDS, "lines": lines});
    let event = capture_prompt(ws, "tidy the limit");
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "napl_propose", "arguments": {
        "promptEventIds": [event], "disposition": "no-spec-change", "reason": "a new bound", "module": "refunds", "attribution": [claim],
    }}});
    let mut session = napl::mcp::Session::new(Some(ws.to_path_buf()));
    let reply = napl::mcp::handle_line(&mut session, &call.to_string()).unwrap();
    reply["result"]["structuredContent"]["proposalId"]
        .as_str()
        .unwrap_or_else(|| panic!("{reply}"))
        .to_string()
}

#[test]
fn staged_unexplained_lines_warn_once_per_file_and_name_the_private_proposal() {
    let (_dir, ws) = repository("warn-unexplained");
    edit(&ws, REFUNDS, "LIMIT = 50", "LIMIT = 80");
    edit(&ws, REFUNDS, "refunded {order.id}", "paid back {order.id}");
    write(&ws.join("app/audit.py"), "def audit():\n    return 1\n");
    git(&ws, &["add", "-A"]);
    edit(
        &ws,
        REFUNDS,
        "order.balance -= amount",
        "order.balance -= amount + 0",
    );

    let done = gate(&ws);

    assert_eq!(
        done.found("code-unexplained"),
        [
            json!({"code": "code-unexplained", "level": "warn", "module": "refunds", "path": "app/audit.py", "lines": [1, 2]}),
            json!({"code": "code-unexplained", "level": "warn", "module": "refunds", "path": REFUNDS, "lines": [3, 3]}),
            json!({"code": "code-unexplained", "level": "warn", "module": "refunds", "path": REFUNDS, "lines": [14, 14]}),
        ],
        "{}",
        done.stderr
    );
    let said = done.lines("code-unexplained");
    assert_eq!(said.len(), 2, "{}", done.stderr);
    assert!(said[1].contains("app/refunds.py lines 3, 14"), "{said:?}");
    assert!(done.found("proposals-unshared").is_empty());
    assert!(done.found("code-outside-covers").is_empty());

    let id = claims_only(&ws, [3, 3]);
    let done = gate(&ws);

    assert_eq!(
        done.found("code-unexplained")
            .iter()
            .map(|finding| finding["lines"].clone())
            .collect::<Vec<Value>>(),
        [json!([1, 2]), json!([14, 14])],
        "lines an open proposal claims are absent: {}",
        done.stderr
    );
    let unshared = done.found("proposals-unshared");
    assert_eq!(unshared.len(), 1, "{}", done.stderr);
    assert_eq!(unshared[0]["id"], id.as_str());
    assert_eq!(unshared[0]["module"], "refunds");
    let command = format!("napl proposal share {id}");
    assert!(
        done.lines("proposals-unshared")[0].contains(&command),
        "{}",
        done.stderr
    );
    assert!(done.lines("proposals-unshared")[0].contains("before committing"));

    napl_json(&ws, &["proposal", "share", &id]);
    git(&ws, &["add", ".napl/store/objects"]);
    let done = gate(&ws);
    assert!(
        done.lines("proposals-unshared")[0].contains("git add .napl/store"),
        "a record that is not staged does not reach the pull request: {}",
        done.stderr
    );

    git(&ws, &["add", ".napl"]);
    let done = gate(&ws);
    assert!(
        done.found("proposals-unshared").is_empty(),
        "{}",
        done.stderr
    );
    assert_eq!(done.found("code-unexplained").len(), 2, "{}", done.stderr);
}

#[test]
fn a_renamed_covered_directory_is_outside_covers_at_commit_and_in_the_pull_request() {
    let (_dir, ws) = repository("warn-outside");
    let base = spec_head(&ws);
    let base_commit = git(&ws, &["rev-parse", "HEAD"]);
    git(&ws, &["mv", "app", "lib"]);
    write(&ws.join("Makefile"), "all:\n\ttrue\n");
    write(&ws.join("README.md"), "# Refunds\n");
    write(&ws.join("settings.json"), "{}\n");
    write(&ws.join("logo.bin"), "a\0b");
    git(&ws, &["add", "-A"]);

    let done = commit(&ws);

    assert!(done.ok, "{}", done.stderr);
    assert_eq!(
        done.found("code-outside-covers"),
        [
            json!({"code": "code-outside-covers", "level": "warn", "path": "Makefile"}),
            json!({"code": "code-outside-covers", "level": "warn", "path": "lib/refunds.py"}),
        ],
        "{}",
        done.stderr
    );
    assert_eq!(done.lines("code-outside-covers").len(), 2);
    assert_eq!(
        done.found("code-unexplained"),
        [
            json!({"code": "code-unexplained", "level": "warn", "module": "refunds", "path": REFUNDS, "lines": [1, 1], "deleted": 14})
        ],
        "{}",
        done.stderr
    );

    let args = ["intent-diff", "--base", &base, "--hunks", "-"];
    let renamed = run(
        &ws,
        "git",
        &["diff", "--unified=0", "-M", &base_commit, "HEAD"],
        &[],
        "",
    );
    let renamed = String::from_utf8(renamed.stdout).unwrap();
    assert!(renamed.contains("rename to lib/refunds.py"), "{renamed}");
    for diff in [renamed, pr_diff(&ws, &base_commit)] {
        let (code, body) = ci(&ws, &args, &diff);
        assert_eq!(code, 0, "{body}");
        assert_eq!(
            body["outsideCovers"],
            json!(["Makefile", "lib/refunds.py"]),
            "{body}"
        );
    }
}

#[test]
fn the_gate_judges_the_store_in_the_index_not_a_later_landing_on_disk() {
    let (_dir, ws) = repository("warn-index-store");
    edit(&ws, REFUNDS, "LIMIT = 50", "LIMIT = 80");
    git(&ws, &["add", "-A"]);
    land(
        &ws,
        &json!([{"sentence": {"promptLines": [8, 8]}, "path": REFUNDS, "lines": [3, 3]}]),
    );
    git(&ws, &["add", ".napl/store/objects"]);

    let done = gate(&ws);

    assert_eq!(
        done.found("code-unexplained")[0]["lines"],
        json!([3, 3]),
        "the landing is not staged: {}",
        done.stderr
    );
    git(&ws, &["add", "-A"]);
    let done = gate(&ws);
    assert!(done.found("code-unexplained").is_empty(), "{}", done.stderr);
}

#[test]
fn a_disk_head_behind_the_index_changes_nothing_the_gate_says() {
    let (_dir, ws) = repository("warn-head-behind");
    let behind = read(&ws.join(".napl/store/HEAD"));
    edit(&ws, REFUNDS, "LIMIT = 50", "LIMIT = 80");
    edit(&ws, REFUNDS, "refunded {order.id}", "paid back {order.id}");
    land(
        &ws,
        &json!([{"sentence": {"promptLines": [12, 12]}, "path": REFUNDS, "lines": [13, 14]}]),
    );
    git(&ws, &["add", "-A"]);
    let done = commit(&ws);
    assert_eq!(
        done.found("code-unexplained")[0]["lines"],
        json!([3, 3]),
        "{}",
        done.stderr
    );
    edit(&ws, REFUNDS, "LIMIT = 80", "LIMIT = 50");
    git(&ws, &["add", "-A"]);
    write(&ws.join(".napl/store/HEAD"), &behind);

    let done = gate(&ws);

    assert!(
        done.found("code-unexplained").is_empty(),
        "putting the text back clears it, as the staged store says: {}",
        done.stderr
    );
}

#[test]
fn a_prompt_that_does_not_parse_is_reported_and_the_commit_still_passes() {
    let (_dir, ws) = repository("warn-unchecked");
    edit(&ws, REFUNDS, "LIMIT = 50", "LIMIT = 80");
    write(&ws.join("notes/broken.napl"), "no frontmatter\n");
    git(&ws, &["add", "-A"]);

    let done = gate(&ws);

    assert_eq!(done.found("code-unexplained").len(), 1, "{}", done.stderr);
    assert!(
        done.found("code-unchecked")[0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("notes/broken.napl: "),
        "{}",
        done.stderr
    );
    assert_eq!(done.lines("code-unchecked").len(), 1, "{}", done.stderr);
}

#[test]
fn the_gate_says_ten_lines_of_each_finding_name_and_counts_the_rest() {
    let (_dir, ws) = repository("warn-capped");
    for at in 0..13 {
        write(
            &ws.join(format!("app/new{at:02}.py")),
            "def one():\n    pass\n",
        );
    }
    for at in 0..12 {
        write(&ws.join(format!("jobs/job{at:02}.sh")), "true\n");
    }
    git(&ws, &["add", "-A"]);

    let done = gate(&ws);

    assert_eq!(done.found("code-unexplained").len(), 13, "{}", done.stderr);
    assert_eq!(
        done.found("code-outside-covers").len(),
        12,
        "{}",
        done.stderr
    );
    for (code, rest) in [("code-unexplained", 3), ("code-outside-covers", 2)] {
        let said = done.lines(code);
        assert_eq!(said.len(), 11, "{}", done.stderr);
        assert!(said[10].contains(&format!(": {rest} more")), "{said:?}");
    }
}

#[test]
fn a_deleted_or_emptied_covered_file_is_warned_at_the_commit_and_in_the_pull_request() {
    for (label, emptied) in [("warn-gone", false), ("warn-emptied", true)] {
        let (_dir, ws) = repository(label);
        let base = spec_head(&ws);
        if emptied {
            write(&ws.join(REFUNDS), "");
            git(&ws, &["add", "-A"]);
        } else {
            git(&ws, &["rm", "--quiet", REFUNDS]);
        }

        let done = gate(&ws);

        assert_eq!(
            done.found("code-unexplained"),
            [
                json!({"code": "code-unexplained", "level": "warn", "module": "refunds", "path": REFUNDS, "lines": [1, 1], "deleted": 14})
            ],
            "{}",
            done.stderr
        );
        assert!(
            done.lines("code-unexplained")[0].contains("app/refunds.py line 1 (14 removed)"),
            "{}",
            done.stderr
        );
        let diff = git(&ws, &["diff", "--cached", "--unified=0"]);
        let args = ["intent-diff", "--base", &base, "--hunks", "-"];
        assert_eq!(
            ci(&ws, &args, &diff).1["uncoveredHunks"],
            json!([{"module": "refunds", "path": REFUNDS, "lines": [1, 1], "deleted": 14}]),
            "{diff}"
        );
    }
}
