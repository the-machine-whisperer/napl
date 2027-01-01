#![cfg(feature = "it")]

mod common;

use common::service::*;
use napl_store::store_blocks::{segment, SEG_VERSION};
use napl_store::store_hash::ObjectKind;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

#[test]
fn the_device_flow_issues_rotates_and_revokes_tokens() {
    let service = Service::start();
    service.get("/readyz", None).expect(200);
    service
        .post("/v1/auth/device", None, json!({"client": "other"}))
        .refused(400, "usage");
    let (device, user) = service.device_code();
    assert_eq!(user.len(), 9);
    service.poll(&device).refused(400, "authorization-pending");
    service.poll(&device).refused(400, "slow-down");
    service.poll(&"0".repeat(64)).refused(400, "expired-token");
    std::thread::sleep(Duration::from_millis(5_200));
    let (ok, message) = operator(&service.infra, &["approve", &user, "--principal", ALICE]);
    assert!(ok, "{message}");
    let first = service.poll(&device).expect(200).json();
    assert_eq!(first["principal"], ALICE);
    assert_eq!(first["expiresIn"], 3600);
    service.poll(&device).refused(400, "expired-token");
    let access = first["accessToken"].as_str().expect("access");
    let refresh = first["refreshToken"].as_str().expect("refresh");
    let me = service.get("/v1/auth/me", Some(access)).expect(200).json();
    assert_eq!(me["principal"], ALICE);

    let (second_device, second_user) = service.device_code();
    service
        .post(
            "/v1/auth/device/approve",
            None,
            json!({"userCode": second_user}),
        )
        .refused(401, "unauthenticated");
    service
        .post(
            "/v1/auth/device/approve",
            Some(access),
            json!({"userCode": second_user}),
        )
        .expect(204);
    let bob_like = service.poll(&second_device).expect(200).json();
    assert_eq!(bob_like["principal"], ALICE);

    let rotated = service
        .post("/v1/auth/refresh", None, json!({"refreshToken": refresh}))
        .expect(200)
        .json();
    let new_access = rotated["accessToken"].as_str().expect("access").to_string();
    let new_refresh = rotated["refreshToken"]
        .as_str()
        .expect("refresh")
        .to_string();
    service.get("/v1/auth/me", Some(access)).expect(200);
    service.get("/v1/auth/me", Some(&new_access)).expect(200);
    service
        .post("/v1/auth/refresh", None, json!({"refreshToken": refresh}))
        .refused(401, "unauthenticated");
    service
        .get("/v1/auth/me", Some(&new_access))
        .refused(401, "unauthenticated");
    service
        .get("/v1/auth/me", Some(access))
        .refused(401, "unauthenticated");
    service
        .post(
            "/v1/auth/refresh",
            None,
            json!({"refreshToken": new_refresh}),
        )
        .refused(401, "unauthenticated");

    let other = service.token(BOB);
    for _ in 0..5 {
        service
            .post(
                "/v1/auth/device/approve",
                Some(&other),
                json!({"userCode": "BBBB-BBBB"}),
            )
            .refused(400, "expired-token");
    }
    service
        .post(
            "/v1/auth/device/approve",
            Some(&other),
            json!({"userCode": "BBBB-BBBB"}),
        )
        .refused(429, "slow-down");
    service
        .post("/v1/auth/revoke", Some(&other), json!({}))
        .expect(204);
    service
        .get("/v1/auth/me", Some(&other))
        .refused(401, "unauthenticated");

    let hashes = service.admin_rows("select hash from sessions union select hash from refresh_tokens union select device_hash from device_codes union select user_hash from device_codes");
    let stored: Vec<String> = hashes.iter().map(|row| row.get(0)).collect();
    for secret in [access, refresh, &device, &user.replace('-', "")] {
        assert!(
            !stored.iter().any(|value| value == secret),
            "a secret is stored in clear"
        );
    }
    let logs = service.logs();
    for secret in [
        access,
        refresh,
        new_access.as_str(),
        new_refresh.as_str(),
        device.as_str(),
        user.as_str(),
        ALICE,
    ] {
        assert!(
            !logs.contains(secret),
            "the log holds a secret or a principal"
        );
    }
    assert!(logs.contains("\"route\":\"/v1/auth/token\""), "{logs}");
}

