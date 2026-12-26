mod common;

use common::{head, napl, read, scratch, write, Scratch};
use napl::commit::landing::{annotate, realize};
use napl::event_store::links::{self, EventLookup};
use napl::event_store::{layout, record, writer};
use napl::mcp::{handle_line, Session};
use napl::review::{conduct, decision_json, load_policy_file, write_decision, Item, Subject};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const PROMPT: &str = "crates/greeting/greeting.napl";
const CODE: &str = "crates/greeting/src/api.rs";
const MODULES: [&str; 3] = ["greeting", "shout", "farewell"];

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/sas")
}

fn materialise(root: &Path) {
    let base = fixtures().join("workspace");
    let mut pending = vec![base.clone()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let relative = path
                .strip_prefix(&base)
                .unwrap()
                .to_string_lossy()
                .replace("dot-", ".");
            let target = relative
                .strip_suffix(".tmpl")
                .unwrap_or(&relative)
                .to_string();
            write(&root.join(target), &read(&path));
        }
    }
}

fn baseline(label: &str) -> (Scratch, PathBuf) {
    let dir = scratch(label);
    let root = dir.root.join("ws");
    std::fs::create_dir_all(root.join(".napl")).unwrap();
    materialise(&root);
    for module in MODULES {
        assert_eq!(
            napl(&root, &["add", "--module", module]).exit_code,
            0,
            "add {module}"
        );
    }
    let landed = napl_value(&root, &["commit"]);
    assert_eq!(landed["installed"], json!(3), "{landed}");
    (dir, root)
}

fn napl_value(root: &Path, args: &[&str]) -> Value {
    let result = napl(root, args);
    serde_json::from_slice(&result.stdout)
        .unwrap_or_else(|err| panic!("{args:?} printed no JSON: {err}"))
}

fn transitions(root: &Path) -> usize {
    napl_value(root, &["log"])["entries"]
        .as_array()
        .unwrap()
        .len()
}

fn regenerate(root: &Path, variant: u8) {
    write(
        &root.join(CODE),
        &read(&fixtures().join(format!("regenerations/{variant}.api.rs.tmpl"))),
    );
}

fn store_listing(root: &Path) -> Vec<(String, usize)> {
    let mut listing = Vec::new();
    for part in [
        ".napl/store/objects",
        ".napl/store/notes",
        ".napl/attribution",
    ] {
        let mut pending = vec![root.join(part)];
        while let Some(dir) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let bytes = std::fs::read(&path).unwrap();
                    listing.push((
                        path.strip_prefix(root).unwrap().display().to_string(),
                        bytes.len(),
                    ));
                }
            }
        }
    }
    listing.sort();
    listing
}

const RULES: [&str; 2] = [
    "An empty name makes the greeting address the world instead.",
    "A name longer than forty characters is cut at forty.",
];

const E1: &str = "01J00000000000000000000001";

fn seed_prompt_event(root: &Path) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let home =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("sas-data-{}", std::process::id()));
        std::env::set_var("XDG_DATA_HOME", home);
    });
    if matches!(
        links::lookup(root, &[E1.to_string()]).unwrap(),
        EventLookup::Known(_)
    ) {
        return;
    }
    let dir = layout::segments_dir(&links::data_dir(root).unwrap());
    let event = json!({"v": 1, "harness": "claude-code", "event": "prompt", "session": "s", "at": "t", "prompt": "seeded"});
    writer::create(&dir, "seed")
        .unwrap()
        .append(&record::event(E1, event))
        .unwrap();
}

fn propose(root: &Path, rule: &str) -> String {
    seed_prompt_event(root);
    let mut session = Session::new(Some(root.to_path_buf()));
    let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "sas", "version": "0"}}});
    handle_line(&mut session, &hello.to_string()).expect("initialize is answered");
    handle_line(
        &mut session,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
    );
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "napl_propose", "arguments": {
        "promptEventIds": [E1],
        "disposition": "amended",
        "module": "greeting",
        "rationale": "sas",
        "ops": [{"op": "add-sentence", "section": "rules", "text": rule}],
    }}});
    let reply = handle_line(&mut session, &call.to_string()).expect("the call is answered");
    let drafted = &reply["result"]["structuredContent"];
    assert_eq!(drafted["outcome"], json!("proposed"), "{reply}");
    drafted["proposalId"].as_str().unwrap().to_string()
}

