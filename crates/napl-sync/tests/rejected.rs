mod support;

use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};

use napl::cli::run_cli;
use napl::proposals::{self, APPROVED, CONFLICT, REJECTED};
use napl::review::surfaces::decide_shown;
use napl::review::{
    decision_json, proposal_subject, record_policy_decision, undecided_policy, Probe,
};
use napl_store::hash::content_hash;
use serde_json::{json, Value};
use support::{writes, Fake, Repo};

const BASE: &str = "---\nmodule: greet\nkind: spec\n---\n# Greet\n\nThe greeting says hello.\n";

static DATA_HOME: Mutex<()> = Mutex::new(());

fn push(repo: &Repo) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_napl-sync"))
        .arg("push")
        .current_dir(repo.path())
        .env("XDG_CONFIG_HOME", &repo.config)
        .env("XDG_DATA_HOME", repo.path().join("data"))
        .env("NAPL_SYNC_CREDENTIALS", "file")
        .env_remove("NAPL_SYNC_TOKEN")
        .stdin(Stdio::null())
        .output()
        .expect("napl-sync runs");
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).expect("push answers JSON")
}

fn napl(repo: &Repo, args: &[&str]) -> Value {
    let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    let result = run_cli(repo.path(), &args);
    let body = serde_json::from_slice(&result.stdout).unwrap_or_default();
    assert_eq!(result.exit_code, 0, "napl {args:?}: {body}");
    body
}

fn listed_state(repo: &Repo, id: &str) -> Value {
    napl(repo, &["proposal", "list"])["proposals"]
        .as_array()
        .expect("proposals")
        .iter()
        .find(|proposal| proposal["id"] == id)
        .map(|proposal| proposal["state"].clone())
        .unwrap_or_default()
}

fn approve(repo: &Repo, id: &str, surface: &str) {
    let root = repo.path();
    let result = BASE.replace("says hello", "says hi");
    let draft = json!({
        "base": content_hash(BASE), "result": {"hash": content_hash(&result), "text": result},
        "module": "greet", "modulePath": "greet.napl", "ops": [], "attribution": [],
        "disposition": "amended", "rationale": "hi", "promptRefs": [], "resolves": null,
    });
    proposals::save_draft(root, id, &draft, BASE).expect("draft");
    let proposal = proposals::find(root, id).expect("drafted");
    let decision = decision_json(
        &proposal_subject(&proposal),
        "approved",
        "local-uid-1",
        surface,
        None,
    );
    if surface == "tty" {
        proposals::write_local_decision(root, &decision).expect("own decision");
    }
    proposals::record(root, &proposal, Some(&decision)).expect("approved");
}

#[test]
fn a_push_removes_the_hosted_ref_of_a_proposal_rejected_after_approval_and_no_other() {
    let _held = DATA_HOME.lock().unwrap_or_else(PoisonError::into_inner);
    let fake = Fake::start();
    let repo = Repo::logged_in(&fake);
    std::env::set_var("XDG_DATA_HOME", repo.path().join("data"));
    std::fs::write(repo.path().join("greet.napl"), BASE).unwrap();
    napl(&repo, &["add", "--module", "greet"]);
    napl(&repo, &["commit"]);
    approve(&repo, "p-turned", "tty");
    assert_eq!(listed_state(&repo, "p-turned"), APPROVED);

    let sent = push(&repo);
    assert_eq!(sent["proposals"][0]["result"], "pushed", "{sent}");
    assert!(fake.state().refs.contains_key("proposals/p-turned"));
    let elsewhere = fake.state().refs["proposals/p-turned"].clone();
    fake.state()
        .refs
        .insert("proposals/p-elsewhere".to_string(), elsewhere);

    std::fs::write(
        repo.path().join("greet.napl"),
        BASE.replace("says hello", "says good day"),
    )
    .unwrap();
    assert_eq!(listed_state(&repo, "p-turned"), CONFLICT);
    let clear = Probe {
        terminal: false,
        verifiable: true,
        markers: Vec::new(),
        ancestors: Vec::new(),
        elicitation: Vec::new(),
    };
    decide_shown(repo.path(), "p-turned", None, false, "ide", clear, None).expect("rejected");
    assert_eq!(listed_state(&repo, "p-turned"), REJECTED);

    let removed = push(&repo);
    assert_eq!(removed["outcome"], "pushed", "{removed}");
    assert_eq!(
        removed["proposals"],
        json!([{"id": "p-turned", "ref": "proposals/p-turned", "result": "removed"}])
    );
    assert!(!fake.state().refs.contains_key("proposals/p-turned"));
    assert!(fake.state().refs.contains_key("proposals/p-elsewhere"));

    let mark = fake.mark();
    let again = push(&repo);
    assert_eq!(again["outcome"], "up-to-date", "{again}");
    assert_eq!(again["proposals"], json!([]));
    assert!(writes(&fake.since(mark)).is_empty());
    assert!(!fake.state().refs.contains_key("proposals/p-turned"));
}

#[test]
fn a_proposal_only_the_policy_approved_never_leaves_the_machine() {
    let _held = DATA_HOME.lock().unwrap_or_else(PoisonError::into_inner);
    let fake = Fake::start();
    let repo = Repo::logged_in(&fake);
    std::env::set_var("XDG_DATA_HOME", repo.path().join("data"));
    std::fs::write(repo.path().join("greet.napl"), BASE).unwrap();
    napl(&repo, &["add", "--module", "greet"]);
    napl(&repo, &["commit"]);
    std::fs::write(
        repo.path().join(".napl/policy.json"),
        r#"{"v":1,"mode":"auto","autoGuards":{"forbidKinds":[]}}"#,
    )
    .unwrap();
    let subject = undecided_policy(repo.path()).expect("the new policy waits for a decision");
    let decision = decision_json(&subject, "approved", "local-uid-1", "tty", None);
    record_policy_decision(repo.path(), &subject, &decision).expect("policy decided");
    approve(&repo, "p-auto", "auto-policy");
    assert_eq!(listed_state(&repo, "p-auto"), APPROVED);

    let sent = push(&repo);
    assert_eq!(sent["proposals"], json!([]), "{sent}");
    assert!(!fake.state().refs.contains_key("proposals/p-auto"));

    approve(&repo, "p-auto", "tty");
    let sent = push(&repo);
    assert_eq!(sent["proposals"][0]["result"], "pushed", "{sent}");
}