#[test]
fn tenants_are_isolated_by_the_api_and_by_row_level_security() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    service.provision("org-2", "p-b", DAVE);
    let alice = service.token(ALICE);
    let dave = service.token(DAVE);
    let (objects, snapshot) = gen_snapshot("b", &[]);
    service.upload("p-b", &dave, &objects);
    service.upload("p-b", &dave, std::slice::from_ref(&snapshot));
    service
        .cas(
            "p-b",
            &dave,
            "branches/main",
            json!({"expected": null, "next": snapshot.0, "closure": [snapshot.0]}),
        )
        .expect(200);

    let object = format!("/v1/p/p-b/objects/{}", snapshot.0);
    let attempts: [(&str, &str, Option<Value>); 11] = [
        ("GET", "/v1/p/p-b/refs", None),
        ("GET", "/v1/p/p-b/refs/branches/main", None),
        ("GET", object.as_str(), None),
        ("PUT", object.as_str(), None),
        ("GET", "/v1/p/p-b/events?wait=0", None),
        ("GET", "/v1/p/p-b/members", None),
        ("GET", "/v1/p/p-b/policy", None),
        ("GET", "/v1/p/p-b/q?expr=.", None),
        ("POST", "/v1/p/p-b/tokens", Some(json!({"role": "ci"}))),
        (
            "POST",
            "/v1/p/p-b/objects:missing",
            Some(json!({"names": [snapshot.0]})),
        ),
        (
            "POST",
            "/v1/p/p-b/refs/branches/main:cas",
            Some(json!({"expected": null, "next": snapshot.0, "closure": []})),
        ),
    ];
    for (method, path, body) in &attempts {
        let body = body.as_ref().map(|body| body.to_string().into_bytes());
        service
            .send(method, path, Some(&alice), body)
            .refused(404, "project-absent");
    }

    let grant = service
        .post(
            "/v1/p/p-a/tokens",
            Some(&alice),
            json!({"role": "ci", "expiresIn": 600}),
        )
        .expect(200)
        .json();
    let ci = grant["token"].as_str().expect("token");
    service.get("/v1/p/p-a/refs", Some(ci)).expect(200);
    service
        .get("/v1/p/p-b/refs", Some(ci))
        .refused(404, "project-absent");
    service
        .get("/v1/p/p-a/members", Some(ci))
        .refused(403, "forbidden");
    service
        .get("/v1/p/p-a/refs", Some("nope"))
        .refused(401, "unauthenticated");
    service
        .get("/v1/p/p-a/refs", None)
        .refused(401, "unauthenticated");
    let me = service.get("/v1/auth/me", Some(&alice)).expect(200).json();
    assert_eq!(me["projects"], json!([{"project": "p-a", "role": "owner"}]));
    service
        .post("/v1/auth/revoke", Some(ci), json!({}))
        .expect(204);
    service
        .get("/v1/p/p-a/refs", Some(ci))
        .refused(401, "unauthenticated");

    service.runtime.block_on(async {
        let (client, connection) = tokio_postgres::connect(&service.infra.service_url(), tokio_postgres::NoTls)
            .await
            .expect("service login");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let role = client
            .query_one("select rolsuper or rolbypassrls from pg_roles where rolname = current_user", &[])
            .await
            .expect("role");
        assert!(!role.get::<_, bool>(0));
        for table in ["orgs", "projects", "members", "grants", "objects", "edges", "refs", "events", "audit"] {
            let count: i64 = client
                .query_one(&format!("select count(*) from {table}"), &[])
                .await
                .expect(table)
                .get(0);
            assert_eq!(count, 0, "{table} is visible without an org");
        }
        client.batch_execute("begin").await.expect("begin");
        client.query("select set_config('app.org', 'org-1', true)", &[]).await.expect("scope");
        let foreign: i64 = client
            .query_one("select count(*) from refs where project = 'p-b'", &[])
            .await
            .expect("refs")
            .get(0);
        assert_eq!(foreign, 0, "org-1 sees a ref of org-2");
        let written = client
            .execute(
                "insert into refs (org, project, name, value, updated_by) values ('org-2', 'p-b', 'branches/x', null, 'x')",
                &[],
            )
            .await;
        assert!(written.is_err(), "org-1 wrote a row of org-2");
        client.batch_execute("rollback").await.expect("rollback");
        for statement in ["set role napl", "alter table refs disable row level security", "drop policy tenant on refs"] {
            assert!(client.batch_execute(statement).await.is_err(), "{statement} is allowed");
        }
    });
}

