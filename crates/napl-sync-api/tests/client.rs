#![cfg(feature = "it")]

mod common;

use common::service::*;
use napl_store::store_hash::verify_object;
use napl_sync::app::{run, Env};
use napl_sync::auth::login;
use napl_sync::config::{config_dir, data_dir};
use napl_sync::contract::CONTRACT;
use napl_sync::credentials::file_store;
use napl_sync::filter::for_invocation;
use napl_sync::http::new_http;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

struct Machine {
    root: PathBuf,
    env: Env,
}

impl Machine {
    fn new(service: &Service, scratch: &Scratch, root: &Path, principal: &str) -> Machine {
        let home = scratch.0.join(principal);
        let vars = BTreeMap::from([
            (
                "XDG_CONFIG_HOME".to_string(),
                home.join("config").display().to_string(),
            ),
            (
                "XDG_DATA_HOME".to_string(),
                home.join("data").display().to_string(),
            ),
        ]);
        std::fs::create_dir_all(root.join(".git")).expect("git");
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").expect("HEAD");
        let http = new_http().expect("http");
        let store = file_store(config_dir(&vars).expect("config dir"));
        let signed_in = login(&http, &store, &service.base, &mut |line| {
            let code = line.rsplit(' ').next().expect("a user code");
            let (ok, said) = operator(&service.infra, &["approve", code, "--principal", principal]);
            assert!(ok, "{said}");
        })
        .expect("the device login");
        assert_eq!(signed_in.principal, principal);
        let machine = Machine {
            root: root.to_path_buf(),
            env: Env {
                cwd: root.to_path_buf(),
                vars,
                exe: PathBuf::from("/usr/bin/napl-sync"),
            },
        };
        machine.sync(&["link", "--project", "p-a"], 0);
        machine
    }

    #[track_caller]
    fn sync(&self, args: &[&str], exit: i32) -> Value {
        let argv: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        let filter = for_invocation(&argv, &self.root);
        let reply = run(&argv, &self.env, Some(&*filter));
        assert_eq!(reply.exit_code, exit, "{args:?}: {}", reply.body);
        reply.body
    }

    fn decided_here(&self, decision: &str) {
        let data = data_dir(&self.env.vars, &self.root).expect("data dir");
        write(&data.join(format!("decisions/{decision}.json")), "{}");
    }
}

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
