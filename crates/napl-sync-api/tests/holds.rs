#![cfg(feature = "it")]

mod common;

use common::service::*;
use serde_json::{json, Value};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio_postgres::Client;

const ERIN: &str = "erin@example.org";

fn session(service: &Service) -> Client {
    service.runtime.block_on(async {
        let (client, connection) =
            tokio_postgres::connect(&service.infra.admin_url(), tokio_postgres::NoTls)
                .await
                .expect("admin");
        tokio::spawn(connection);
        client
    })
}

fn execute(service: &Service, client: &Client, sql: &str) {
    service
        .runtime
        .block_on(client.batch_execute(sql))
        .expect("runs");
}

fn count(service: &Service, sql: &str) -> i64 {
    service.admin_rows(sql)[0].get(0)
}

fn operate(service: &Service, args: &[&str]) -> String {
    let (ok, said) = operator(&service.infra, args);
    assert!(ok, "{args:?}: {said}");
    said
}

fn put_member(service: &Service, token: &str, project: &str, name: &str, role: &str) -> u16 {
    let path = format!("/v1/p/{project}/members/{name}");
    service.put_json(&path, token, json!({"role": role})).status
}

fn text(value: &Value, field: &str) -> String {
    value[field].as_str().expect(field).to_string()
}

fn invited(service: &Service, token: &str, project: &str, name: &str) -> String {
    let body = json!({"principal": name, "role": "contributor"});
    let path = format!("/v1/p/{project}/invitations");
    text(
        &service.post(&path, Some(token), body).expect(200).json(),
        "url",
    )
}

/// Opens a link and types the code of a new terminal, and answers what that
/// terminal then gets.
fn joined(service: &Service, url: &str) -> Reply {
    let (device, user) = service.device_code();
    let token = url.split_once("invitation=").expect("an invitation").1;
    let answered = service.runtime.block_on(async {
        service
            .http
            .post(format!("{}/app/join", service.base))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("invitation={token}&code={user}"))
            .send()
            .await
            .expect("the server answers")
            .status()
            .as_u16()
    });
    let polled = service.poll(&device);
    assert_eq!(answered == 200, polled.status == 200);
    polled
}

fn named(service: &Service, name: &str) -> Vec<String> {
    let columns = service.admin_rows(
        "select table_name::text, column_name::text from information_schema.columns \
         where table_schema = 'public' order by 1, 2",
    );
    let mut found = Vec::new();
    for column in &columns {
        let (table, field): (String, String) = (column.get(0), column.get(1));
        let sql = format!("select count(*) from {table} where position('{name}' in coalesce(\"{field}\"::text, '')) > 0");
        if count(service, &sql) > 0 {
            found.push(format!("{table}.{field}"));
        }
    }
    found
}

/// A24. The second project is held, so the erasure stops there and is killed.
#[test]
fn an_erasure_that_is_killed_leaves_no_access_and_finishes_when_run_again() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    service.provision("org-1", "p-c", ALICE);
    service.provision("org-2", "p-b", DAVE);
    let (alice, dave) = (service.token(ALICE), service.token(DAVE));
    let signed_in = service.sign_in(BOB);
    let bob = text(&signed_in, "accessToken");
    assert_eq!(put_member(&service, &alice, "p-a", BOB, "owner"), 200);
    assert_eq!(put_member(&service, &alice, "p-c", BOB, "contributor"), 200);
    let minted = service
        .post("/v1/p/p-a/tokens", Some(&bob), json!({"role": "owner"}))
        .expect(200)
        .json();
    let (objects, snapshot) = gen_snapshot("one", &[]);
    service.upload("p-a", &bob, &objects);
    service.upload("p-a", &bob, &[snapshot]);
    let by_bob = invited(&service, &bob, "p-a", ERIN);
    let for_bob = invited(&service, &dave, "p-b", BOB);

    let holder = session(&service);
    execute(
        &service,
        &holder,
        "begin; select 1 from projects where id = 'p-c' for update",
    );
    let mut command = Command::new(env!("CARGO_BIN_EXE_napl-sync-api"));
    command
        .args(["erase", "--principal", BOB])
        .stderr(Stdio::null());
    environment(&service.infra, &mut command);
    let mut erasing = command.spawn().expect("the binary runs");
    let members = |project: &str| {
        let sql = format!("select principal from members where project = '{project}' and principal not in ('{ALICE}', '{DAVE}')");
        service.admin_rows(&sql)[0].get::<_, String>(0)
    };
    let deadline = Instant::now() + Duration::from_secs(8);
    while members("p-a") == BOB {
        assert!(Instant::now() < deadline, "no step was taken");
        std::thread::sleep(Duration::from_millis(20));
    }
    erasing.kill().expect("killed");
    erasing.wait().expect("ended");
    let tombstone = members("p-a");
    assert_eq!(members("p-c"), BOB);

    let refused = || {
        for (token, path) in [
            (&bob, "/v1/auth/me"),
            (&bob, "/v1/p/p-a/refs"),
            (&bob, "/v1/p/p-c/refs"),
            (&text(&minted, "token"), "/v1/p/p-a/refs"),
        ] {
            service
                .get(path, Some(token))
                .refused(401, "unauthenticated");
        }
        let refresh = json!({"refreshToken": signed_in["refreshToken"]});
        service
            .post("/v1/auth/refresh", None, refresh)
            .refused(401, "unauthenticated");
    };
    refused();
    assert_ne!(joined(&service, &for_bob).status, 200);
    assert_ne!(joined(&service, &by_bob).status, 200);
    let (_, user) = service.device_code();
    assert!(!operator(&service.infra, &["approve", &user, "--principal", BOB]).0);

    execute(&service, &holder, "commit");
    assert_eq!(put_member(&service, &alice, "p-a", BOB, "owner"), 200);
    refused();
    let said = operate(&service, &["erase", "--principal", BOB]);
    assert!(
        said.contains(&tombstone) && said.contains("3 projects"),
        "{said}"
    );
    assert_eq!(named(&service, BOB), Vec::<String>::new());
    assert_eq!(members("p-c"), tombstone);
    let audited = service
        .admin_rows("select project, target from audit where action = 'erase' order by project");
    let audited: Vec<(String, String)> =
        audited.iter().map(|row| (row.get(0), row.get(1))).collect();
    let all = ["p-a", "p-b", "p-c"].map(|project| (project.to_string(), tombstone.clone()));
    assert_eq!(audited, all);
    refused();
    let anew = invited(&service, &dave, "p-b", BOB);
    joined(&service, &anew).expect(200);
}