#[test]
fn a_protected_ref_needs_an_approval_by_someone_other_than_the_author() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    let bob = service.token(BOB);
    let carol = service.token(CAROL);
    service
        .put_json(
            "/v1/p/p-a/members/bob%40example.org",
            &alice,
            json!({"role": "contributor"}),
        )
        .expect(200);
    service
        .put_json(
            &format!("/v1/p/p-a/members/{CAROL}"),
            &alice,
            json!({"role": "reviewer"}),
        )
        .expect(200);
    service
        .send(
            "DELETE",
            &format!("/v1/p/p-a/members/{ALICE}"),
            Some(&alice),
            None,
        )
        .refused(409, "last-owner");

    let strict = json!({"policy": {"v": 1, "review": {"approvers": ["role:reviewer"]}}});
    service
        .put_json("/v1/p/p-a/policy", &bob, strict.clone())
        .refused(403, "forbidden");
    let bad = service.put_json(
        "/v1/p/p-a/policy",
        &alice,
        json!({"policy": {"v": 1, "mod": "auto"}}),
    );
    assert_eq!(bad.refused(422, "policy-invalid")["field"], "mod");
    service
        .put_json("/v1/p/p-a/policy", &alice, strict)
        .expect(200);
    let stored = service
        .get("/v1/p/p-a/policy", Some(&bob))
        .expect(200)
        .json();
    assert_eq!(
        stored["policy"]["review"]["approvers"],
        json!(["role:reviewer"])
    );
    assert_eq!(stored["protectedRefs"], json!(["branches/*"]));

    let scratch = Scratch::new("policy");
    let workspace = greeting_workspace(&scratch);
    let first = head_of(&workspace);
    let mut body = json!({"expected": null, "next": first, "closure": [first]});
    service.upload("p-a", &bob, &closure_of(&workspace).objects);
    let refused = service
        .cas("p-a", &bob, "branches/main", body.clone())
        .refused(403, "policy-unsatisfied");
    assert_eq!(refused["policy"]["unapproved"][0]["reason"], "no-proposal");
    body["reset"] = json!(true);
    service
        .cas("p-a", &bob, "branches/main", body.clone())
        .refused(403, "forbidden");
    service
        .cas("p-a", &alice, "branches/main", body)
        .expect(200);

    let (proposal, approval) = approve(&workspace, "p-1", "Say hello warmly.", CAROL);
    let second = amend_base(&workspace, &scratch.0, "Say hello warmly.");
    let landed = closure_of(&workspace);
    service.upload("p-a", &bob, &landed.objects);
    service.relay("p-a", &bob, &landed.decisions);
    service.upload("p-a", &bob, &landed.records);
    let body = |decisions: Vec<&String>| json!({"expected": first, "next": second, "closure": [second], "decisions": decisions});
    let refused = |decisions: Vec<&String>, why: &str| {
        let reply = service.cas("p-a", &bob, "branches/main", body(decisions));
        let policy = reply.refused(403, "policy-unsatisfied")["policy"].clone();
        assert_eq!(policy["satisfiedBy"], json!([]), "{why}");
        assert_eq!(
            policy["unapproved"],
            json!([{"snapshot": second, "module": "base", "reason": "approvals-missing", "proposals": [proposal]}]),
            "{why}"
        );
    };
    refused(vec![], "no decision is named");
    refused(vec![&approval], "a relayed decision is nobody's approval");
    let own = decision(&proposal, "approved", BOB);
    let forged = decision(&proposal, "approved", CAROL);
    service.upload("p-a", &bob, &[own.clone(), forged.clone()]);
    refused(
        vec![&own.0, &forged.0],
        "the author approves under any name",
    );
    service
        .cas("p-a", &carol, "branches/main", body(Vec::new()))
        .refused(403, "forbidden");
    let (draft, _) = gen_snapshot("x", &[]);
    service
        .put_object("p-a", &carol, &draft[0])
        .refused(403, "forbidden");
    let other = decision(&"a".repeat(64), "approved", CAROL);
    service.upload("p-a", &carol, std::slice::from_ref(&other));
    refused(vec![&other.0], "an approval of another proposal");
    service.upload("p-a", &carol, &landed.decisions);
    service
        .cas("p-a", &bob, "branches/main", body(vec![&approval]))
        .expect(200);
    let snapshot = (second, ());
    let reset = json!({"expected": snapshot.0, "next": null, "closure": [], "reset": true});
    service
        .cas("p-a", &bob, "branches/main", reset.clone())
        .refused(403, "forbidden");
    service
        .cas("p-a", &alice, "branches/main", reset)
        .expect(200);

    let audited: Vec<String> = service
        .admin_rows("select distinct action from audit where project = 'p-a' order by action")
        .iter()
        .map(|row| row.get(0))
        .collect();
    for action in [
        "decision",
        "member.add",
        "policy.set",
        "ref.cas",
        "ref.reset",
    ] {
        assert!(
            audited.iter().any(|have| have == action),
            "no {action} row in {audited:?}"
        );
    }
}

