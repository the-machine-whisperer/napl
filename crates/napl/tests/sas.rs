mod common;

use common::{capture_prompt, head, local_area, napl, read, scratch, write, Scratch};
use napl::landing::{annotate, realize};
use napl::mcp::{handle_line, Session};
use napl::proposals;
use napl::review::{conduct, decision_json, proposal_subject};
use serde_json::{json, Value};
use std::collections::BTreeSet;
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

fn propose(root: &Path, rule: &str) -> String {
    let mut session = Session::new(Some(root.to_path_buf()));
    let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "sas", "version": "0"}}});
    handle_line(&mut session, &hello.to_string()).expect("initialize is answered");
    handle_line(
        &mut session,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
    );
    let event = capture_prompt(root, rule);
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "napl_propose", "arguments": {
        "promptEventIds": [event],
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
        &local_area(root).join(format!("proposals/{id}.json")),
    ))
    .unwrap();
    draft["result"]["text"].as_str().unwrap().to_string()
}

fn decide(root: &Path, id: &str, outcome: &str) -> String {
    let proposal = proposals::find(root, id).unwrap();
    let decision = decision_json(&proposal_subject(&proposal), outcome, "tester", "tty", None);
    if outcome == "rejected" {
        proposals::settle(root, &proposal, "rejected", None, json!({})).unwrap();
        return String::new();
    }
    proposals::record(root, &proposal, Some(&decision))
        .unwrap()
        .unwrap()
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
    assert_eq!(
        entry["files"],
        json!([format!(".napl/store/proposals/{id}")])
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
    realize(&root, &waiting).unwrap();
    let both = read(&root.join(PROMPT));
    assert!(both.contains(RULES[0]) && both.contains(RULES[1]), "{both}");
}

#[test]
fn annotating_an_entry_says_where_the_prose_went_or_why_it_did_not() {
    let (_dir, root) = baseline("sas-annotate");
    let id = propose(&root, RULES[0]);
    let entry = json!({"id": "d-x", "outcome": "approved"});
    let undecided = annotate(entry.clone(), &root, &id);
    assert!(
        undecided["unrealized"]
            .as_str()
            .unwrap()
            .contains("is proposed"),
        "{undecided}"
    );
    decide(&root, &id, "approved");
    let realized = annotate(entry, &root, &id);
    assert_eq!(realized["realized"], json!(PROMPT));
    assert_eq!(read(&root.join(PROMPT)), result_text(&root, &id));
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
    let proposal = &landed["outcomes"][0]["report"]["proposals"][0];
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
    assert_eq!(recorded["reported"]["proposals"][0]["id"], json!(id));
    assert_eq!(
        recorded["reported"]["proposals"][0]["decisions"],
        json!([decision])
    );
    let refs = recorded["reported"]["proposals"][0]["promptRefs"]
        .as_array()
        .unwrap();
    assert_eq!(refs.len(), 1);
    assert_eq!(
        refs[0]["id"],
        json!(proposals::find(&root, &id).unwrap().prompt_event_ids()[0])
    );
    assert_eq!(refs[0]["harness"], json!("claude-code"));
    assert!(
        !recorded.to_string().contains(RULES[0]),
        "no prompt text reaches a receipt"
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
    assert!(!root.join(".napl/store/provenance").exists());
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
        landed["outcomes"][0]["report"]["proposals"][0]["id"],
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
        landed["outcomes"][0]["report"].get("proposals").is_none(),
        "{landed}"
    );
    assert!(!root.join(".napl/store/provenance").exists());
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
    assert!(!root.join(".napl/store/provenance").exists());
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
    assert!(landed["outcomes"][0]["report"].get("proposals").is_none());
    assert_eq!(landed["pendingProposals"], json!([]));
    assert!(!root.join(".napl/store/provenance").exists());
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
        body["outcomes"][0]["report"].get("proposals").is_none(),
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
    assert!(!root.join(".napl/store/provenance").exists());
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
        landed["outcomes"][0]["report"].get("proposals").is_none(),
        "{landed}"
    );
    assert!(!root.join(".napl/store/provenance").exists());
    assert_eq!(state_of(&pending(&root), &id).as_deref(), Some("proposed"));
}

