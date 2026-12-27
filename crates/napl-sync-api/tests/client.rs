#![cfg(feature = "it")]

mod common;

use common::machine::Machine;
use common::service::*;
use napl_store::store_hash::{verify_object, ObjectKind};
use napl_sync::contract::CONTRACT;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

#[test]
fn the_client_signs_in_and_syncs_a_real_store_and_its_approved_landing() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    for (principal, role) in [(BOB, "contributor"), (CAROL, "reviewer")] {
        service
            .put_json(
                &format!("/v1/p/p-a/members/{principal}"),
                &alice,
                json!({"role": role}),
            )
            .expect(200);
    }
    let scratch = Scratch::new("client");
    let workspace = greeting_workspace(&scratch);
    let bob = Machine::new(&service, &scratch, &workspace, BOB);
    let first = head_of(&workspace);
    let pushed = bob.sync(&["push"], 0);
    assert_eq!(
        (pushed["outcome"].as_str(), pushed["to"].as_str()),
        (Some("pushed"), Some(first.as_str()))
    );
    let closure = closure_of(&workspace);
    for name in &closure.code {
        service
            .get(&format!("/v1/p/p-a/objects/{name}"), Some(&alice))
            .refused(404, "object-absent");
    }
    let kinds = service.admin_rows("select distinct kind from objects order by kind");
    assert!(
        kinds.iter().all(|row| row.get::<_, &str>(0) != "surface"),
        "a surface holds code and stays here"
    );
    assert_eq!(bob.sync(&["push"], 0)["outcome"], "up-to-date");

    let strict = json!({"policy": {"v": 1, "review": {"approvers": ["role:reviewer"]}}});
    service
        .put_json("/v1/p/p-a/policy", &alice, strict)
        .expect(200);
    let checkout = scratch.0.join("checkout");
    copy_tree(&workspace, &checkout);
    let carol = Machine::new(&service, &scratch, &checkout, CAROL);
    let (_, approval) = approve(&workspace, "p-warm", "Say hello warmly.", CAROL);
    copy_tree(
        &workspace.join(".napl/store"),
        &checkout.join(".napl/store"),
    );
    amend_base(&workspace, &scratch.0, "Say hello warmly.");
    let early = bob.sync(&["push"], 33);
    assert_eq!(early["serverOutcome"], "policy-unsatisfied", "{early}");
    assert_eq!(
        early["policy"]["unapproved"][0]["reason"],
        "approvals-missing"
    );

    carol.sync(&["push"], 0);
    let still = bob.sync(&["push"], 33);
    assert_eq!(
        still["serverOutcome"], "policy-unsatisfied",
        "a decision carol only carries is not her approval: {still}"
    );
    carol.decided_here(&approval);
    let sent = carol.sync(&["push"], 0);
    assert_eq!(sent["proposals"][0]["result"], "decision-only", "{sent}");
    let landed = bob.sync(&["push"], 0);
    assert_eq!(landed["outcome"], "pushed", "{landed}");
    assert_eq!(landed["landings"], 1);

    let encoded: String = ".".bytes().map(|byte| format!("%{byte:02X}")).collect();
    let hosted = service
        .get(&format!("/v1/p/p-a/q?expr={encoded}"), Some(&alice))
        .expect(200)
        .json();
    assert_eq!(hosted["head"], head_of(&workspace));
    assert_eq!(hosted["modules"][0]["promptPath"], PROMPT);

    let pulled = carol.sync(&["pull"], 0);
    assert_eq!(pulled["relation"], "behind", "{pulled}");
    let store = napl::disk::open(&checkout);
    let fetched = napl::store_view::ObjectSource::envelope(&store, &head_of(&workspace))
        .expect("read")
        .expect("the pulled head");
    let snapshot = verify_object(&head_of(&workspace), &fetched).expect("verified");
    let snapshot: Value = serde_json::from_slice(&snapshot.payload).expect("json");
    assert_eq!(snapshot["contractVersion"], CONTRACT);
}