#[test]
fn an_approval_lands_only_its_own_change_and_only_once() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    let bob = service.token(BOB);
    let carol = service.token(CAROL);
    for (principal, role) in [(BOB, "contributor"), (CAROL, "reviewer")] {
        service
            .put_json(
                &format!("/v1/p/p-a/members/{principal}"),
                &alice,
                json!({"role": role}),
            )
            .expect(200);
    }
    let scratch = Scratch::new("landing");
    let workspace = greeting_workspace(&scratch);
    let plain = "Say hello. Wave twice.";
    let mut head = head_of(&workspace);
    advance(&service, "p-a", &alice, "branches/main", &workspace, None).expect(200);
    let (_, early_approval) = approve(&workspace, "p-early", plain, CAROL);
    amend_base(&workspace, &scratch.0, plain);
    advance(
        &service,
        "p-a",
        &alice,
        "branches/main",
        &workspace,
        Some(&head),
    )
    .expect(200);
    head = head_of(&workspace);
    let strict = json!({"policy": {"v": 1, "review": {"approvers": ["role:reviewer"]}}});
    service
        .put_json("/v1/p/p-a/policy", &alice, strict)
        .expect(200);
    let spent = service.admin_rows("select decision, landing from spent_approvals");
    assert_eq!(spent.len(), 1, "a policy spends what already landed");
    assert_eq!(spent[0].get::<_, String>(0), early_approval);
    assert_eq!(spent[0].get::<_, String>(1), head);

    let send = |workspace: &Path, expected: &str, extra: &[Obj], decisions: &[&String]| {
        let closure = closure_of(workspace);
        service.upload("p-a", &bob, &closure.objects);
        service.relay("p-a", &bob, &closure.decisions);
        service.upload("p-a", &bob, &closure.records);
        service.upload("p-a", &bob, extra);
        let next = head_of(workspace);
        service.cas(
            "p-a",
            &bob,
            "branches/main",
            json!({"expected": expected, "next": next, "closure": [next], "decisions": decisions}),
        )
    };
    let reason = |reply: Reply| {
        reply.refused(403, "policy-unsatisfied")["policy"]["unapproved"][0]["reason"].clone()
    };

    let unproposed = scratch.0.join("unproposed");
    copy_tree(&workspace, &unproposed);
    amend_base(&unproposed, &scratch.0, "Say nothing at all.");
    assert_eq!(reason(send(&unproposed, &head, &[], &[])), "no-proposal");

    let (warm, warm_approval) = approve(&workspace, "p-warm", "Say hello warmly.", CAROL);
    service.upload("p-a", &carol, &closure_of(&workspace).decisions);
    let borrowed = forged_provenance(&transition_at_head(&unproposed), &warm, &warm_approval);
    service.upload("p-a", &bob, &closure_of(&workspace).objects);
    service.upload("p-a", &bob, &closure_of(&workspace).records);
    assert_eq!(
        reason(send(&unproposed, &head, &[borrowed], &[&warm_approval])),
        "not-the-approved-change"
    );

    amend_base(&workspace, &scratch.0, "Say hello warmly.");
    send(&workspace, &head, &[], &[&warm_approval]).expect(200);
    head = head_of(&workspace);

    let (_, back_approval) = approve(&workspace, "p-back", plain, CAROL);
    service.upload("p-a", &carol, &closure_of(&workspace).decisions);
    amend_base(&workspace, &scratch.0, plain);
    send(&workspace, &head, &[], &[&back_approval]).expect(200);
    head = head_of(&workspace);

    amend_base(&workspace, &scratch.0, "Say hello warmly.");
    let replayed = forged_provenance(&transition_at_head(&workspace), &warm, &warm_approval);
    let again = send(
        &workspace,
        &head,
        std::slice::from_ref(&replayed),
        &[&warm_approval],
    );
    assert_eq!(reason(again), "approvals-missing");
    let refs = service
        .get("/v1/p/p-a/refs/branches/main", Some(&bob))
        .expect(200)
        .json();
    assert_eq!(refs["value"], head.as_str());

    let fork = json!({"expected": null, "next": head, "closure": [head]});
    service
        .cas("p-a", &bob, "branches/feature", fork)
        .expect(200);
    let renewed = decision(&warm, "approved", CAROL);
    service.upload("p-a", &carol, std::slice::from_ref(&renewed));
    send(&workspace, &head, &[replayed], &[&renewed.0]).expect(200);
    head = head_of(&workspace);

    let topic = scratch.0.join("topic");
    copy_tree(&workspace, &topic);
    write_prompt(&topic, "other", &[], "## Other\nBe brief.");
    let polite =
        "---\nmodule: other\ndeps: []\ntargets: [rust]\n---\n## Other\nBe brief and polite.\n";
    let (_, other_approval) = approve_text(&topic, "p-other", "other", polite, CAROL);
    service.upload("p-a", &carol, &closure_of(&topic).decisions);
    write(&topic.join("crates/other/other.napl"), polite);
    land(&topic, &scratch.0, "other", "pub fn other() {}\n");
    let mine = closure_of(&topic);
    service.upload("p-a", &bob, &mine.objects);
    service.relay("p-a", &bob, &mine.decisions);
    service.upload("p-a", &bob, &mine.records);
    let theirs = head_of(&topic);
    let create = json!({"expected": null, "next": theirs, "closure": [theirs], "decisions": [other_approval]});
    service
        .cas("p-a", &bob, "branches/topic", create)
        .expect(200);

    let (_, wave_approval) = approve(&workspace, "p-wave", "Say hello warmly. Wave.", CAROL);
    service.upload("p-a", &carol, &closure_of(&workspace).decisions);
    amend_base(&workspace, &scratch.0, "Say hello warmly. Wave.");
    send(&workspace, &head, &[], &[&wave_approval]).expect(200);
    head = head_of(&workspace);

    copy_tree(
        &topic.join(".napl/store/objects"),
        &workspace.join(".napl/store/objects"),
    );
    let (code, out) = cli(&workspace, &["merge", "--repair-head", "--theirs", &theirs]);
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));
    let store = napl::disk::open(&workspace);
    let merged = head_of(&workspace);
    let states = |store: &napl::disk::Store, snapshot: &str| {
        napl::objects::snapshot_states(store, snapshot).expect("states")
    };
    let slipped = states(&napl::disk::open(&unproposed), &head_of(&unproposed));
    let mut table = states(&store, &merged);
    table.extend(slipped);
    let event = napl::objects::snapshot_event(&store, &merged).expect("event");
    let lineage = napl::objects::lineage_over(&store, &[&head, &theirs]).expect("lineage");
    let mut body = napl::objects::snapshot_json(&event, &table, &lineage);
    body["parents"] = json!([head, theirs]);
    let slipped = frame(ObjectKind::Snapshot, &body);
    service.upload("p-a", &bob, &closure_of(&workspace).objects);
    service.upload("p-a", &bob, std::slice::from_ref(&slipped));
    let sneak = json!({"expected": head, "next": slipped.0, "closure": [slipped.0]});
    assert_eq!(
        reason(service.cas("p-a", &bob, "branches/main", sneak)),
        "merge-differs"
    );
    send(&workspace, &head, &[], &[]).expect(200);
}

