//! A person accepts the spec text the committed head holds without an
//! approval, and `napl ci spec-sync` judges that record by the base policy.

#![cfg(unix)]

mod common;
#[path = "common/repo.rs"]
mod repo;

use std::io::Cursor;
use std::path::{Path, PathBuf};

use common::{napl, read, scratch, write, Scratch};
use repo::{ci, commit_all, git, land, propose, run, spec_head, workspace, NAPL, PRICING, PROMPT};
use serde_json::{json, Value};

const GIFTS: &str = "crates/gifts/gifts.napl";
const GIFTS_TEXT: &str = "---\nmodule: gifts\nkind: spec\n---\n# Gifts\n\nGifts are wrapped.\n";
const BY_OWNER: &str = "{\"v\":1,\"review\":{\"approvers\":[\"principal:owner\"]}}\n";

fn repository(label: &str) -> (Scratch, PathBuf) {
    let dir = scratch(label);
    let root = dir.root.join("ws");
    std::fs::create_dir_all(&root).unwrap();
    let ws = workspace(&root, ".");
    (dir, ws)
}

fn edit(ws: &Path, from: &str, to: &str) {
    let text = read(&ws.join(PROMPT));
    assert!(text.contains(from), "{from:?}");
    write(&ws.join(PROMPT), &text.replace(from, to));
}

fn adopt(ws: &Path, person: &str, answer: &str) -> (Value, String) {
    let mut screen = Vec::new();
    let mut input = Cursor::new(answer.to_string());
    let done = napl::review::adopt(ws, person, &mut input, &mut screen).unwrap();
    let body: Value = serde_json::from_slice(&done.stdout).unwrap();
    (body, String::from_utf8(screen).unwrap())
}

fn adopted(ws: &Path, person: &str) -> Value {
    let (body, screen) = adopt(ws, person, "y\n");
    assert_eq!(body["outcome"], "adopted", "{body} {screen}");
    commit_all(ws, "adopt");
    body
}

fn listed(body: &Value) -> Vec<(&str, &str, u64, &str)> {
    body["modules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|one| {
            (
                one["module"].as_str().unwrap(),
                one["path"].as_str().unwrap(),
                one["bytes"].as_u64().unwrap(),
                one["why"].as_str().unwrap(),
            )
        })
        .collect()
}

fn checked(ws: &Path, base: &str, policy: Option<&Path>) -> (i32, Vec<(String, String)>) {
    let policy = policy.map(|path| path.display().to_string());
    let mut args = vec!["spec-sync", "--base", base];
    match &policy {
        Some(path) => args.extend(["--base-policy", path]),
        None => args.push("--base-policy-absent"),
    }
    let (code, body) = ci(ws, &args, "");
    let findings = body["findings"]
        .as_array()
        .unwrap_or_else(|| panic!("{body}"))
        .iter()
        .map(|one| {
            let text = |key: &str| one[key].as_str().unwrap_or_default().to_string();
            (text("code"), text("module"))
        })
        .collect();
    (code, findings)
}

fn found(entries: &[(&str, &str)]) -> Vec<(String, String)> {
    entries
        .iter()
        .map(|(code, module)| ((*code).to_string(), (*module).to_string()))
        .collect()
}

fn clone_of(dir: &Scratch, ws: &Path, name: &str) -> PathBuf {
    let into = dir.root.join(name);
    git(
        &dir.root,
        &[
            "clone",
            "--quiet",
            ws.to_str().unwrap(),
            into.to_str().unwrap(),
        ],
    );
    into
}