/// A person's `napl review` on this checkout: every item gets `answers`, in the
/// order it is asked.
fn review(workspace: &Path, person: &str, answers: &str) -> Value {
    let mut input = std::io::Cursor::new(answers.to_string());
    napl::review::conduct(workspace, person, &mut input, &mut Vec::new()).expect("reviewed")
}

/// A proposal shared in the store with nobody's decision on it.
fn share(workspace: &Path, id: &str, sentences: &str) -> String {
    let base = std::fs::read_to_string(workspace.join(PROMPT)).expect("prompt");
    let result = prompt_text(sentences);
    let draft = json!({
        "v": 1, "id": id, "module": "base", "modulePath": PROMPT, "disposition": "amended",
        "ops": [], "attribution": [], "promptRefs": [], "rationale": "r",
        "result": {"hash": napl_store::hash::content_hash(&result), "text": result},
    });
    napl::proposals::save_draft(workspace, id, &draft, &base).expect("a draft");
    let proposal = napl::proposals::find(workspace, id).expect("the proposal");
    napl::proposals::record(workspace, &proposal, None).expect("shared");
    proposal.object
}

fn local_decision(workspace: &Path) -> String {
    let held = napl::proposals::local_decisions(workspace);
    assert_eq!(held.len(), 1, "{held:?}");
    held[0].0.clone()
}

#[test]
fn only_an_approval_made_here_counts_and_a_second_approver_unlocks_the_push() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    for (principal, role) in [(BOB, "contributor"), (CAROL, "reviewer")] {
        service
            .put_json(
                &format!("/v1/p/p-a/members/{principal}"),
                &alice,
                json!({"role": role}),
            )
            .expect(200);
    }
    let scratch = Scratch::new("approvers");
    let workspace = greeting_workspace(&scratch);
    let bob = Machine::new(&service, &scratch, &workspace, BOB);
    bob.sync(&["push"], 0);
    let first = head_of(&workspace);
    let strict = json!({"policy": {"v": 1, "review": {"approvers": ["role:reviewer"]}}});
    service
        .put_json("/v1/p/p-a/policy", &alice, strict)
        .expect(200);

    let warm = "Say hello warmly. Wave goodbye.";
    let proposal = share(&workspace, "p-warm", warm);
    assert_eq!(
        review(&workspace, BOB, "y\n")["decisions"][0]["satisfied"],
        true
    );
    let bob_decision = local_decision(&workspace);
    let checkout = scratch.0.join("checkout");
    copy_tree(&workspace, &checkout);
    amend_base(&workspace, &scratch.0, warm);

    let early = bob.sync(&["push"], 33);
    assert_eq!(early["serverOutcome"], "policy-unsatisfied", "{early}");
    assert_eq!(
        early["policy"]["unapproved"][0]["reason"],
        "approvals-missing"
    );

    let automatic = frame(
        ObjectKind::Decision,
        &json!({"v": 1, "subject": {"kind": "proposal", "id": proposal}, "outcome": "approved",
                "principal": CAROL, "surface": "auto-policy", "at": "2026-12-26T00:00:00Z"}),
    );
    let carol_token = service.token(CAROL);
    service.upload("p-a", &carol_token, std::slice::from_ref(&automatic));
    let automated = bob.sync(&["push"], 33);
    assert_eq!(
        automated["serverOutcome"], "policy-unsatisfied",
        "{automated}"
    );

    let carol = Machine::new(&service, &scratch, &checkout, CAROL);
    let reviewed = review(&checkout, CAROL, "y\n");
    assert_eq!(
        reviewed["decisions"].as_array().unwrap().len(),
        1,
        "{reviewed}"
    );
    let carol_decision = local_decision(&checkout);
    assert_ne!(carol_decision, bob_decision);
    let sent = carol.sync(&["push"], 0);
    assert_eq!(sent["records"], false, "a reviewer moves nothing: {sent}");

    let landed = bob.sync(&["push"], 0);
    assert_eq!(
        (landed["outcome"].as_str(), landed["records"].as_bool()),
        (Some("pushed"), Some(true)),
        "{landed}"
    );
    let head = head_of(&workspace);

    amend_base(&workspace, &scratch.0, "Say hello warmly. Wave twice.");
    let unapproved = bob.sync(&["push"], 33);
    assert_eq!(
        unapproved["serverOutcome"], "policy-unsatisfied",
        "{unapproved}"
    );
    let token = service.token(BOB);
    for decision in [&bob_decision, &carol_decision] {
        let next = head_of(&workspace);
        let forged = forged_provenance(&transition_at_head(&workspace), &proposal, decision);
        service.upload("p-a", &token, std::slice::from_ref(&forged));
        service
            .cas(
                "p-a",
                &token,
                "branches/main",
                json!({"expected": head, "next": next, "closure": [next], "decisions": [decision]}),
            )
            .refused(403, "policy-unsatisfied");
    }

    service
        .cas(
            "p-a",
            &alice,
            "branches/main",
            json!({"expected": head, "next": first, "closure": [], "reset": true}),
        )
        .expect(200);
    let redo = scratch.0.join("redo");
    copy_tree(&checkout, &redo);
    amend_base(&redo, &scratch.0, warm);
    let closure = closure_of(&redo);
    service.upload("p-a", &token, &closure.objects);
    service.relay("p-a", &token, &closure.decisions);
    service.upload("p-a", &token, &closure.records);
    let next = head_of(&redo);
    assert_ne!(next, head);
    for decision in [&bob_decision, &carol_decision] {
        let reply = service.cas(
            "p-a",
            &token,
            "branches/main",
            json!({"expected": first, "next": next, "closure": [next], "decisions": [decision]}),
        );
        let refused = reply.refused(403, "policy-unsatisfied");
        assert_eq!(
            refused["policy"]["unapproved"][0]["reason"], "approvals-missing",
            "{refused}"
        );
    }
}