fn local_q(workspace: &Path, expr: &str) -> Vec<u8> {
    let (code, out) = cli(workspace, &["q", "--shareable", expr]);
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));
    out
}

fn hosted_q(service: &Service, project: &str, token: &str, expr: &str) -> Reply {
    let encoded: String = expr.bytes().map(|byte| format!("%{byte:02X}")).collect();
    service.get(
        &format!("/v1/p/{project}/q?ref=branches/main&expr={encoded}"),
        Some(token),
    )
}

#[test]
fn hosted_q_matches_local_napl_q_and_marks_promised_code() {
    let service = Service::start();
    service.provision("org-1", "full", ALICE);
    service.provision("org-1", "partial", ALICE);
    let alice = service.token(ALICE);
    let scratch = Scratch::new("q");
    let workspace = greeting_workspace(&scratch);
    write_prompt(
        &workspace,
        "consumer",
        &["base"],
        "## Use\nUse the greeting.",
    );
    land(&workspace, &scratch.0, "consumer", "pub fn shout() {}\n");

    let first_head = head_of(&workspace);
    advance(&service, "full", &alice, "branches/main", &workspace, None).expect(200);
    write_prompt(
        &workspace,
        "base",
        &[],
        "## Greeting\nSay hello warmly. Wave goodbye.",
    );
    land(
        &workspace,
        &scratch.0,
        "base",
        "pub fn greet() -> u8 { 2 }\n",
    );
    advance(
        &service,
        "full",
        &alice,
        "branches/main",
        &workspace,
        Some(&first_head),
    )
    .expect(200);

    for expr in [
        ".head",
        ".modules[].name",
        ".history | length",
        ".state.modules[] | .pending",
    ] {
        let hosted = hosted_q(&service, "full", &alice, expr);
        hosted.expect(200);
        let local = local_q(&workspace, expr);
        assert_eq!(hosted.text(), String::from_utf8_lossy(&local), "{expr}");
    }
    hosted_q(&service, "full", &alice, "env").refused(400, "query-error");
    hosted_q(&service, "full", &alice, "$ENV.HOME").refused(400, "query-error");
    hosted_q(&service, "full", &alice, "(").refused(400, "query-error");
    hosted_q(&service, "full", &alice, "def spin: spin; spin").refused(413, "resource-limit");
    hosted_q(&service, "full", &alice, "range(100000) | \"x\" * 1000")
        .refused(413, "resource-limit");
    let empty = service.get("/v1/p/full/q?ref=branches/none&expr=.head", Some(&alice));
    assert_eq!(empty.expect(200).text(), "null\n");
    service
        .get("/v1/p/full/q?ref=proposals/x&expr=.", Some(&alice))
        .refused(400, "ref-name-invalid");

    let closure = closure_of(&workspace);
    let uploaded: Vec<Obj> = closure
        .objects
        .iter()
        .filter(|(name, _)| !closure.code.contains(name))
        .cloned()
        .collect();
    service.upload("partial", &alice, &uploaded);
    let head = head_of(&workspace);
    let promised: Vec<&String> = closure.code.iter().collect();
    service
        .cas(
            "partial",
            &alice,
            "branches/main",
            json!({"expected": null, "next": head, "closure": [head], "promised": promised}),
        )
        .expect(200);
    let hosted = hosted_q(&service, "partial", &alice, ".");
    hosted.expect(200);
    let mut document = hosted.json();
    let mut seen = 0;
    for module in document["modules"].as_array_mut().expect("modules") {
        for file in module["files"].as_array_mut().expect("files") {
            assert!(
                closure
                    .code
                    .contains(file["promised"].as_str().expect("promised")),
                "{file}"
            );
            *file = file["path"].clone();
            seen += 1;
        }
        for section in module["sections"].as_array_mut().expect("sections") {
            for file in section["files"].as_array_mut().expect("files") {
                assert!(file["promised"].is_string());
                file.as_object_mut().expect("object").remove("promised");
            }
        }
    }
    assert!(seen >= 2);
    assert_eq!(
        document,
        serde_json::from_slice::<Value>(&local_q(&workspace, ".")).expect("local")
    );
    hosted_q(&service, "partial", &alice, ".modules[0].files[0]").expect(200);
}