/// Changes a role in `p-a` over and over while a command runs. Every change
/// succeeds. Answers what the command said.
fn changes_beside(service: &Service, token: &str, args: &[&str]) -> String {
    let over = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let changing = scope.spawn(|| {
            let mut took = Vec::new();
            while !over.load(Ordering::Relaxed) {
                for role in ["reviewer", "contributor"] {
                    let asked = Instant::now();
                    let status = put_member(service, token, "p-a", CAROL, role);
                    took.push((status, asked.elapsed()));
                }
            }
            took
        });
        let (ok, said) = operator(&service.infra, args);
        over.store(true, Ordering::Relaxed);
        let took = changing.join().expect("the changes");
        println!("{args:?}: {said}; {} changes beside it", took.len());
        let refused = took.iter().filter(|(status, _)| *status != 200).count();
        let slowest = took.iter().map(|(_, took)| *took).max().expect("a change");
        println!("{refused} refused, the slowest took {slowest:?}");
        assert!(ok, "{said}");
        assert_eq!(refused, 0);
        said
    })
}

/// A project of 50,000 objects that nothing reaches and 300,000 audit rows, all
/// of bob's making, put in by SQL as uploads leave them.
fn large_project() -> (Service, String) {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    assert_eq!(put_member(&service, &alice, "p-a", BOB, "contributor"), 200);
    let name = |n: &str| format!("lpad(({n})::text, 64, '0')");
    let fill = format!(
        "alter table objects disable trigger objects_stored_bytes; \
         insert into objects (org, project, hash, kind, size, uploaded_by, unreachable_since) \
         select 'org-1', 'p-a', {}, 'event', 10, '{BOB}', case when n <= 1000 then now() - interval '40 days' end \
         from generate_series(1, 50000) n; \
         alter table objects enable trigger objects_stored_bytes; \
         update project_usage set used_bytes = 500000 where project = 'p-a'; \
         insert into edges (org, project, src, dst, role, promisable) \
         select 'org-1', 'p-a', {}, {}, 'event-parent', false from generate_series(1, 50000) n, generate_series(1, 10) m; \
         insert into closed (org, project, hash) select 'org-1', 'p-a', hash from objects; \
         insert into audit (org, project, actor, action, target, after, request_id) \
         select 'org-1', 'p-a', '{BOB}', 'decision', 'x', '{{\"principal\":\"{BOB}\"}}', 'x' from generate_series(1, 300000); \
         analyze objects; analyze edges; analyze audit",
        name("n"),
        name("n"),
        name("n + m"),
    );
    execute(&service, &session(&service), &fill);

    (service, alice)
}

/// A24.
#[test]
fn the_erasure_of_somebody_with_many_rows_keeps_nobody_waiting() {
    let (service, alice) = large_project();
    changes_beside(&service, &alice, &["erase", "--principal", BOB]);
    assert_eq!(named(&service, BOB), Vec::<String>::new());
}

/// A24.
#[test]
fn a_gc_of_a_large_project_keeps_nobody_waiting() {
    let (service, alice) = large_project();
    let said = changes_beside(&service, &alice, &["gc"]);
    assert!(
        said.starts_with("unreachable 50000 deleted 1000 "),
        "{said}"
    );
    let left = [
        "select count(*) from objects where unreachable_since is null",
        "select count(*) from closed",
        "select count(*) from edges where not exists (select 1 from objects where hash = src)",
        "select used_bytes - 490000 from project_usage",
    ];
    assert_eq!(left.map(|sql| count(&service, sql)), [0; 4]);
}