fn lay_contract_4(workspace: &Path) {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/migrate/contract-4.json");
    let recorded: Value =
        serde_json::from_slice(&std::fs::read(fixture).expect("fixture")).expect("json");
    for (path, held) in recorded["base"].as_object().expect("base") {
        let bytes = match held["text"].as_str() {
            Some(text) => text.as_bytes().to_vec(),
            None => held["hex"]
                .as_str()
                .expect("hex")
                .as_bytes()
                .chunks(2)
                .map(|pair| {
                    u8::from_str_radix(std::str::from_utf8(pair).expect("ascii"), 16).expect("hex")
                })
                .collect(),
        };
        let full = workspace.join(path);
        std::fs::create_dir_all(full.parent().expect("parent")).expect("dir");
        std::fs::write(full, bytes).expect("write");
    }
    for module in ["leaf", "middle", "top"] {
        write(
            &workspace.join(format!("crates/{module}/Cargo.toml")),
            "[package]\n",
        );
    }
}

fn piped(workspace: &Path, args: &[&str], input: &str) -> Vec<Value> {
    use std::io::Write as _;
    let mut child = std::process::Command::new(napl_binary())
        .args(args)
        .current_dir(workspace)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("napl runs");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("written");
    let output = child.wait_with_output().expect("napl ends");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("{line}")))
        .collect()
}

fn tool(workspace: &Path, name: &str, arguments: Value) -> Value {
    let open = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}});
    let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
    let replies = piped(workspace, &["mcp"], &format!("{open}\n{ready}\n{call}\n"));
    let result = replies.last().expect("a reply")["result"].clone();
    assert_eq!(result["isError"], false, "{name}: {result}");
    result["structuredContent"].clone()
}