#[test]
fn conducting_a_review_realizes_the_approved_proposal_through_the_library_path() {
    let (_dir, root) = baseline("sas-conduct");
    let id = propose(&root, RULES[0]);
    let committed = read(&root.join(PROMPT));
    let mut answers = std::io::Cursor::new(b"y\n".to_vec());
    let mut prompts: Vec<u8> = Vec::new();
    let reviewed = conduct(&root, "tester", &mut answers, &mut prompts).unwrap();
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

fn at_a_terminal(root: &Path, answers: &str) -> Value {
    #[cfg(target_os = "linux")]
    {
        let home = common::data_home();
        let envs = [("XDG_DATA_HOME", home.to_str().unwrap())];
        let finished = common::terminal::run(
            env!("CARGO_BIN_EXE_napl"),
            &["review"],
            root,
            &envs,
            answers,
        );
        if finished.code == Some(0) {
            let answer = finished
                .output
                .lines()
                .find(|line| line.contains(r#""outcome":"reviewed""#))
                .and_then(|line| line.find("{\"").map(|at| line[at..].trim()))
                .unwrap_or_else(|| panic!("no review answer in {:?}", finished.output));
            return serde_json::from_str(answer).unwrap();
        }
        assert!(
            finished.output.contains(r#""reason":"harness-ancestor""#),
            "review refused for a reason other than an agent running these tests: {}",
            finished.output
        );
    }
    conduct(
        root,
        "tester",
        &mut std::io::Cursor::new(answers.to_string()),
        &mut Vec::new(),
    )
    .unwrap()
}

fn propose_response(root: &Path, ops: Value) -> Value {
    let mut session = Session::new(Some(root.to_path_buf()));
    let event = capture_prompt(root, "change the rules");
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "napl_propose", "arguments": {
        "promptEventIds": [event], "disposition": "amended", "module": "greeting", "rationale": "sas", "ops": ops,
    }}});
    let reply = handle_line(&mut session, &call.to_string()).expect("the call is answered");
    reply["result"]["structuredContent"].clone()
}

fn propose_ops(root: &Path, ops: Value) -> String {
    let drafted = propose_response(root, ops);
    drafted["proposalId"]
        .as_str()
        .unwrap_or_else(|| panic!("{drafted}"))
        .to_string()
}

fn first_sentence(root: &Path) -> (String, String) {
    let shape = napl::amend::outline(&read(&root.join(PROMPT)));
    let index = shape.sections_named("rules")[0];
    let sentence = shape.sentences_of(index)[0].clone();
    (sentence.id, sentence.text)
}

#[test]
fn two_stacked_proposals_are_approved_together_and_one_commit_lands_both_with_provenance() {
    let (_dir, root) = baseline("sas-stacked");
    let (first, second) = (propose(&root, RULES[0]), propose(&root, RULES[1]));
    let count = transitions(&root);
    let reviewed = at_a_terminal(&root, "a all\n");
    assert_eq!(
        reviewed["decisions"].as_array().unwrap().len(),
        2,
        "{reviewed}"
    );
    for decided in reviewed["decisions"].as_array().unwrap() {
        assert_eq!(decided["realized"], json!(PROMPT), "{reviewed}");
    }
    let prompt = read(&root.join(PROMPT));
    assert!(
        prompt.contains(RULES[0]) && prompt.contains(RULES[1]),
        "{prompt}"
    );
    let status = napl_value(&root, &["status"]);
    let states: Vec<&Value> = status["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| &entry["state"])
        .collect();
    assert_eq!(
        states,
        [&json!("approved-unrealized"), &json!("approved-unrealized")]
    );
    napl_value(&root, &["gc", "--apply"]);
    stage_greeting(&root);
    let landed = napl_value(&root, &["commit"]);
    let report = &landed["outcomes"][0]["report"];
    let mut ids: Vec<&str> = report["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect();
    ids.sort_unstable();
    let mut wanted = [first.as_str(), second.as_str()];
    wanted.sort_unstable();
    assert_eq!(ids, wanted, "{landed}");
    assert_eq!(transitions(&root), count + 1);
    assert_eq!(
        std::fs::read_dir(root.join(".napl/store/proposals"))
            .unwrap()
            .count(),
        0
    );
    napl_value(&root, &["gc", "--apply"]);
    let shown = napl(&root, &["cat-file", report["provenance"].as_str().unwrap()]);
    let provenance: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(provenance["transition"], report["transition"]);
    assert_eq!(provenance["proposals"].as_array().unwrap().len(), 2);
    for name in provenance["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .chain(provenance["decisions"].as_array().unwrap())
    {
        assert_eq!(
            napl(&root, &["cat-file", name.as_str().unwrap()]).exit_code,
            0
        );
    }
    assert_eq!(
        napl_value(&root, &["proposal", "show", &first])["state"],
        json!("landed")
    );
    assert_eq!(napl(&root, &["fsck"]).exit_code, 0);
}

#[test]
fn an_overlapping_proposal_reads_conflict_names_the_sentence_and_can_be_withdrawn() {
    let (_dir, root) = baseline("sas-conflict");
    let (id, text) = first_sentence(&root);
    let change = |to: &str| json!([{"op": "modify-sentence", "sentence": id, "text": to}]);
    let winner = propose_ops(&root, change("The first rule is one thing."));
    let loser = propose_ops(&root, change("The first rule is another thing."));
    decide(&root, &winner, "approved");
    realize(&root, &winner).unwrap();
    let shown = napl_value(&root, &["proposal", "show", &loser]);
    assert_eq!(shown["state"], json!("conflict"), "{shown}");
    let conflict = shown["conflicts"][0].to_string();
    assert!(conflict.contains(&text), "{conflict} names {text}");
    assert!(
        conflict.contains("one thing") && conflict.contains("another thing"),
        "{conflict}"
    );
    assert_eq!(
        napl_value(&root, &["proposal", "withdraw", &loser])["outcome"],
        json!("withdrawn")
    );
    assert_eq!(
        napl_value(&root, &["proposal", "show", &loser])["state"],
        json!("superseded")
    );
}

#[test]
fn auto_mode_lands_within_its_guards_once_a_person_approved_the_policy_and_waits_outside_them() {
    let (_dir, root) = baseline("sas-auto");
    write(
        &root.join(napl::review::POLICY_FILE),
        r#"{"v":1,"mode":"auto"}"#,
    );
    let early = propose(&root, "A name is trimmed first.");
    assert_eq!(
        state_of(&pending(&root), &early).as_deref(),
        Some("proposed"),
        "nobody approved the policy yet"
    );
    napl(&root, &["proposal", "withdraw", &early]);
    let reviewed = at_a_terminal(&root, "y\n");
    assert_eq!(
        reviewed["decisions"][0]["subject"]["kind"],
        json!("policy"),
        "{reviewed}"
    );
    let approved = propose_response(
        &root,
        json!([{"op": "add-sentence", "section": "rules", "text": RULES[0]}]),
    );
    assert_eq!(approved["outcome"], json!("proposed"), "{approved}");
    assert_eq!(approved["policy"]["mode"], json!("auto"), "{approved}");
    assert_eq!(
        approved["policy"]["needsApproval"],
        json!(false),
        "the policy approved it: {approved}"
    );
    assert!(
        approved["policy"]["approveHint"]
            .as_str()
            .unwrap()
            .contains("napl commit"),
        "{approved}"
    );
    let id = approved["proposalId"].as_str().unwrap().to_string();
    assert_eq!(
        state_of(&pending(&root), &id).as_deref(),
        Some("approved-unrealized")
    );
    assert!(read(&root.join(PROMPT)).contains(RULES[0]));
    let waiting = propose_response(
        &root,
        json!([{"op": "remove-sentence", "sentence": first_sentence(&root).0}]),
    );
    assert_eq!(waiting["policy"]["needsApproval"], json!(true), "{waiting}");
    let removal = waiting["proposalId"].as_str().unwrap().to_string();
    assert_eq!(
        state_of(&pending(&root), &removal).as_deref(),
        Some("proposed"),
        "a removal waits for a person"
    );
    stage_greeting(&root);
    let landed = napl_value(&root, &["commit"]);
    let proposal = &landed["outcomes"][0]["report"]["proposals"][0];
    assert_eq!(proposal["id"], json!(id), "{landed}");
    let decision = napl(
        &root,
        &["cat-file", proposal["decisions"][0].as_str().unwrap()],
    );
    let decision: Value = serde_json::from_slice(&decision.stdout).unwrap();
    assert_eq!(decision["surface"], json!("auto-policy"));
    assert!(decision.get("durationMs").is_none());
}

#[test]
fn fsck_is_healthy_after_a_person_approves_after_it_lands_and_for_a_teammate() {
    let (_dir, root) = baseline("sas-healthy");
    let id = propose(&root, RULES[0]);
    let reviewed = at_a_terminal(&root, "y\n");
    assert_eq!(
        reviewed["decisions"][0]["satisfied"],
        json!(true),
        "{reviewed}"
    );
    assert_healthy(&root);
    std::fs::remove_dir_all(local_area(&root)).unwrap();
    assert_eq!(
        state_of(&pending(&root), &id).as_deref(),
        Some("approved-unrealized")
    );
    assert_healthy(&root);
    stage_greeting(&root);
    assert_eq!(napl(&root, &["commit"]).exit_code, 0);
    assert_healthy(&root);
}

fn assert_healthy(root: &Path) {
    let report = napl_value(root, &["fsck"]);
    assert_eq!(report["healthy"], json!(true), "{report}");
    assert_eq!(napl(root, &["fsck"]).exit_code, 0);
}

fn findings(root: &Path) -> Vec<Value> {
    assert_ne!(napl(root, &["fsck"]).exit_code, 0);
    let report = napl_value(root, &["fsck"]);
    assert_eq!(report["healthy"], json!(false), "{report}");
    report["findings"].as_array().unwrap().clone()
}

fn packs(root: &Path) -> BTreeSet<PathBuf> {
    std::fs::read_dir(root.join(".napl/store/objects/pack"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}

#[test]
fn fsck_reports_an_approval_record_that_is_invalid_altered_or_gone() {
    let (_dir, root) = baseline("sas-damaged");
    let before = packs(&root);
    let id = propose(&root, RULES[0]);
    let decision = approve(&root, &id);
    assert_healthy(&root);

    let written = napl(&root, &["cat-file", &decision]).stdout;
    let foreign = String::from_utf8(written)
        .unwrap()
        .replace(r#""surface":"tty""#, r#""surface":"sas-rig""#);
    let store = root.join(".napl/store");
    let planted = napl_store::store_io::publish_object(
        &store,
        napl_store::store_hash::ObjectKind::Decision,
        foreign.as_bytes(),
        "test",
    )
    .unwrap();
    assert_ne!(planted, decision);
    let found = findings(&root);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0]["kind"], json!("invalid-record"));
    assert_eq!(found[0]["object"], json!(planted));
    std::fs::remove_file(
        store
            .join("objects")
            .join(&planted[..2])
            .join(&planted[2..]),
    )
    .unwrap();
    assert_healthy(&root);

    let added: Vec<PathBuf> = packs(&root).difference(&before).cloned().collect();
    let pack = added
        .iter()
        .find(|path| path.extension().is_some_and(|ext| ext == "naplpack"))
        .unwrap();
    let written = std::fs::read(pack).unwrap();
    let mut altered = written.clone();
    altered[written.len() / 2] ^= 1;
    rewrite(pack, &altered);
    let found = findings(&root);
    assert!(
        found.iter().any(|one| one["kind"] == json!("pack-damaged")),
        "{found:?}"
    );
    rewrite(pack, &written);
    assert_healthy(&root);

    added
        .iter()
        .for_each(|path| std::fs::remove_file(path).unwrap());
    let found = findings(&root);
    let gone = json!({"from": format!(".napl/store/proposals/{id}"), "kind": "missing-object", "missing": decision});
    assert!(found.contains(&gone), "{found:?}");
}

fn rewrite(path: &Path, bytes: &[u8]) {
    std::fs::remove_file(path).unwrap();
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn a_teammate_with_only_the_committed_records_sees_and_lands_the_approval() {
    let (_dir, root) = baseline("sas-teammate");
    let id = propose(&root, RULES[0]);
    let decision = approve(&root, &id);
    std::fs::remove_dir_all(local_area(&root)).unwrap();
    let entries = pending(&root);
    assert_eq!(
        state_of(&entries, &id).as_deref(),
        Some("approved-unrealized"),
        "{entries:?}"
    );
    stage_greeting(&root);
    let landed = napl_value(&root, &["commit"]);
    assert_eq!(
        landed["outcomes"][0]["report"]["proposals"][0]["decisions"],
        json!([decision]),
        "{landed}"
    );
}

#[test]
fn a_change_to_text_the_approver_saw_returns_the_approval_to_proposed_until_it_is_approved_again() {
    let (_dir, root) = baseline("sas-altered");
    let id = propose(&root, RULES[0]);
    let base = read(&root.join(PROMPT));
    let mut draft = proposals::local_drafts(&root).remove(0);
    draft["result"]["text"] = json!(base.replace("deps: []", "deps: [shout]"));
    proposals::save_draft(&root, &id, &draft, &base).unwrap();
    decide(&root, &id, "approved");
    assert_eq!(
        state_of(&pending(&root), &id).as_deref(),
        Some("approved-unrealized")
    );
    write(
        &root.join(PROMPT),
        &base.replace("deps: []", "deps: [farewell]"),
    );
    assert_eq!(state_of(&pending(&root), &id).as_deref(), Some("proposed"));
    let reviewed = conduct(
        &root,
        "tester",
        &mut std::io::Cursor::new("y\n"),
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(
        reviewed["decisions"][0]["realized"],
        json!(PROMPT),
        "{reviewed}"
    );
    assert!(read(&root.join(PROMPT)).contains("deps: [farewell, shout]"));
}

const PRICING: &str = "---\nmodule: pricing\nkind: anchored\ncovers: [\"pricing/**/*.py\"]\n---\n\n# Totals\n\nThe total of a cart is the sum of its item prices.\n\n# Discounts\n\nA discount takes a percentage off an amount.\n";
const CART: &str = "pricing/cart.py";
const FLOOR: &str = "A discount never takes the amount below zero.";
const ROUNDED: &str = "Totals are rounded to two decimals.";
const CAPPED: &str = "A discount is capped at 50 percent, whatever percent is passed in.";

fn cart(total: &str, discount: &str) -> String {
    format!("def total(items):\n    return {total}\n\n\ndef discount(amount, percent):\n    return {discount}\n")
}

fn propose_claiming(
    root: &Path,
    section: &str,
    text: &str,
    prompt_line: u32,
    lines: [u32; 2],
) -> String {
    let mut session = Session::new(Some(root.to_path_buf()));
    let event = capture_prompt(root, text);
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "napl_propose", "arguments": {
        "promptEventIds": [event], "disposition": "amended", "module": "pricing", "rationale": "sas",
        "ops": [{"op": "add-sentence", "section": section, "text": text}],
        "attribution": [{"sentence": {"promptLines": [prompt_line, prompt_line]}, "path": CART, "lines": lines}],
    }}});
    let reply = handle_line(&mut session, &call.to_string()).expect("the call is answered");
    reply["result"]["structuredContent"]["proposalId"]
        .as_str()
        .unwrap_or_else(|| panic!("{reply}"))
        .to_string()
}

struct Stacked {
    _dir: Scratch,
    root: PathBuf,
    first: String,
    reviewed: Value,
}

fn three_stacked_the_third_rewriting_the_first_line(label: &str, third: [u32; 2]) -> Stacked {
    let dir = scratch(label);
    let root = dir.root.join("ws");
    std::fs::create_dir_all(root.join(".napl")).unwrap();
    write(&root.join("pricing.napl"), PRICING);
    let sum = "sum(price for _, price in items)";
    let rounded = "round(sum(price for _, price in items), 2)";
    let floored = "max(0, amount - amount * percent / 100)";
    let capped = "max(0, amount - amount * min(percent, 50) / 100)";
    write(
        &root.join(CART),
        &cart(sum, "amount - amount * percent / 100"),
    );
    assert_eq!(napl(&root, &["add", "--module", "pricing"]).exit_code, 0);
    assert_eq!(napl_value(&root, &["commit"])["installed"], json!(1));

    write(&root.join(CART), &cart(sum, floored));
    let first = propose_claiming(&root, "discounts", FLOOR, 15, [6, 6]);
    write(&root.join(CART), &cart(rounded, floored));
    propose_claiming(&root, "totals", ROUNDED, 11, [2, 2]);
    write(&root.join(CART), &cart(rounded, capped));
    propose_claiming(&root, "discounts", CAPPED, 15, third);

    let reviewed = at_a_terminal(&root, "a all\n");
    let decisions = reviewed["decisions"].as_array().unwrap();
    assert_eq!(decisions.len(), 3, "{reviewed}");
    for decided in decisions {
        assert!(decided["landed"].is_string(), "{reviewed}");
    }
    let stored = napl::landing::committed_prompt(&napl::disk::open(&root), "pricing")
        .unwrap()
        .unwrap();
    for sentence in [FLOOR, ROUNDED, CAPPED] {
        assert!(stored.contains(sentence), "{sentence} in {stored}");
    }
    Stacked {
        _dir: dir,
        root,
        first,
        reviewed,
    }
}

fn blamed_cart(root: &Path) -> Vec<(Value, String)> {
    let mut claims: Vec<(Value, String)> = napl_value(root, &["blame", CART])["claims"]
        .as_array()
        .unwrap()
        .iter()
        .map(|claim| {
            (
                claim["lines"].clone(),
                claim["text"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    claims.sort_by_key(|(lines, text)| (lines.to_string(), text.clone()));
    claims
}

fn unclaimed_by_proposal(reviewed: &Value) -> Vec<(String, Value)> {
    reviewed["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|decided| {
            let listed = decided.get("unclaimed")?;
            Some((
                decided["proposal"].as_str().unwrap().to_string(),
                listed.clone(),
            ))
        })
        .collect()
}

#[test]
fn a_rewritten_claim_follows_the_lines_the_newer_proposal_claims_for_the_change() {
    let stacked = three_stacked_the_third_rewriting_the_first_line("sas-followed", [6, 6]);
    assert_eq!(
        unclaimed_by_proposal(&stacked.reviewed),
        [],
        "{}",
        stacked.reviewed
    );
    assert_eq!(
        blamed_cart(&stacked.root),
        [
            (json!([2, 2]), ROUNDED.to_string()),
            (json!([6, 6]), CAPPED.to_string()),
            (json!([6, 6]), FLOOR.to_string()),
        ]
    );
}

#[test]
fn a_rewritten_claim_no_newer_proposal_claims_is_reported_and_all_three_sentences_land() {
    let stacked = three_stacked_the_third_rewriting_the_first_line("sas-dropped", [5, 5]);
    let listed = unclaimed_by_proposal(&stacked.reviewed);
    assert_eq!(listed.len(), 1, "{}", stacked.reviewed);
    assert_eq!(listed[0].0, stacked.first, "{}", stacked.reviewed);
    let entries = listed[0].1.as_array().unwrap();
    assert_eq!(entries.len(), 1, "{}", stacked.reviewed);
    assert_eq!(entries[0]["path"], json!(CART), "{}", stacked.reviewed);
    assert_eq!(entries[0]["lines"], json!([6, 6]), "{}", stacked.reviewed);
    assert_eq!(
        entries[0]["sentence"],
        json!({"promptLines": [15, 15]}),
        "{}",
        stacked.reviewed
    );
    assert_eq!(
        blamed_cart(&stacked.root),
        [
            (json!([2, 2]), ROUNDED.to_string()),
            (json!([5, 5]), CAPPED.to_string()),
        ]
    );
}