fn conflict_refs(
    service: &Service,
    project: &str,
    token: &str,
    wanted: usize,
) -> BTreeMap<String, String> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let refs = service
            .get(&format!("/v1/p/{project}/refs"), Some(token))
            .expect(200)
            .json();
        let found: BTreeMap<String, String> = refs["refs"]
            .as_array()
            .expect("refs")
            .iter()
            .map(|entry| {
                (
                    entry["ref"].as_str().expect("ref").to_string(),
                    entry["value"].as_str().expect("value").to_string(),
                )
            })
            .collect();
        let conflicts = found
            .keys()
            .filter(|name| name.starts_with("conflicts/"))
            .count();
        if conflicts == wanted {
            return found;
        }
        assert!(
            Instant::now() < deadline,
            "{conflicts} conflict refs, wanted {wanted}: {}",
            service.logs()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn sentence_id(source: &str, needle: &str) -> String {
    let span = segment(source, SEG_VERSION)
        .sub_spans
        .into_iter()
        .find(|span| source[span.byte_start as usize..span.byte_end as usize].contains(needle))
        .expect("the sentence");
    format!(
        "{}.{}:{}",
        span.parent_atom_index,
        span.sub_index,
        &span.content_hash[..16]
    )
}

#[test]
fn the_merge_preview_writes_conflict_refs_and_never_a_branch() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    let scratch = Scratch::new("merge");
    let workspace = greeting_workspace(&scratch);
    let base_head = head_of(&workspace);
    let base_prompt =
        std::fs::read_to_string(workspace.join("crates/base/base.napl")).expect("prompt");
    let fork = scratch.0.join("fork");
    copy_tree(&workspace, &fork);
    write_prompt(
        &workspace,
        "base",
        &[],
        "## Greeting\nSay hi. Wave goodbye.",
    );
    land(
        &workspace,
        &scratch.0,
        "base",
        "pub fn greet() -> u8 { 2 }\n",
    );
    write_prompt(&fork, "base", &[], "## Greeting\nSay howdy. Wave goodbye.");
    land(&fork, &scratch.0, "base", "pub fn greet() -> u8 { 3 }\n");

    service.upload("p-a", &alice, &closure_of(&workspace).objects);
    let body = json!({"expected": null, "next": base_head, "closure": [base_head]});
    service
        .cas("p-a", &alice, "branches/main", body)
        .expect(200);
    advance(
        &service,
        "p-a",
        &alice,
        "branches/main",
        &workspace,
        Some(&base_head),
    )
    .expect(200);
    advance(&service, "p-a", &alice, "branches/feature", &fork, None).expect(200);
    let refs = conflict_refs(&service, "p-a", &alice, 1);
    assert_eq!(refs["branches/main"], head_of(&workspace));
    assert_eq!(refs["branches/feature"], head_of(&fork));
    let report = refs
        .iter()
        .find(|(name, _)| name.starts_with("conflicts/"))
        .expect("conflict")
        .1;
    let report = service
        .get(&format!("/v1/p/p-a/objects/{report}"), Some(&alice))
        .expect(200)
        .text();
    assert!(
        report.contains("\"source\":\"branches/feature\"")
            && report.contains("\"level\":\"sentence\""),
        "{report}"
    );

    let proposal = frame(
        ObjectKind::Proposal,
        &json!({"v": 1, "base": base_head, "module": "base", "disposition": "amended", "rationale": "r",
            "ops": [{"op": "modify-sentence", "sentence": sentence_id(&base_prompt, "hello"), "text": "Say yo."}],
            "attribution": [], "promptRefs": []}),
    );
    let approval = decision(&proposal.0, "approved", ALICE);
    service.upload("p-a", &alice, std::slice::from_ref(&approval));
    service.upload("p-a", &alice, std::slice::from_ref(&proposal));
    let body = json!({"expected": null, "next": proposal.0, "closure": [proposal.0], "decisions": [approval.0]});
    service
        .cas("p-a", &alice, "proposals/pr-1", body)
        .expect(200);
    conflict_refs(&service, "p-a", &alice, 2);

    let conflict = service.cas(
        "p-a",
        &alice,
        "conflicts/x",
        json!({"expected": null, "next": base_head, "closure": []}),
    );
    conflict.refused(403, "ref-server-owned");
    let reset =
        json!({"expected": head_of(&fork), "next": base_head, "closure": [], "reset": true});
    service
        .cas("p-a", &alice, "branches/feature", reset)
        .expect(200);
    let refs = conflict_refs(&service, "p-a", &alice, 1);
    assert_eq!(refs["branches/main"], head_of(&workspace));
    let moved_by_worker: i64 = service.admin_rows(
        "select count(*) from audit where actor = 'merge-worker' and target like 'branches/%'",
    )[0]
    .get(0);
    assert_eq!(moved_by_worker, 0);
}