fn prompted(workspace: &Path, text: &str) -> String {
    let payload = json!({"session_id": "s", "prompt": text, "cwd": workspace}).to_string();
    let reply = piped(workspace, &["hook", "claude-code", "prompt"], &payload);
    reply[0]["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .and_then(|context| context.split_once("this prompt is event "))
        .and_then(|(_, rest)| rest.get(..26))
        .expect("the note names the event")
        .to_string()
}

fn proposed(workspace: &Path, module: &str, ops: Value) -> String {
    let event = prompted(workspace, "change the spec");
    let answer = tool(
        workspace,
        "napl_propose",
        json!({"promptEventIds": [event], "disposition": "amended", "module": module,
               "rationale": format!("amend {module}"), "ops": ops}),
    );
    answer["proposalId"]
        .as_str()
        .expect("a proposal")
        .to_string()
}

fn without_promised(document: &mut Value) {
    for module in document["modules"].as_array_mut().expect("modules") {
        for file in module["files"].as_array_mut().expect("files") {
            if let Some(path) = file["path"].as_str() {
                *file = json!(path);
            }
        }
        for section in module["sections"].as_array_mut().expect("sections") {
            for file in section["files"].as_array_mut().expect("files") {
                file.as_object_mut().expect("file").remove("promised");
            }
        }
    }
    for verdict in document["state"]["awaitingDirection"]
        .as_array_mut()
        .expect("verdicts")
    {
        verdict.as_object_mut().expect("verdict").remove("promised");
    }
}

fn record_names(workspace: &Path, area: &str) -> BTreeMap<String, Vec<String>> {
    let Ok(entries) = std::fs::read_dir(workspace.join(".napl/store").join(area)) else {
        return BTreeMap::new();
    };
    let store = napl::disk::open(workspace);
    entries
        .map(|entry| {
            let path = entry.expect("entry").path();
            let mut names: Vec<String> = std::fs::read_to_string(&path)
                .expect("record")
                .split_whitespace()
                .filter(|name| {
                    let held = napl::store_view::ObjectSource::envelope(&store, name)
                        .expect("read")
                        .expect("present");
                    verify_object(name, &held).expect("verified").kind.as_wire() != "verdict-detail"
                })
                .map(str::to_string)
                .collect();
            names.sort();
            let name = path
                .file_name()
                .expect("name")
                .to_string_lossy()
                .into_owned();
            (name, names)
        })
        .collect()
}

#[test]
fn hosted_q_is_napl_q_shareable_on_a_migrated_store_but_for_what_is_promised() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice_token = service.token(ALICE);
    private_data();
    let scratch = Scratch::new("hosted");
    let workspace = scratch.0.join("ws");
    lay_contract_4(&workspace);
    std::fs::create_dir_all(workspace.join("docs/words")).expect("docs");
    std::fs::rename(
        workspace.join("rules.napl"),
        workspace.join("docs/words/rules.napl"),
    )
    .expect("a prompt off its default path");
    let (code, out) = cli(&workspace, &["migrate"]);
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));

    proposed(
        &workspace,
        "rules",
        json!([{"op": "add-sentence", "section": "tone", "text": "Every message names the reader."}]),
    );
    assert!(review(&workspace, "ann", "y\n")["decisions"][0]["landed"].is_string());

    let held = std::fs::read_to_string(workspace.join("crates/leaf/leaf.napl")).expect("leaf");
    proposed(
        &workspace,
        "leaf",
        json!([{"op": "add-section", "title": "Manners", "level": 2, "sentences": ["The leaf bows."]}]),
    );
    assert_eq!(
        review(&workspace, "ann", "y\n")["decisions"][0]["satisfied"],
        true
    );
    write(&workspace.join("crates/leaf/leaf.napl"), &held);

    let bundle = tool(&workspace, "napl_drift_bundle", json!({}));
    let items = bundle["items"].as_array().expect("items");
    let verdicts: Vec<Value> = items
        .iter()
        .filter(|item| item["sentenceRef"].as_str().expect("ref").starts_with("app#"))
        .map(|item| json!({"sentenceRef": item["sentenceRef"], "verdict": "code-deviates", "evidence": "it does not"}))
        .collect();
    assert_eq!(verdicts.len(), 2, "{bundle}");
    tool(
        &workspace,
        "napl_drift_verdict",
        json!({"bundleId": bundle["bundleId"], "verdicts": verdicts, "judge": {"harness": "h"}}),
    );
    let directed = review(&workspace, "ann", "u\ns\n");
    assert_eq!(
        directed["decisions"][0]["outcome"], "update-spec",
        "{directed}"
    );

    let event = prompted(&workspace, "do not say goodbye");
    tool(
        &workspace,
        "napl_note_decision",
        json!({"kind": "question", "question": "Should it wave?", "answerPromptEventId": event, "summary": "No."}),
    );

    napl::event_store::links::record_gap(&workspace, "no-hook-events", "for the test")
        .expect("a gap");
    let ann = Machine::new(&service, &scratch, &workspace, ALICE);
    let pushed = ann.sync(&["push"], 0);
    assert_eq!(pushed["records"], true, "{pushed}");
    let kinds: Vec<String> = service
        .admin_rows("select distinct kind from objects")
        .iter()
        .map(|row| row.get(0))
        .collect();
    for kind in ["migration", "provenance", "verdict", "proposal", "decision"] {
        assert!(kinds.iter().any(|have| have == kind), "{kind}: {kinds:?}");
    }
    for kind in [
        "verdict-detail",
        "line-map",
        "claim-lines",
        "surface",
        "receipt",
    ] {
        assert!(!kinds.iter().any(|have| have == kind), "{kind}: {kinds:?}");
    }

    let encoded: String = ".".bytes().map(|byte| format!("%{byte:02X}")).collect();
    let mut hosted = service
        .get(&format!("/v1/p/p-a/q?expr={encoded}"), Some(&alice_token))
        .expect(200)
        .json();
    let (code, out) = cli(&workspace, &["q", "--shareable", "."]);
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));
    let local: Value = serde_json::from_slice(&out).expect("json");
    assert_eq!(
        local["state"]["awaitingDirection"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "{local}"
    );
    assert_eq!(
        local["state"]["proposals"].as_array().unwrap().len(),
        2,
        "{local}"
    );
    let (_, plain) = cli(&workspace, &["q", ".state"]);
    let plain: Value = serde_json::from_slice(&plain).expect("json");
    assert!(plain["captureGaps"]["total"].as_u64() > Some(0), "{plain}");
    assert_eq!(plain["sync"]["relation"], "same", "{plain}");
    assert_eq!(local["state"]["captureGaps"]["total"], 0);
    assert!(local["state"].get("sync").is_none(), "{local}");
    without_promised(&mut hosted);
    for key in local.as_object().expect("document").keys() {
        if key == "state" {
            for member in local[key].as_object().expect("state").keys() {
                assert_eq!(hosted[key][member], local[key][member], "state.{member}");
            }
        }
        assert_eq!(hosted[key], local[key], "{key}");
    }
    assert_eq!(hosted, local);

    let asked = prompted(&workspace, "and may it bow");
    tool(
        &workspace,
        "napl_note_decision",
        json!({"kind": "question", "question": "Should it bow?", "answerPromptEventId": asked, "summary": "Yes."}),
    );
    let again = ann.sync(&["push"], 0);
    assert_eq!(
        (again["outcome"].as_str(), again["records"].as_bool()),
        (Some("pushed"), Some(true)),
        "{again}"
    );
    assert_eq!(again["from"], again["to"], "the branch did not move");
    let entry = service
        .get("/v1/p/p-a/refs/branches/main", Some(&alice_token))
        .expect(200)
        .json();
    let questions = entry["records"]
        .as_object()
        .expect("records")
        .keys()
        .filter(|path| path.starts_with("questions/"))
        .count();
    assert_eq!(questions, 2, "{entry}");
    assert_eq!(
        service
            .admin_rows("select 1 from audit where action = 'records.set'")
            .len(),
        1
    );
    assert_eq!(ann.sync(&["push"], 0)["outcome"], "up-to-date");
    for _ in 0..2 {
        let (ok, message) = operator(&service.infra, &["gc", "--older-than-days", "0"]);
        assert!(ok, "{message}");
    }
    let mut kept = service
        .get(&format!("/v1/p/p-a/q?expr={encoded}"), Some(&alice_token))
        .expect(200)
        .json();
    without_promised(&mut kept);
    assert_eq!(kept, local, "gc keeps what the records list");

    let clone = scratch.0.join("clone");
    copy_tree(&workspace, &clone);
    for area in ["provenance", "verdicts", "questions"] {
        std::fs::remove_dir_all(clone.join(".napl/store").join(area)).expect("records");
    }
    let other = Machine::new(&service, &scratch, &clone, ALICE);
    other.sync(&["pull"], 0);
    assert!(napl::proposals::local_decisions(&clone).is_empty());
    for area in ["provenance", "verdicts", "questions"] {
        assert_eq!(
            record_names(&clone, area),
            record_names(&workspace, area),
            "{area}"
        );
    }
    let (code, out) = cli(&clone, &["fsck"]);
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));
}

