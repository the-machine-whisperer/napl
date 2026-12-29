#![cfg(unix)]

mod common;
#[path = "common/repo.rs"]
mod repo;

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{injected_event_id, local_area, plain, scratch};
use napl::event_store::{clock, record, ulid};
use repo::{git, run, workspace, NAPL};
use serde_json::{json, Value};

const DAY_MILLIS: u64 = 24 * 60 * 60 * 1000;
const OPEN_PROMPT: &str = "Offer gift wrapping at checkout";
const DRAFT_PROMPT: &str = "Make shipping cheaper for members";
const DRAFTED: &str = "Members get free shipping.";

fn hook(ws: &Path, event: &str, extra: Value) -> Option<Value> {
    let mut payload = json!({"session_id": "s1", "cwd": ws});
    for (key, value) in extra.as_object().into_iter().flatten() {
        payload[key] = value.clone();
    }
    let output = run(
        ws,
        NAPL,
        &["hook", "claude-code", event],
        &[],
        &payload.to_string(),
    );
    assert!(output.status.success());
    (!output.stdout.is_empty()).then(|| serde_json::from_slice(&output.stdout).unwrap())
}

fn context(reply: Option<Value>) -> String {
    reply.unwrap()["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .to_string()
}

fn session_start(ws: &Path) -> String {
    context(hook(ws, "session-start", json!({})))
}

fn prompt(ws: &Path, text: &str) -> String {
    injected_event_id(&context(hook(ws, "prompt", json!({"prompt": text}))))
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
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn draft(ws: &Path, event: &str) -> String {
    let answer = tool(
        ws,
        "napl_propose",
        json!({"promptEventIds": [event], "disposition": "amended", "module": "pricing",
            "ops": [{"op": "add-sentence", "section": "shipping", "text": DRAFTED}]}),
    );
    answer["proposalId"].as_str().unwrap().to_string()
}

fn listed(ws: &Path) -> Vec<String> {
    cli(ws, &["proposal", "list"])["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|one| one["id"].as_str().unwrap().to_string())
        .collect()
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

fn resolved(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn linked_worktree(main: &Path, name: &str) -> PathBuf {
    let path = main.parent().unwrap().join(name);
    git(
        main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            name,
            path.to_str().unwrap(),
        ],
    );
    path
}

#[test]
fn a_draft_and_an_open_prompt_of_a_removed_worktree_stay_in_view() {
    let scratch = scratch("removed-worktree");
    let main = workspace(&scratch.root.join("main"), "");
    let linked = linked_worktree(&main, "linked");
    session_start(&linked);
    prompt(&linked, OPEN_PROMPT);
    let id = draft(&linked, &prompt(&linked, DRAFT_PROMPT));
    assert_eq!(listed(&main), Vec::<String>::new());
    let gone = resolved(&linked);

    git(
        &main,
        &["worktree", "remove", "--force", linked.to_str().unwrap()],
    );
    let digest = session_start(&main);

    assert_eq!(listed(&main), std::slice::from_ref(&id));
    assert!(digest.contains(&gone), "{digest}");
    assert!(digest.contains("1 prompt(s) left open"), "{digest}");
    assert!(digest.contains(OPEN_PROMPT), "{digest}");
    assert!(digest.contains("checkout-gone"), "{digest}");
    let shown = cli(&main, &["proposal", "show", &id]);
    assert_eq!(shown["state"], "proposed", "{shown}");
    assert!(cli(&main, &["status"]).get("undispositioned").is_none());
    session_start(&main);
    assert_eq!(gaps(&main, "checkout-gone").len(), 1);
    let taker = linked_worktree(&main, "taker");
    session_start(&taker);
    let second = linked_worktree(&main, "second");
    session_start(&second);
    prompt(&second, OPEN_PROMPT);
    git(
        &main,
        &["worktree", "remove", "--force", second.to_str().unwrap()],
    );
    session_start(&taker);
    let carried = gaps(&taker, "checkout-gone");
    assert_eq!(carried.len(), 1, "{carried:?}");
    git(
        &main,
        &["worktree", "remove", "--force", taker.to_str().unwrap()],
    );
    session_start(&main);
    assert!(
        gaps(&main, "checkout-gone").contains(&carried[0]),
        "{:?}",
        gaps(&main, "checkout-gone")
    );
    let reviewed = napl::review::conduct(&main, "me", &mut Cursor::new("y\n"), &mut Vec::new())
        .unwrap_or_else(|err| panic!("{}", err.detail));
    assert_eq!(
        reviewed["decisions"][0]["proposal"],
        json!(id),
        "{reviewed}"
    );
    assert!(reviewed["decisions"][0]["landed"].is_string(), "{reviewed}");
}

#[test]
fn a_renamed_checkout_keeps_its_work_and_a_copy_or_clone_takes_nothing() {
    let scratch = scratch("renamed-checkout");
    let before = workspace(&scratch.root.join("before"), "");
    prompt(&before, OPEN_PROMPT);
    let id = draft(&before, &prompt(&before, DRAFT_PROMPT));
    let clone = scratch.root.join("clone");
    git(
        &scratch.root,
        &["clone", "--quiet", "before", clone.to_str().unwrap()],
    );
    let copy = scratch.root.join("copy");
    let copied = run(
        &scratch.root,
        "cp",
        &["-a", "before", copy.to_str().unwrap()],
        &[],
        "",
    );
    assert!(copied.status.success());

    for other in [&clone, &copy] {
        let digest = session_start(other);
        assert_eq!(listed(other), Vec::<String>::new(), "{digest}");
        assert!(gaps(other, "checkout-gone").is_empty(), "{digest}");
    }
    assert_eq!(listed(&before), std::slice::from_ref(&id));

    let was = resolved(&before);
    let after = scratch.root.join("after");
    std::fs::rename(&before, &after).unwrap();
    let digest = session_start(&after);

    assert_eq!(listed(&after), [id]);
    assert!(digest.contains(&was), "{digest}");
    assert!(digest.contains("1 prompt(s) left open"), "{digest}");
}

#[test]
fn a_live_checkout_is_named_with_its_count_and_keeps_its_drafts() {
    let scratch = scratch("live-checkouts");
    let main = workspace(&scratch.root.join("main"), "");
    let linked = linked_worktree(&main, "linked");
    session_start(&linked);
    session_start(&main);
    prompt(&linked, OPEN_PROMPT);
    draft(&linked, &prompt(&linked, DRAFT_PROMPT));

    let digest = session_start(&main);
    let named = resolved(&linked);
    assert!(
        digest.contains(&format!("- {named}: 1 waiting draft(s), 1 open prompt(s)")),
        "{digest}"
    );
    let status = cli(&main, &["status"]);
    assert_eq!(
        status["otherCheckouts"],
        json!([{"root": named, "drafts": 1, "prompts": 1}]),
        "{status}"
    );
    assert_eq!(listed(&main), Vec::<String>::new());
    assert!(cli(&linked, &["status"]).get("otherCheckouts").is_none());
    assert_eq!(listed(&linked).len(), 1);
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

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().path())
        .collect();
    found.sort();
    found
}

fn age_drafts(ws: &Path, days: u64) {
    let data = local_area(ws);
    for area in ["proposals", "proposal-status", "decisions"] {
        for path in files_in(&data.join(area)) {
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            let held = file.metadata().unwrap().modified().unwrap();
            file.set_modified(held - Duration::from_millis(days * DAY_MILLIS))
                .unwrap();
        }
    }
}

fn aged_id(id: &str, days: u64, serial: &mut u128) -> String {
    *serial += 1;
    let made = ulid::millis_of(id).unwrap() - days * DAY_MILLIS;
    ulid::encode(made, *serial)
}

fn age_segments(ws: &Path, days: u64) {
    let mut serial = 0;
    let mut renamed: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    let dir = local_area(ws).join("segments");
    for path in files_in(&dir) {
        let text = std::fs::read(&path).unwrap();
        let mut bytes = Vec::new();
        for line in text
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            let mut value = record::parse_line(line).unwrap();
            let id = value["id"].as_str().unwrap().to_string();
            let new = renamed
                .entry(id.clone())
                .or_insert_with(|| aged_id(&id, days, &mut serial))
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
            dir.join(format!("{}{writer}", aged_id(made, days, &mut serial))),
            bytes,
        )
        .unwrap();
    }
}

fn date_after_days(days: u64) -> String {
    clock::rfc3339(now_millis() + days * DAY_MILLIS)[..10].to_string()
}

#[test]
fn what_waited_ninety_days_is_announced_and_leaves_a_gap_when_it_goes() {
    let scratch = scratch("expiry");
    let main = workspace(&scratch.root.join("main"), "");
    prompt(&main, OPEN_PROMPT);
    let id = draft(&main, &prompt(&main, DRAFT_PROMPT));
    let parked = prompt(&main, "Later: loyalty points");
    tool(
        &main,
        "napl_propose",
        json!({"promptEventIds": [parked], "disposition": "deferred", "reason": "after the launch"}),
    );

    age_drafts(&main, 80);
    age_segments(&main, 80);
    let open = open_prompt_id(&main);
    let soon = date_after_days(10);
    let digest = session_start(&main);
    assert!(
        digest.contains(&format!("draft {id} of module pricing: goes after {soon}")),
        "{digest}"
    );
    assert!(
        digest.contains(&format!(
            "prompt {open} \"{OPEN_PROMPT}\": goes after {soon}"
        )),
        "{digest}"
    );
    assert!(
        digest.contains("removed within 14 days unless decided: 3"),
        "{digest}"
    );
    assert_eq!(listed(&main), std::slice::from_ref(&id));
    assert!(gaps(&main, "draft-expired").is_empty());

    age_drafts(&main, 11);
    age_segments(&main, 11);
    let data = local_area(&main);
    let segments = data.join("segments");
    let aside = data.join("segments-aside");
    std::fs::rename(&segments, &aside).unwrap();
    std::fs::write(&segments, b"not a directory").unwrap();
    assert_eq!(napl::proposals::expire_drafts(&main, now_millis()), 0);
    std::fs::remove_file(&segments).unwrap();
    std::fs::rename(&aside, &segments).unwrap();
    assert_eq!(listed(&main), std::slice::from_ref(&id));

    let open = open_prompt_id(&main);
    let digest = session_start(&main);

    assert_eq!(listed(&main), Vec::<String>::new());
    let status = cli(&main, &["status"]);
    assert!(status.get("undispositioned").is_none(), "{status}");
    assert!(status.get("setAside").is_none(), "{status}");
    let drafts = gaps(&main, "draft-expired");
    assert_eq!(drafts.len(), 1, "{drafts:?}");
    assert!(
        drafts[0].contains(&id) && drafts[0].contains("pricing"),
        "{drafts:?}"
    );
    let prompts = gaps(&main, "prompt-expired");
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    assert!(prompts.iter().any(|gap| gap.contains(&open)), "{prompts:?}");
    for gap in drafts.iter().chain(&prompts) {
        assert!(!gap.contains("gift") && !gap.contains("loyalty"), "{gap}");
    }
    assert!(
        digest.contains("draft-expired, prompt-expired x2"),
        "{digest}"
    );
}

fn open_prompt_id(ws: &Path) -> String {
    let status = cli(ws, &["status"]);
    status["undispositioned"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| plain(&event["preview"]) == OPEN_PROMPT)
        .map(|event| event["promptEventId"].as_str().unwrap().to_string())
        .unwrap_or_else(|| panic!("the open prompt is not listed: {status}"))
}

#[test]
fn a_deferred_prompt_stays_in_view_until_it_gets_another_disposition() {
    let scratch = scratch("set-aside");
    let main = workspace(&scratch.root.join("main"), "");
    let id = prompt(&main, "Round prices to whole cents");
    let reason = "waiting for the finance answer";
    tool(
        &main,
        "napl_propose",
        json!({"promptEventIds": [id], "disposition": "deferred", "reason": reason}),
    );
    assert_eq!(hook(&main, "stop", json!({})), None);

    let status = cli(&main, &["status"]);
    let state = tool(&main, "napl_state", json!({}));
    for held in [&status["setAside"], &state["setAside"]] {
        assert_eq!(held.as_array().unwrap().len(), 1, "{held}");
        assert_eq!(held[0]["promptEventId"], json!(id));
        assert_eq!(held[0]["disposition"], "deferred");
        assert_eq!(plain(&held[0]["reason"]), reason);
        assert_eq!(plain(&held[0]["preview"]), "Round prices to whole cents");
    }
    let digest = session_start(&main);
    assert!(
        digest.contains(&format!(
            "- {id} \"Round prices to whole cents\" reason: {reason}"
        )),
        "{digest}"
    );
    assert!(
        digest.contains("set aside (deferred) prompt events: 1"),
        "{digest}"
    );

    tool(
        &main,
        "napl_propose",
        json!({"promptEventIds": [id], "disposition": "abandoned", "reason": "finance said no"}),
    );

    assert!(cli(&main, &["status"]).get("setAside").is_none());
    assert!(tool(&main, "napl_state", json!({}))
        .get("setAside")
        .is_none());
    assert!(!session_start(&main).contains("set aside"));
}

#[test]
fn the_digest_counts_and_names_recent_capture_gaps() {
    let scratch = scratch("recent-gaps");
    let main = workspace(&scratch.root.join("main"), "");
    assert!(!session_start(&main).contains("capture gaps"));
    for _ in 0..2 {
        run(&main, NAPL, &["hook", "claude-code", "prompt"], &[], "{cut");
    }

    let digest = session_start(&main);

    assert!(
        digest.contains("capture gaps in the last 7 days: 2 (malformed-payload x2)"),
        "{digest}"
    );
}