fn occurrences(service: &Service, needle: &str) -> Vec<String> {
    let columns = service.admin_rows(
        "select table_name::text, column_name::text from information_schema.columns \
         where table_schema = 'public' order by 1, 2",
    );
    let mut found = Vec::new();
    for column in &columns {
        let (table, name): (String, String) = (column.get(0), column.get(1));
        let sql = format!("select count(*) from {table} where position('{needle}' in coalesce(\"{name}\"::text, '')) > 0");
        let count: i64 = service.admin_rows(&sql)[0].get(0);
        if count > 0 {
            found.push(format!("{table}.{name}={count}"));
        }
    }
    found
}

#[test]
fn erasure_leaves_tombstones_only_and_gc_drops_unreachable_objects() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    let bob_session = service.sign_in(BOB);
    let bob = bob_session["accessToken"]
        .as_str()
        .expect("token")
        .to_string();
    service
        .put_json(
            &format!("/v1/p/p-a/members/{BOB}"),
            &alice,
            json!({"role": "owner"}),
        )
        .expect(200);
    let grant = service
        .post("/v1/p/p-a/tokens", Some(&bob), json!({"role": "ci"}))
        .expect(200)
        .json();
    let grant = grant["token"].as_str().expect("a grant").to_string();
    service.get("/v1/p/p-a/refs", Some(&grant)).expect(200);

    let (objects, first) = gen_snapshot("one", &[]);
    service.upload("p-a", &bob, &objects);
    service.upload("p-a", &bob, std::slice::from_ref(&first));
    let proposal = frame(
        ObjectKind::Proposal,
        &json!({"v": 1, "base": first.0, "module": "m", "ops": [], "attribution": [], "disposition": "amended", "rationale": "r",
            "promptRefs": [{"id": "01J", "hmac": "h", "harness": "claude-code", "session": "s", "excerpt": "an excerpt"}]}),
    );
    let approval = decision(&proposal.0, "approved", BOB);
    service.upload("p-a", &bob, std::slice::from_ref(&approval));
    service.upload("p-a", &bob, std::slice::from_ref(&proposal));
    let body =
        json!({"expected": null, "next": first.0, "closure": [first.0], "decisions": [approval.0]});
    service.cas("p-a", &bob, "branches/main", body).expect(200);
    let policy = json!({"policy": {"v": 1, "review": {"approvers": ["author", format!("principal:{BOB}")]}}});
    service
        .put_json("/v1/p/p-a/policy", &bob, policy)
        .expect(200);
    assert_eq!(service.admin_rows("select 1 from prompt_refs").len(), 1);
    service.admin_rows("update prompt_refs set created_at = now() - interval '2 days'");
    let (ok, message) = operator(&service.infra, &["gc"]);
    assert!(ok, "{message}");
    assert_eq!(
        service.admin_rows("select 1 from prompt_refs").len(),
        1,
        "90 days is the default retention"
    );

    let (ok, message) = operator(&service.infra, &["erase", "--principal", BOB]);
    assert!(ok, "{message}");
    assert_eq!(occurrences(&service, BOB), Vec::<String>::new());
    assert_eq!(service.admin_rows("select 1 from prompt_refs").len(), 0);
    let erased =
        service.admin_rows("select target from audit where action = 'erase' and project = 'p-a'");
    let tombstone: String = erased[0].get(0);
    assert!(tombstone.starts_with("erased:"), "{tombstone}");
    let members = service
        .get("/v1/p/p-a/members", Some(&alice))
        .expect(200)
        .json();
    assert!(members["members"]
        .as_array()
        .expect("members")
        .iter()
        .any(|member| member["principal"] == tombstone.as_str()));
    service
        .get("/v1/auth/me", Some(&bob))
        .refused(401, "unauthenticated");
    service
        .get("/v1/p/p-a/refs", Some(&bob))
        .refused(401, "unauthenticated");
    service
        .get("/v1/p/p-a/refs", Some(&grant))
        .refused(401, "unauthenticated");
    let refresh = bob_session["refreshToken"].as_str().expect("refresh");
    service
        .post("/v1/auth/refresh", None, json!({"refreshToken": refresh}))
        .refused(401, "unauthenticated");

    service
        .put_json("/v1/p/p-a/policy", &alice, json!({"policy": {"v": 1}}))
        .expect(200);
    let (more, second) = gen_snapshot("two", &[&first.0]);
    service.upload("p-a", &alice, &more);
    service.upload("p-a", &alice, std::slice::from_ref(&second));
    service
        .cas(
            "p-a",
            &alice,
            "branches/main",
            json!({"expected": first.0, "next": second.0, "closure": [second.0]}),
        )
        .expect(200);
    service
        .cas(
            "p-a",
            &alice,
            "branches/main",
            json!({"expected": second.0, "next": first.0, "closure": [], "reset": true}),
        )
        .expect(200);
    let (ok, kept) = operator(&service.infra, &["gc"]);
    assert!(ok && kept.contains("deleted 0"), "{kept}");
    let (ok, dropped) = operator(&service.infra, &["gc", "--older-than-days", "0"]);
    assert!(ok && !dropped.contains("deleted 0"), "{dropped}");
    service
        .get(&format!("/v1/p/p-a/objects/{}", second.0), Some(&alice))
        .refused(404, "object-absent");
    service
        .get(&format!("/v1/p/p-a/objects/{}", first.0), Some(&alice))
        .expect(200);
    service
        .get(&format!("/v1/p/p-a/objects/{}", approval.0), Some(&alice))
        .expect(200);

    let kept = frame(
        ObjectKind::Proposal,
        &json!({"v": 1, "base": first.0, "module": "m", "ops": [], "attribution": [], "disposition": "amended", "rationale": "s",
            "promptRefs": [{"id": "01K", "hmac": "h", "harness": "codex", "session": "s", "excerpt": "another excerpt"}]}),
    );
    let consent = decision(&kept.0, "approved", ALICE);
    service.upload("p-a", &alice, std::slice::from_ref(&consent));
    service.upload("p-a", &alice, std::slice::from_ref(&kept));
    service
        .put_json(
            "/v1/p/p-a/policy",
            &alice,
            json!({"policy": {"v": 1}, "retentionDays": 1}),
        )
        .expect(200);
    service.admin_rows("update prompt_refs set created_at = now() - interval '2 days'");
    let (ok, message) = operator(&service.infra, &["gc"]);
    assert!(ok, "{message}");
    assert_eq!(
        service.admin_rows("select 1 from prompt_refs").len(),
        0,
        "the project retention sweeps the excerpt"
    );
}