#[test]
fn a_person_is_asked_once_about_the_committed_text_no_approval_explains() {
    let (_dir, ws) = repository("adopt-asks");
    write(&ws.join(GIFTS), GIFTS_TEXT);
    commit_all(&ws, "a module merged by hand");
    write(&ws.join("crates/later/later.napl"), GIFTS_TEXT);
    edit(&ws, "10000 cents", "1 cent");

    let before = git(&ws, &["status", "--porcelain"]);
    let (declined, screen) = adopt(&ws, "ann", "n\n");
    assert_eq!(declined["outcome"], "declined", "{declined}");
    assert_eq!(git(&ws, &["status", "--porcelain"]), before);
    assert_eq!(
        listed(&declined),
        [
            ("gifts", GIFTS, GIFTS_TEXT.len() as u64, "not-recorded"),
            (
                "pricing",
                PROMPT,
                PRICING.len() as u64,
                "landed-without-approval"
            ),
        ],
        "only what the committed head holds, not the working files"
    );
    assert_eq!(screen.matches("(y), or leave").count(), 1, "{screen}");
    for said in [GIFTS, PROMPT, &format!("{} bytes", PRICING.len())] {
        assert!(screen.contains(said), "{said}: {screen}");
    }

    let (body, _) = adopt(&ws, "ann", "y\n");
    assert_eq!(body["outcome"], "adopted", "{body}");
    let store = napl::disk::open(&ws);
    let object = |name: &Value| {
        napl::store_view::get_object(&store, name.as_str().unwrap())
            .unwrap()
            .1
    };
    let decision: Value = serde_json::from_slice(&object(&body["decision"])).unwrap();
    assert_eq!(decision["principal"], "ann");
    assert_eq!(decision["subject"]["kind"], "spec-text");
    let statement: Value = serde_json::from_slice(&object(&decision["subject"]["id"])).unwrap();
    assert_eq!(statement["texts"][1]["module"], "pricing");
    assert_eq!(object(&statement["texts"][1]["text"]), PRICING.as_bytes());

    git(&ws, &["checkout", "--quiet", "--", PROMPT]);
    std::fs::remove_dir_all(ws.join("crates/later")).unwrap();
    commit_all(&ws, "adopt");
    let (again, _) = adopt(&ws, "ann", "");
    assert_eq!(again["outcome"], "nothing-to-adopt", "{again}");
    edit(&ws, "30 days", "3 days");
    commit_all(&ws, "a later hand edit");
    let (new, _) = adopt(&ws, "ann", "n\n");
    assert_eq!(
        listed(&new)
            .iter()
            .map(|one| (one.0, one.3))
            .collect::<Vec<_>>(),
        [("pricing", "differs-from-record")],
        "a second run lists only what is new"
    );

    let swept = napl(&ws, &["gc", "--apply"]);
    assert_eq!(swept.exit_code, 0);
    assert_eq!(object(&body["decision"]), object(&body["decision"]));
    assert_eq!(napl(&ws, &["fsck"]).exit_code, 0);
}

#[test]
fn spec_sync_passes_for_the_adopted_texts_on_a_clone_and_a_later_change_needs_its_approval() {
    let (dir, ws) = repository("adopt-files");
    let base = spec_head(&ws);
    edit(&ws, "10000 cents", "5000 cents");
    write(&ws.join(GIFTS), GIFTS_TEXT);
    commit_all(&ws, "merged by hand");
    let failing = found(&[("spec-unexplained", "pricing"), ("spec-new", "gifts")]);
    assert_eq!(checked(&ws, &base, None), (1, failing));

    adopted(&ws, "ann");
    let clone = clone_of(&dir, &ws, "clone");
    assert_eq!(checked(&clone, &base, None), (0, Vec::new()));

    let hand = clone_of(&dir, &ws, "hand");
    write(&hand.join(GIFTS), &GIFTS_TEXT.replace("wrapped", "bare"));
    edit(&hand, "30 days", "3 days");
    assert_eq!(
        checked(&hand, &base, None),
        (
            1,
            found(&[
                ("spec-unexplained", "gifts"),
                ("spec-unexplained", "pricing")
            ])
        )
    );
    write(&hand.join(GIFTS), GIFTS_TEXT);
    write(&hand.join(PROMPT), PRICING);
    assert_eq!(
        checked(&hand, &base, None),
        (1, found(&[("spec-unexplained", "pricing")])),
        "going back to the recorded text changes the adopted one"
    );

    land(&clone, "pricing");
    land(&clone, "gifts");
    commit_all(&clone, "record the adopted texts");
    assert_eq!(
        checked(&clone, &base, None),
        (0, Vec::new()),
        "landing the adopted text needs no approval of its own"
    );
    assert_eq!(adopt(&clone, "ann", "").0["outcome"], "nothing-to-adopt");
}