#[test]
fn a_shared_proposal_is_accepted_and_sends_no_claim_lines_and_no_salt() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    let scratch = Scratch::new("claims");
    let workspace = greeting_workspace(&scratch);
    write(
        &workspace.join("notes/notes.napl"),
        "---\nmodule: notes\nkind: anchored\ncovers: [\"notes/**\"]\n---\n# Notes\n\nA greeting is short.\n",
    );
    write(&workspace.join("notes/greet.py"), "LIMIT = 5\nNAME = 1\n");
    let (code, out) = cli(&workspace, &["add", "--module", "notes"]);
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));
    let (code, out) = cli(&workspace, &["commit"]);
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));
    let ann = Machine::new(&service, &scratch, &workspace, ALICE);

    let (_, status) = cli(&workspace, &["status", "--module", "notes"]);
    let status: Value = serde_json::from_slice(&status).expect("status");
    write(&workspace.join("notes/greet.py"), "LIMIT = 50\nNAME = 1\n");
    let event = prompted(&workspace, "raise the limit");
    let answer = tool(
        &workspace,
        "napl_propose",
        json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "a new bound", "module": "notes",
               "attribution": [{"sentence": status["plan"]["sentences"][0]["id"], "path": "notes/greet.py", "lines": [1, 1]}]}),
    );
    let id = answer["proposalId"].as_str().expect("a proposal");
    let proposal = napl::proposals::find(&workspace, id).expect("the proposal");
    let decision = napl::review::decision_json(
        &napl::review::proposal_subject(&proposal),
        "approved",
        ALICE,
        "tty",
        None,
    );
    let decided = napl::proposals::record(&workspace, &proposal, Some(&decision))
        .expect("shared")
        .expect("a decision");
    ann.decided_here(&decided);
    let store = napl::disk::open(&workspace);
    let stored = |name: &str| -> Value {
        let (_, payload) = napl::store_view::get_object(&store, name).expect("stored");
        serde_json::from_slice(&payload).expect("a JSON object")
    };
    let named = stored(&proposal.object)["claimLines"]["notes/greet.py"]
        .as_str()
        .expect("a claim-lines name")
        .to_string();
    let salt = stored(&named)["salt"].as_str().expect("a salt").to_string();
    let held = napl::store_view::ObjectSource::envelope(&store, &named)
        .expect("read")
        .expect("the record is in the store");

    let pushed = ann.sync(&["push"], 0);
    assert_eq!(pushed["proposals"][0]["result"], "pushed", "{pushed}");
    let hosted = |name: &str| -> String {
        let bytes = service
            .get(&format!("/v1/p/p-a/objects/{name}"), Some(&alice))
            .expect(200)
            .bytes
            .clone();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    assert!(
        hosted(&proposal.object).contains(&format!(
            "\"claimLines\":{{\"notes/greet.py\":\"{named}\"}}"
        )),
        "{}",
        hosted(&proposal.object)
    );
    let sent: Vec<String> = service
        .admin_rows("select hash from objects")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert!(sent.contains(&proposal.object), "{sent:?}");
    for name in &sent {
        assert!(!hosted(name).contains(&salt), "{name} holds the salt");
    }
    assert!(
        !service.logs().contains(&salt),
        "the service logged the salt"
    );
    service
        .get(&format!("/v1/p/p-a/objects/{named}"), Some(&alice))
        .refused(404, "object-absent");
    service
        .put_object("p-a", &alice, &(named, held))
        .refused(422, "kind-not-syncable");
}
