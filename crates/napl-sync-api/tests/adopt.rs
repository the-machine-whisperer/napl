#![cfg(feature = "it")]

mod common;

use common::machine::Machine;
use common::service::*;
use napl_store::store_hash::{envelope_bytes, ObjectKind};
use serde_json::{json, Value};
use std::io::Cursor;
use std::path::Path;
use std::process::Command;

fn committed(workspace: &Path) {
    for args in [
        vec!["init", "--quiet", "-b", "main"],
        vec!["add", "-A"],
        vec!["commit", "--quiet", "--allow-empty", "-m", "c"],
    ] {
        let done = Command::new("git")
            .args(&args)
            .current_dir(workspace)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.org")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.org")
            .output()
            .expect("git");
        assert!(done.status.success(), "{args:?}: {done:?}");
    }
}

fn adopted(workspace: &Path, person: &str) -> String {
    committed(workspace);
    let mut yes = Cursor::new("y\n");
    let done = napl::review::adopt(workspace, person, &mut yes, &mut Vec::new()).expect("adopted");
    let body: Value = serde_json::from_slice(&done.stdout).expect("json");
    assert_eq!(body["outcome"], "adopted", "{body}");
    committed(workspace);
    body["decision"].as_str().expect("a decision").to_string()
}

#[test]
fn a_push_from_a_project_with_an_adoption_goes_on_and_the_adoption_approves_no_landing() {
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
    let scratch = Scratch::new("adopt");
    let workspace = greeting_workspace(&scratch);
    adopted(&workspace, CAROL);
    let bob = Machine::new(&service, &scratch, &workspace, BOB);
    assert_eq!(bob.sync(&["push"], 0)["outcome"], "pushed");

    let strict = json!({"policy": {"v": 1, "review": {"approvers": ["role:reviewer"]}}});
    service
        .put_json("/v1/p/p-a/policy", &alice, strict)
        .expect(200);
    amend_base(&workspace, &scratch.0, "Say hello warmly.");
    let adoption = adopted(&workspace, CAROL);
    let refused = |when: &str| {
        let body = bob.sync(&["push"], 33);
        assert_eq!(
            body["serverOutcome"], "policy-unsatisfied",
            "{when}: {body}"
        );
        let landing = &body["policy"]["unapproved"][0];
        assert_eq!(landing["module"], "base", "{when}: {body}");
        assert_eq!(landing["reason"], "no-proposal", "{when}: {body}");
    };
    refused("the record stays in git");

    let store = napl::disk::open(&workspace);
    let (kind, payload) = napl::store_view::get_object(&store, &adoption).expect("the decision");
    assert_eq!(kind, ObjectKind::Decision);
    let carol = service.token(CAROL);
    service
        .put_object("p-a", &carol, &(adoption, envelope_bytes(kind, &payload)))
        .refused(422, "decision-invalid");
    refused("the decision was offered by the reviewer who made it");
    let held = service.admin_rows("select 1 from decisions where project = 'p-a'");
    assert!(held.is_empty(), "no adoption is a decision here");
}