fn result_text(root: &Path, id: &str) -> String {
    let draft: Value = serde_json::from_str(&read(
        &root.join(format!(".napl/drafts/proposals/{id}.json")),
    ))
    .unwrap();
    draft["result"]["text"].as_str().unwrap().to_string()
}

fn decide(root: &Path, id: &str, outcome: &str) -> String {
    let subject = Subject {
        kind: "proposal",
        id: id.to_string(),
    };
    write_decision(root, &decision_json(&subject, outcome, "tester", "sas")).unwrap()
}

fn approve(root: &Path, id: &str) -> String {
    let decision = decide(root, id, "approved");
    write(&root.join(PROMPT), &result_text(root, id));
    decision
}

fn pending(root: &Path) -> Vec<Value> {
    napl_value(root, &["commit"])["pendingProposals"]
        .as_array()
        .unwrap()
        .clone()
}

fn state_of(entries: &[Value], id: &str) -> Option<String> {
    entries
        .iter()
        .find(|entry| entry["id"] == json!(id))
        .map(|entry| entry["state"].as_str().unwrap().to_string())
}

fn stage_greeting(root: &Path) {
    regenerate(root, 1);
    assert_eq!(napl(root, &["add", "--module", "greeting"]).exit_code, 0);
}

#[test]
fn approval_leaves_the_store_and_the_proposal_is_approved_unrealized() {
    let (_dir, root) = baseline("sas-approve");
    let (before, count) = (head(&root), transitions(&root));
    let id = propose(&root, RULES[0]);
    assert_eq!(state_of(&pending(&root), &id).as_deref(), Some("proposed"));
    let decision = approve(&root, &id);
    assert_eq!(head(&root), before);
    assert_eq!(transitions(&root), count);
    let entries = pending(&root);
    assert_eq!(
        state_of(&entries, &id).as_deref(),
        Some("approved-unrealized")
    );
    let entry = entries
        .iter()
        .find(|entry| entry["id"] == json!(id))
        .unwrap();
    assert_eq!(entry["decisions"], json!([decision]));
    assert!(
        entry["files"].as_array().unwrap().len() >= 2,
        "the proposal and its decision are in the closure"
    );
    for file in entry["files"].as_array().unwrap() {
        assert!(root.join(file.as_str().unwrap()).is_file(), "{file}");
    }
    let status = napl_value(&root, &["status"]);
    let greeting = status["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["module"] == json!("greeting"))
        .unwrap();
    assert_eq!(greeting["pendingReason"], json!("source-changed"));
}

#[test]
fn realizing_an_approval_writes_the_approved_prose_and_nothing_else() {
    let (_dir, root) = baseline("sas-realize");
    let (id, waiting) = (propose(&root, RULES[0]), propose(&root, RULES[1]));
    let (before, count, committed) = (head(&root), transitions(&root), read(&root.join(PROMPT)));
    assert!(
        realize(&root, &id).is_err(),
        "a proposal nobody approved writes nothing"
    );
    assert_eq!(read(&root.join(PROMPT)), committed);
    decide(&root, &id, "approved");
    assert_eq!(
        read(&root.join(PROMPT)),
        committed,
        "a decision alone moves no prose"
    );
    assert_eq!(realize(&root, &id).unwrap(), PROMPT);
    assert_eq!(read(&root.join(PROMPT)), result_text(&root, &id));
    assert_eq!(
        realize(&root, &id).unwrap(),
        PROMPT,
        "realizing twice is a no-op"
    );
    assert_eq!((head(&root), transitions(&root)), (before, count));
    let greeting = napl_value(&root, &["status"]);
    let module = greeting["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["module"] == json!("greeting"))
        .unwrap();
    assert_eq!(module["pendingReason"], json!("source-changed"));
    assert_eq!(
        state_of(&pending(&root), &id).as_deref(),
        Some("approved-unrealized")
    );
    decide(&root, &waiting, "approved");
    let refused = realize(&root, &waiting).unwrap_err();
    assert!(
        refused.detail.contains("changed after"),
        "{}",
        refused.detail
    );
    assert_eq!(read(&root.join(PROMPT)), result_text(&root, &id));
}

#[test]
fn annotating_a_decision_realizes_only_an_approved_proposal() {
    let (_dir, root) = baseline("sas-annotate");
    let id = propose(&root, RULES[0]);
    let entry = json!({"id": "d-x", "outcome": "approved"});
    let waiting = annotate(entry.clone(), &root, "proposal", &id, false);
    assert_eq!(
        waiting, entry,
        "a decision that does not satisfy the policy writes nothing"
    );
    let policy = annotate(entry.clone(), &root, "policy", &id, true);
    assert_eq!(policy, entry, "only a proposal has prose to write");
    decide(&root, &id, "approved");
    let realized = annotate(entry.clone(), &root, "proposal", &id, true);
    assert_eq!(realized["realized"], json!(PROMPT));
    assert_eq!(read(&root.join(PROMPT)), result_text(&root, &id));
    write(
        &root.join(PROMPT),
        "---\nmodule: greeting\ndeps: []\ntargets: [rust]\n---\n# Moved\n",
    );
    let refused = annotate(entry, &root, "proposal", &id, true);
    assert!(
        refused["unrealized"]
            .as_str()
            .unwrap()
            .contains("changed after"),
        "{refused}"
    );
}

#[test]
fn commit_lands_prose_and_code_as_one_transition_naming_the_proposal_and_its_decision() {
    let (_dir, root) = baseline("sas-land");
    let id = propose(&root, RULES[0]);
    let decision = approve(&root, &id);
    let count = transitions(&root);
    stage_greeting(&root);
    let landed = napl_value(&root, &["commit"]);
    assert_eq!(
        landed["outcomes"][0]["outcome"],
        json!("success"),
        "{landed}"
    );
    let proposal = &landed["outcomes"][0]["report"]["proposal"];
    assert_eq!(proposal["id"], json!(id));
    assert_eq!(proposal["state"], json!("landed"));
    assert_eq!(proposal["decisions"], json!([decision]));
    assert_eq!(transitions(&root), count + 1);
    let receipt = napl(
        &root,
        &[
            "cat-file",
            landed["outcomes"][0]["report"]["receipt"].as_str().unwrap(),
        ],
    );
    let recorded: Value = serde_json::from_slice(&receipt.stdout).unwrap();
    assert_eq!(recorded["reported"]["proposal"]["id"], json!(id));
    assert_eq!(
        recorded["reported"]["proposal"]["decisions"],
        json!([decision])
    );
    assert_eq!(
        recorded["reported"]["proposal"]["promptRefs"],
        json!([{"id": E1}])
    );
    assert_eq!(read(&root.join(PROMPT)), result_text(&root, &id));
    let idle = napl_value(&root, &["commit"]);
    assert_eq!(idle["pendingProposals"], json!([]), "{idle}");
    assert_eq!(napl_value(&root, &["status"])["pending"], json!([]));
    assert_eq!(napl(&root, &["fsck"]).exit_code, 0);
}

#[test]
fn extra_prose_beyond_the_approval_is_refused_with_proposal_mismatch_and_writes_nothing() {
    let (_dir, root) = baseline("sas-mismatch");
    let id = propose(&root, RULES[0]);
    approve(&root, &id);
    let extra = format!(
        "{}\n- Every greeting is also appended to a log file.\n",
        result_text(&root, &id)
    );
    write(&root.join(PROMPT), &extra);
    stage_greeting(&root);
    let (before, listing, count) = (head(&root), store_listing(&root), transitions(&root));
    let refused = napl(&root, &["commit"]);
    let body: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(
        body["outcomes"][0]["outcome"],
        json!("proposal-mismatch"),
        "{body}"
    );
    assert_eq!(
        body["outcomes"][0]["report"]["approvedProposals"],
        json!([id])
    );
    assert_eq!(
        body["outcomes"][0]["report"]["blobsPublished"],
        json!(false)
    );
    assert_eq!(
        body["outcomes"][0]["report"]["semanticStatePublished"],
        json!(false)
    );
    assert_eq!(refused.exit_code, 20);
    assert_eq!(head(&root), before);
    assert_eq!(store_listing(&root), listing);
    assert_eq!(transitions(&root), count);
    assert!(!root.join(".napl/landed").exists());
    assert_eq!(
        state_of(&body["pendingProposals"].as_array().unwrap().clone(), &id).as_deref(),
        Some("approved-unrealized")
    );
    assert_eq!(napl(&root, &["fsck"]).exit_code, 0);
}

#[test]
fn a_pending_proposal_beside_an_approved_one_stays_pending_and_never_lands() {
    let (_dir, root) = baseline("sas-two");
    let approved = propose(&root, RULES[0]);
    let waiting = propose(&root, RULES[1]);
    assert_ne!(approved, waiting);
    approve(&root, &approved);
    let entries = pending(&root);
    assert_eq!(
        state_of(&entries, &approved).as_deref(),
        Some("approved-unrealized")
    );
    assert_eq!(state_of(&entries, &waiting).as_deref(), Some("proposed"));
    stage_greeting(&root);
    let landed = napl_value(&root, &["commit"]);
    assert_eq!(
        landed["outcomes"][0]["report"]["proposal"]["id"],
        json!(approved),
        "{landed}"
    );
    let after = pending(&root);
    assert_eq!(state_of(&after, &approved), None);
    assert_eq!(state_of(&after, &waiting).as_deref(), Some("proposed"));
}

#[test]
fn the_text_of_an_unapproved_proposal_cannot_stand_in_for_the_approved_one() {
    let (_dir, root) = baseline("sas-swap");
    let approved = propose(&root, RULES[0]);
    let waiting = propose(&root, RULES[1]);
    approve(&root, &approved);
    write(&root.join(PROMPT), &result_text(&root, &waiting));
    stage_greeting(&root);
    let refused = napl_value(&root, &["commit"]);
    assert_eq!(
        refused["outcomes"][0]["outcome"],
        json!("proposal-mismatch"),
        "{refused}"
    );
}

#[test]
fn a_rejected_proposal_is_not_pending_and_a_hand_edit_lands_without_provenance() {
    let (_dir, root) = baseline("sas-rejected");
    let id = propose(&root, RULES[0]);
    decide(&root, &id, "rejected");
    assert_eq!(state_of(&pending(&root), &id), None);
    write(&root.join(PROMPT), &result_text(&root, &id));
    stage_greeting(&root);
    let landed = napl_value(&root, &["commit"]);
    assert_eq!(
        landed["outcomes"][0]["outcome"],
        json!("success"),
        "{landed}"
    );
    assert!(
        landed["outcomes"][0]["report"].get("proposal").is_none(),
        "{landed}"
    );
    assert!(!root.join(".napl/landed").exists());
}

#[test]
fn a_capture_verb_commit_neither_lands_nor_refuses_a_proposal() {
    let (_dir, root) = baseline("sas-capture");
    let id = propose(&root, RULES[0]);
    approve(&root, &id);
    let edited = napl(
        &root,
        &[
            "edit",
            CODE,
            "--old-string",
            "Hello, {name}!",
            "--new-string",
            "Hello, dear {name}!",
        ],
    );
    assert_eq!(
        edited.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&edited.stdout)
    );
    assert_eq!(
        state_of(&pending(&root), &id).as_deref(),
        Some("approved-unrealized")
    );
    assert!(!root.join(".napl/landed").exists());
}

#[test]
fn a_workspace_without_proposals_commits_exactly_as_the_default_build_does() {
    let (_dir, root) = baseline("sas-plain");
    let edited = format!(
        "{}\n- A hand edit with no proposal behind it.\n",
        read(&root.join(PROMPT))
    );
    write(&root.join(PROMPT), &edited);
    stage_greeting(&root);
    let landed = napl_value(&root, &["commit"]);
    assert_eq!(
        landed["outcomes"][0]["outcome"],
        json!("success"),
        "{landed}"
    );
    assert!(landed["outcomes"][0]["report"].get("proposal").is_none());
    assert_eq!(landed["pendingProposals"], json!([]));
    assert!(!root.join(".napl/landed").exists());
}

#[test]
fn an_unreadable_policy_refuses_to_judge_any_proposal() {
    let (_dir, root) = baseline("sas-policy");
    let id = propose(&root, RULES[0]);
    approve(&root, &id);
    write(&root.join(napl::review::POLICY_FILE), "{not json");
    stage_greeting(&root);
    let refused = napl_value(&root, &["commit"]);
    assert_ne!(
        refused["outcomes"][0]["outcome"],
        json!("success"),
        "{refused}"
    );
    assert!(refused["pendingProposalsRefused"].is_string(), "{refused}");
}

#[test]
fn an_invalid_policy_refuses_a_module_with_a_proposal_and_not_one_without() {
    let (_dir, root) = baseline("sas-policy-scope");
    let id = propose(&root, RULES[0]);
    approve(&root, &id);
    write(
        &root.join(napl::review::POLICY_FILE),
        "{\"v\":1,\"bogusField\":true}",
    );
    let farewell = "crates/farewell/farewell.napl";
    write(
        &root.join(farewell),
        &format!(
            "{}\n- A farewell also names the hour.\n",
            read(&root.join(farewell))
        ),
    );
    assert_eq!(napl(&root, &["add", "--module", "farewell"]).exit_code, 0);
    let unrelated = napl(&root, &["commit"]);
    let body: Value = serde_json::from_slice(&unrelated.stdout).unwrap();
    assert_eq!(unrelated.exit_code, 0, "{body}");
    assert_eq!(body["outcomes"][0]["outcome"], json!("success"), "{body}");
    assert!(
        body["outcomes"][0]["report"].get("proposal").is_none(),
        "{body}"
    );
    stage_greeting(&root);
    let refused = napl(&root, &["commit"]);
    let body: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(refused.exit_code, 21, "{body}");
    assert_eq!(
        body["outcomes"][0]["outcome"],
        json!("invalid-receipt"),
        "{body}"
    );
    assert!(!root.join(".napl/landed").exists());
}

#[test]
fn one_approval_under_a_two_approval_policy_leaves_the_proposal_proposed_and_unlinked() {
    let (_dir, root) = baseline("sas-min-two");
    write(
        &root.join(napl::review::POLICY_FILE),
        "{\"v\":1,\"review\":{\"minApprovals\":2}}",
    );
    let id = propose(&root, RULES[0]);
    approve(&root, &id);
    assert_eq!(state_of(&pending(&root), &id).as_deref(), Some("proposed"));
    assert!(
        realize(&root, &id).is_err(),
        "an under-approved proposal writes nothing"
    );
    write(&root.join(PROMPT), &result_text(&root, &id));
    stage_greeting(&root);
    let landed = napl_value(&root, &["commit"]);
    assert_eq!(
        landed["outcomes"][0]["outcome"],
        json!("success"),
        "{landed}"
    );
    assert!(
        landed["outcomes"][0]["report"].get("proposal").is_none(),
        "{landed}"
    );
    assert!(!root.join(".napl/landed").exists());
    assert_eq!(state_of(&pending(&root), &id).as_deref(), Some("proposed"));
}

#[test]
fn conducting_a_review_realizes_the_approved_proposal_through_the_library_path() {
    let (_dir, root) = baseline("sas-conduct");
    let id = propose(&root, RULES[0]);
    let committed = read(&root.join(PROMPT));
    let (effective, _) = load_policy_file(&root).unwrap();
    let items = vec![Item {
        subject: Subject {
            kind: "proposal",
            id: id.clone(),
        },
        title: "amend greeting".to_string(),
    }];
    let mut answers = std::io::Cursor::new(b"y\n".to_vec());
    let mut prompts: Vec<u8> = Vec::new();
    let reviewed = conduct(
        &root,
        &effective,
        &items,
        "tester",
        &mut answers,
        &mut prompts,
    )
    .unwrap();
    let decided = &reviewed["decisions"][0];
    assert_eq!(decided["satisfied"], json!(true), "{reviewed}");
    assert_eq!(decided["realized"], json!(PROMPT), "{reviewed}");
    assert_ne!(read(&root.join(PROMPT)), committed);
    assert_eq!(read(&root.join(PROMPT)), result_text(&root, &id));
    assert_eq!(
        state_of(&pending(&root), &id).as_deref(),
        Some("approved-unrealized")
    );
}