#[test]
fn an_unapproved_landing_passes_once_adopted_and_an_approved_change_ends_the_adoption() {
    let (dir, ws) = repository("adopt-landings");
    let base = spec_head(&ws);
    edit(&ws, "10000 cents", "5000 cents");
    land(&ws, "pricing");
    commit_all(&ws, "landed without a proposal");
    let undecided = found(&[("transition-undecided", "pricing")]);
    assert_eq!(checked(&ws, &base, None), (1, undecided.clone()));
    adopted(&ws, "ann");
    assert_eq!(checked(&ws, &base, None), (0, Vec::new()));

    let old = read(&ws.join(PROMPT));
    let ahead = clone_of(&dir, &ws, "ahead");
    edit(&ahead, "5000 cents", "1 cent");
    land(&ahead, "pricing");
    commit_all(&ahead, "a second landing");
    assert_eq!(checked(&ahead, &base, None), (1, undecided.clone()));

    let id = propose(&ws, "shipping", "Gift wrap is free.");
    let mut yes = Cursor::new("y\n");
    let reviewed = napl::review::conduct(&ws, "ann", &mut yes, &mut Vec::new()).unwrap();
    assert_eq!(reviewed["decisions"][0]["proposal"], json!(id));
    commit_all(&ws, "an approved change");
    assert_eq!(checked(&ws, &base, None), (0, Vec::new()));
    let approved = spec_head(&ws);

    write(&ws.join(PROMPT), &old);
    assert_eq!(
        checked(&ws, &approved, None),
        (1, found(&[("spec-unexplained", "pricing")]))
    );
    land(&ws, "pricing");
    commit_all(&ws, "back to the adopted text");
    assert_eq!(
        checked(&ws, &approved, None),
        (1, undecided),
        "the adoption does not cover going back to it"
    );
    let (body, _) = adopt(&ws, "ann", "n\n");
    assert_eq!(listed(&body).len(), 1, "{body}");
}

#[test]
fn a_record_forged_by_a_pull_request_is_judged_by_the_policy_of_the_base() {
    let (dir, ws) = repository("adopt-forged");
    let base = spec_head(&ws);
    let base_policy = dir.root.join("base-policy.json");
    write(&base_policy, BY_OWNER);
    let policy = ws.join(".napl/policy.json");
    write(&policy, BY_OWNER);
    commit_all(&ws, "the base policy");
    edit(&ws, "10000 cents", "1 cent");
    commit_all(&ws, "a pull request changes the text");
    let failing = found(&[("spec-unexplained", "pricing")]);

    write(&policy, "{\"v\":1}\n");
    commit_all(&ws, "and the policy");
    let (forged, _) = adopt(&ws, "mallory", "y\n");
    assert_eq!(forged["satisfied"], true, "its own policy counts it");
    commit_all(&ws, "and the record");
    let (code, codes) = checked(&ws, &base, Some(&base_policy));
    assert_eq!(code, 1);
    assert!(codes.contains(&failing[0]), "{codes:?}");

    write(&policy, BY_OWNER);
    commit_all(&ws, "the policy is back");
    assert_eq!(
        checked(&ws, &base, Some(&base_policy)),
        (1, failing.clone())
    );

    let store = napl::disk::open(&ws);
    let record = ws.join(forged["record"].as_str().unwrap());
    let statement = record.file_name().unwrap().to_str().unwrap().to_string();
    for (surface, outcome) in [("auto-policy", "approved"), ("tty", "rejected")] {
        let decision = json!({"v": 1, "subject": {"kind": "spec-text", "id": statement},
            "outcome": outcome, "principal": "owner", "surface": surface, "at": "2026-12-28T00:00:00Z"});
        let name = napl::disk::publish(
            &store,
            napl_store::store_hash::ObjectKind::Decision,
            &napl::canon::canonical_bytes(&decision),
            "forge",
        )
        .unwrap();
        write(&record, &format!("{}{name}\n", read(&record)));
        assert_eq!(
            checked(&ws, &base, Some(&base_policy)),
            (1, failing.clone()),
            "{surface} {outcome}"
        );
    }

    let (counted, _) = adopt(&ws, "owner", "y\n");
    assert_eq!(counted["satisfied"], true, "{counted}");
    commit_all(&ws, "the owner accepts");
    assert_eq!(checked(&ws, &base, Some(&base_policy)), (0, Vec::new()));
}

#[test]
fn two_approvers_accept_the_same_texts_where_the_policy_wants_two() {
    let (_dir, ws) = repository("adopt-two");
    let base = spec_head(&ws);
    let policy = ws.join(".napl/policy.json");
    write(
        &policy,
        "{\"v\":1,\"review\":{\"approvers\":[\"author\"],\"minApprovals\":2}}\n",
    );
    edit(&ws, "10000 cents", "1 cent");
    commit_all(&ws, "merged by hand");
    let (first, _) = adopt(&ws, "ann", "y\n");
    assert_eq!(first["satisfied"], false, "{first}");
    commit_all(&ws, "ann accepts");
    assert_eq!(checked(&ws, &base, Some(&policy)).0, 1);
    assert_eq!(adopt(&ws, "ann", "y\n").0["outcome"], "waiting");
    let second = adopted(&ws, "bob");
    assert_eq!(second["record"], first["record"]);
    assert_eq!(checked(&ws, &base, Some(&policy)), (0, Vec::new()));
}

#[test]
fn text_that_waits_as_a_proposal_or_was_not_committed_is_left_out() {
    let (_dir, ws) = repository("adopt-left-out");
    let id = propose(&ws, "shipping", "Gift wrap is free.");
    let draft = common::local_area(&ws)
        .join("proposals")
        .join(format!("{id}.json"));
    let draft: Value = serde_json::from_str(&read(&draft)).unwrap();
    write(&ws.join(PROMPT), draft["result"]["text"].as_str().unwrap());
    assert_eq!(napl(&ws, &["proposal", "share", &id]).exit_code, 0);
    commit_all(&ws, "a shared proposal");
    let (waiting, _) = adopt(&ws, "ann", "y\n");
    assert_eq!(waiting["outcome"], "nothing-to-adopt", "{waiting}");
    assert_eq!(waiting["leftOut"][0]["reason"], "proposal-waits");

    write(&ws.join(GIFTS), GIFTS_TEXT);
    land(&ws, "gifts");
    let (refused, _) = adopt(&ws, "ann", "y\n");
    assert_eq!(refused["reason"], "store-uncommitted", "{refused}");
    assert_eq!(refused["exitCode"], 37);
}

#[test]
fn no_agent_reaches_the_question() {
    let (_dir, ws) = repository("adopt-refused");
    edit(&ws, "10000 cents", "1 cent");
    commit_all(&ws, "merged by hand");
    let clean = git(&ws, &["status", "--porcelain"]);

    for input in ["", "y\n", "yes\n"] {
        let refused = run(&ws, NAPL, &["adopt"], &[], input);
        assert_eq!(refused.status.code(), Some(37));
        let body: Value = serde_json::from_slice(&refused.stdout).unwrap();
        assert_eq!(body["outcome"], "adopt-refused");
        assert_eq!(body["reason"], "no-controlling-terminal");
    }
    #[cfg(target_os = "linux")]
    for marker in ["CLAUDECODE", "CODEX_SANDBOX", "NAPL_HARNESS"] {
        let marked = common::terminal::run(NAPL, &["adopt"], &ws, &[(marker, "1")], "y\n");
        assert_eq!(marked.code, Some(37), "{}", marked.output);
        assert!(
            marked.output.contains(r#""reason":"harness-markers""#),
            "{}",
            marked.output
        );
    }
    for flag in ["--yes", "-y", "--force"] {
        assert_eq!(
            run(&ws, NAPL, &["adopt", flag], &[], "y\n").status.code(),
            Some(2),
            "{flag}"
        );
    }
    let mut session = napl::mcp::Session::new(Some(ws.clone()));
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}});
    let tools = napl::mcp::handle_line(&mut session, &list.to_string()).unwrap();
    assert!(!tools.to_string().contains("adopt"), "{tools}");
    assert_eq!(git(&ws, &["status", "--porcelain"]), clean);
    assert!(!ws.join(".napl/store/adopted").exists());
}
