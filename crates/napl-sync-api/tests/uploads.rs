#![cfg(feature = "it")]

mod common;

use common::service::*;
use napl_store::store_hash::ObjectKind;
use napl_sync_api::s3::ObjectStore;
use serde_json::json;
use std::io::{Read as _, Write as _};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Server {
    child: Child,
    base: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn binary(service: &Service, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_napl-sync-api"));
    command.args(args);
    environment(&service.infra, &mut command);
    command
}

fn started(service: &Service, mut command: Command, base: String) -> Server {
    let child = command
        .env_remove("SYNC_CAS_ADMIN_DATABASE_URL")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the server starts");
    let server = Server { child, base };
    let deadline = Instant::now() + Duration::from_secs(60);
    while send(service, &server.base, "GET", "/healthz", None, None).status != 200 {
        assert!(Instant::now() < deadline, "the server never answered");
        std::thread::sleep(Duration::from_millis(100));
    }
    server
}

fn send(
    service: &Service,
    base: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Vec<u8>>,
) -> Reply {
    service.runtime.block_on(async {
        let method = reqwest::Method::from_bytes(method.as_bytes()).expect("a method");
        let mut request = service.http.request(method, format!("{base}{path}"));
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        if let Some(body) = body {
            request = request.body(body);
        }
        match request.send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                let bytes = response.bytes().await.unwrap_or_default().to_vec();
                Reply { status, bytes }
            }
            Err(_) => Reply {
                status: 0,
                bytes: Vec::new(),
            },
        }
    })
}

/// Runs a command that must end by itself, and answers its exit code and both
/// its streams.
fn ended(service: &Service, args: &[&str]) -> (Option<i32>, String, String) {
    let mut child = binary(service, args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the binary runs");
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().expect("a status").is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return (None, String::new(), format!("{args:?} did not end"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output().expect("the output");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[track_caller]
fn operate(service: &Service, args: &[&str]) -> String {
    let (code, out, err) = ended(service, args);
    assert_eq!(code, Some(0), "{args:?}: {out}{err}");
    out.trim().to_string()
}

#[track_caller]
fn count(service: &Service, sql: &str) -> i64 {
    service.admin_rows(sql)[0].get(0)
}

fn used(service: &Service, project: &str) -> i64 {
    count(
        service,
        &format!("select used_bytes from project_usage where project = '{project}'"),
    )
}

fn has_row(service: &Service, project: &str, name: &str) -> bool {
    count(
        service,
        &format!("select count(*) from objects where project = '{project}' and hash = '{name}'"),
    ) == 1
}

fn bucket(service: &Service) -> ObjectStore {
    ObjectStore::new(&service.infra.s3_config(), &common::plain()).expect("a store")
}

fn in_bucket(service: &Service, project: &str, name: &str) -> bool {
    let store = bucket(service);
    service
        .runtime
        .block_on(store.get(project, name))
        .expect("the bucket answers")
        .is_some()
}

fn size(object: &Obj) -> i64 {
    i64::try_from(object.1.len()).expect("small")
}

fn owner_and_contributor(service: &Service) -> (String, String) {
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    service
        .put_json(
            &format!("/v1/p/p-a/members/{BOB}"),
            &alice,
            json!({"role": "contributor"}),
        )
        .expect(200);
    let bob = service.token(BOB);
    (alice, bob)
}

/// Sends a whole upload and hangs up as soon as its bytes are in the bucket.
fn drop_upload(service: &Service, token: &str, object: &Obj) {
    let address = service.base.strip_prefix("http://").expect("an address");
    let mut stream = TcpStream::connect(address).expect("connects");
    let head = format!(
        "PUT /v1/p/p-a/objects/{} HTTP/1.1\r\nhost: {address}\r\nauthorization: Bearer {token}\r\ncontent-length: {}\r\n\r\n",
        object.0,
        object.1.len()
    );
    stream.write_all(head.as_bytes()).expect("head");
    stream.write_all(&object.1).expect("body");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !in_bucket(service, "p-a", &object.0) {
        assert!(Instant::now() < deadline, "never reached the bucket");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_dropped_upload_is_counted_or_removed() {
    let service = Service::start();
    let (_, bob) = owner_and_contributor(&service);
    let good = blob("indexed after the client is gone");
    let bad = blob("fails after the client is gone");
    service.admin_rows(&format!(
        "create function slow_index() returns trigger language plpgsql as \
         $$ begin if new.size > 0 then perform pg_sleep(1.5); \
         if new.hash = '{}' then raise exception 'broken'; end if; end if; return null; end $$",
        bad.0
    ));
    service.admin_rows(
        "create trigger slow_index after insert on objects for each row execute function slow_index()",
    );
    drop_upload(&service, &bob, &good);
    drop_upload(&service, &bob, &bad);
    std::thread::sleep(Duration::from_secs(5));
    assert!(has_row(&service, "p-a", &good.0), "bytes with no row");
    assert!(in_bucket(&service, "p-a", &good.0));
    assert!(!has_row(&service, "p-a", &bad.0));
    assert!(!in_bucket(&service, "p-a", &bad.0), "bytes with no row");
    assert_eq!(used(&service, "p-a"), size(&good));
}

#[test]
fn a_failed_index_step_removes_the_bytes_it_made_and_no_others() {
    let service = Service::start();
    let (alice, _) = owner_and_contributor(&service);
    service.provision("org-2", "p-b", CAROL);
    let carol = service.token(CAROL);
    let (objects, snapshot) = gen_snapshot("main", &[]);
    service.upload("p-b", &carol, &objects);
    service.upload("p-b", &carol, std::slice::from_ref(&snapshot));
    service.admin_rows(
        "create function break_edges() returns trigger language plpgsql as \
         $$ begin raise exception 'broken'; end $$",
    );
    service.admin_rows(
        "create trigger break_edges before insert on edges for each row \
         when (new.project = 'p-a') execute function break_edges()",
    );
    service
        .put_object("p-a", &alice, &snapshot)
        .refused(503, "unavailable");
    assert!(!in_bucket(&service, "p-a", &snapshot.0));
    assert!(!has_row(&service, "p-a", &snapshot.0));
    assert_eq!(used(&service, "p-a"), 0);
    assert!(in_bucket(&service, "p-b", &snapshot.0));
    service.admin_rows("drop trigger break_edges on edges");
    service.put_object("p-a", &alice, &snapshot).expect(201);
    assert_eq!(used(&service, "p-a"), size(&snapshot));
}

#[test]
fn a_failed_upload_leaves_the_bytes_of_the_same_upload_that_succeeded() {
    let service = Service::start();
    let (alice, bob) = owner_and_contributor(&service);
    service.admin_rows(&format!(
        "create function fail_one() returns trigger language plpgsql as \
         $$ begin if new.uploaded_by = '{BOB}' then perform pg_sleep(1.5); \
         raise exception 'broken'; end if; return null; end $$"
    ));
    service.admin_rows(
        "create trigger fail_one after insert on objects for each row execute function fail_one()",
    );
    let object = blob("the same bytes from two people");
    std::thread::scope(|scope| {
        let failing = scope.spawn(|| service.put_object("p-a", &bob, &object).status);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !in_bucket(&service, "p-a", &object.0) {
            assert!(Instant::now() < deadline, "never reached the bucket");
            std::thread::sleep(Duration::from_millis(20));
        }
        service.put_object("p-a", &alice, &object).expect(201);
        assert_eq!(failing.join().expect("the first upload"), 503);
    });
    assert!(in_bucket(&service, "p-a", &object.0));
    assert!(has_row(&service, "p-a", &object.0));
    assert_eq!(used(&service, "p-a"), size(&object));
}

#[test]
fn gc_removes_day_old_bytes_without_a_row_and_keeps_fresh_ones() {
    let service = Service::start();
    let (alice, _) = owner_and_contributor(&service);
    let kept = blob("indexed and as old as the rest");
    service.put_object("p-a", &alice, &kept).expect(201);
    let old: Vec<Obj> = (0..1_005).map(|n| blob(&format!("orphan {n}"))).collect();
    let store = bucket(&service);
    let put = |object: &Obj| {
        service
            .runtime
            .block_on(store.put_if_absent("p-a", &object.0, object.1.clone()))
            .expect("the bucket takes it")
    };
    for object in &old {
        put(object);
    }
    let first = operate(&service, &["gc"]);
    assert!(in_bucket(&service, "p-a", &old[0].0));
    std::thread::sleep(Duration::from_secs(30));
    let fresh = blob("an orphan of this moment");
    put(&fresh);
    service.admin_rows("create schema later");
    service.admin_rows(
        "create function later.now() returns timestamptz language sql as \
         $$ select pg_catalog.now() + interval '1 day' - interval '25 seconds' $$",
    );
    service.admin_rows("alter role napl set search_path = public, later, pg_catalog");
    let second = operate(&service, &["gc"]);
    for object in [&old[0], &old[1_004]] {
        assert!(!in_bucket(&service, "p-a", &object.0));
    }
    assert!(in_bucket(&service, "p-a", &fresh.0));
    assert!(in_bucket(&service, "p-a", &kept.0));
    assert!(has_row(&service, "p-a", &kept.0));
    assert_eq!(used(&service, "p-a"), size(&kept));
    assert!(first.ends_with("orphaned 0"), "{first}");
    assert!(second.ends_with("orphaned 1005"), "{second}");
}

/// A TCP relay to the bucket that can keep back every read, so a merge job can
/// be held halfway.
fn relay(to: String) -> (String, Arc<AtomicBool>, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let endpoint = format!("http://{}", listener.local_addr().expect("address"));
    let shut = Arc::new(AtomicBool::new(false));
    let waiting = Arc::new(AtomicBool::new(false));
    let (closed, held) = (shut.clone(), waiting.clone());
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = client.expect("a client");
            let mut server = TcpStream::connect(&to).expect("the bucket");
            let mut back = server.try_clone().expect("clone");
            let mut answers = client.try_clone().expect("clone");
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut back, &mut answers);
                let _ = answers.shutdown(Shutdown::Both);
            });
            let (closed, held) = (closed.clone(), held.clone());
            std::thread::spawn(move || {
                let mut chunk = [0u8; 16 * 1024];
                while let Ok(length @ 1..) = client.read(&mut chunk) {
                    while chunk.starts_with(b"GET ") && closed.load(Ordering::SeqCst) {
                        held.store(true, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    if server.write_all(&chunk[..length]).is_err() {
                        break;
                    }
                }
                let _ = server.shutdown(Shutdown::Both);
            });
        }
    });
    (endpoint, shut, waiting)
}

fn event(label: &str, parents: &[&str]) -> Obj {
    frame(
        ObjectKind::Event,
        &json!({"parents": parents, "module": "m", "ordinal": 1, "timestamp": "t", "engine": "e",
            "payload": {"kind": "move", "fields": {"context": label}}}),
    )
}

fn compiled(event: &Obj) -> Obj {
    frame(
        ObjectKind::Snapshot,
        &json!({"contractVersion": napl::version::CONTRACT_VERSION, "event": event.0, "states": []}),
    )
}

fn conflict_refs(service: &Service) -> i64 {
    count(
        service,
        "select count(*) from refs where name like 'conflicts/%' and value is not null",
    )
}

#[test]
fn a_merge_job_queued_before_a_freeze_writes_nothing_until_the_thaw() {
    let service = Service::start();
    let (alice, _) = owner_and_contributor(&service);
    let to = service.infra.s3_config().endpoint;
    let (endpoint, shut, waiting) = relay(to.strip_prefix("http://").expect("http").to_string());
    let port = free_port();
    let listen = format!("127.0.0.1:{port}");
    let mut command = binary(&service, &["serve", "--listen", &listen, "--no-migrate"]);
    command.env("SYNC_CAS_S3_ENDPOINT", endpoint);
    let server = started(&service, command, format!("http://{listen}"));

    let base = event("base", &[]);
    let ours = event("ours", &[&base.0]);
    let theirs = event("theirs", &[&base.0]);
    let alien = event("alien", &[]);
    let [root, main, feature, stranger] = [&base, &ours, &theirs, &alien].map(compiled);
    let events = [base, ours, theirs, alien];
    service.upload("p-a", &alice, &events);
    service.upload(
        "p-a",
        &alice,
        &[root, main.clone(), feature.clone(), stranger.clone()],
    );
    let point = |name: &str, snapshot: &Obj| {
        let body = json!({"expected": null, "next": snapshot.0, "closure": [snapshot.0]});
        send(
            &service,
            &server.base,
            "POST",
            &format!("/v1/p/p-a/refs/{name}:cas"),
            Some(&alice),
            Some(body.to_string().into_bytes()),
        )
        .expect(200);
    };
    point("branches/main", &main);
    point("branches/feature", &feature);
    std::thread::sleep(Duration::from_secs(1));
    shut.store(true, Ordering::SeqCst);
    point("branches/alien", &stranger);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !waiting.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "the merge job never read");
        std::thread::sleep(Duration::from_millis(20));
    }
    operate(&service, &["freeze", "--project", "p-a"]);
    let written = |service: &Service| {
        [
            conflict_refs(service),
            count(service, "select count(*) from events"),
            count(service, "select count(*) from objects"),
        ]
    };
    let before = written(&service);
    assert_eq!(before[0], 0);
    shut.store(false, Ordering::SeqCst);
    std::thread::sleep(Duration::from_secs(8));
    assert_eq!(written(&service), before);
    operate(&service, &["thaw", "--project", "p-a"]);
    let deadline = Instant::now() + Duration::from_secs(30);
    while conflict_refs(&service) != 1 {
        assert!(Instant::now() < deadline, "the held job never ran");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn an_unknown_command_or_flag_is_a_usage_error_and_starts_no_server() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let listen = format!("127.0.0.1:{}", free_port());
    let refused: [&[&str]; 7] = [
        &["sevre", "--listen", &listen],
        &["serve", "--listen", &listen, "--verbose"],
        &["--listen", &listen, "--auht", "open"],
        &["serve", "--listen", &listen, "extra"],
        &["gc", "--dry-run"],
        &["gc", "--older-than-days"],
        &["freeze", "--all", "--force"],
    ];
    for args in refused {
        let (code, _, said) = ended(&service, args);
        assert_eq!(code, Some(2), "{args:?}: {said}");
        assert!(said.contains("usage: napl-sync-api"), "{args:?}: {said}");
    }
    assert_eq!(
        count(&service, "select count(*) from projects where frozen"),
        0
    );
    let listen = format!("127.0.0.1:{}", free_port());
    let command = binary(&service, &["--listen", &listen, "--no-migrate"]);
    started(&service, command, format!("http://{listen}"));
}

/// B4.
#[test]
fn a_gc_that_stops_half_way_leaves_no_row_without_bytes() {
    let service = Service::start();
    let (alice, _) = owner_and_contributor(&service);
    let object = blob("unreachable once");
    service.upload("p-a", &alice, std::slice::from_ref(&object));
    let run = |sql: &str| {
        service.runtime.block_on(async {
            let (client, connection) =
                tokio_postgres::connect(&service.infra.admin_url(), tokio_postgres::NoTls)
                    .await
                    .expect("admin");
            tokio::spawn(connection);
            client.batch_execute(sql).await.expect("runs");
        });
    };
    let gc = || operator(&service.infra, &["gc", "--older-than-days", "0"]);
    let readable = || {
        let path = format!("/v1/p/p-a/objects/{}", object.0);
        service.get(&path, Some(&alice)).status
    };

    run("create function refuse() returns trigger as $$ begin raise exception 'the database went away'; end; $$ language plpgsql; \
         create trigger refuse before delete on objects for each statement execute function refuse();");
    assert!(!gc().0);
    assert_eq!(service.put_object("p-a", &alice, &object).status, 200);
    assert_eq!(readable(), 200);

    run("drop trigger refuse on objects; \
         create trigger refuse before insert on objects for each row when (new.uploaded_by = 'operator') execute function refuse();");
    assert!(!gc().0);
    assert!(!has_row(&service, "p-a", &object.0));
    assert!(in_bucket(&service, "p-a", &object.0));
    assert_eq!(service.put_object("p-a", &alice, &object).status, 201);
    assert_eq!(readable(), 200);

    run("drop trigger refuse on objects");
    let (ok, said) = gc();
    assert!(ok && said.contains("deleted 1"), "{said}");
    assert!(!in_bucket(&service, "p-a", &object.0));
}

/// A11: a body that never arrives is given up.
#[test]
fn a_body_that_does_not_arrive_is_given_up_after_a_minute() {
    let service = Service::start();
    let (alice, _) = owner_and_contributor(&service);
    let object = blob("never whole");
    let address = service.base.strip_prefix("http://").expect("an address");
    let mut stream = std::net::TcpStream::connect(address).expect("connects");
    let head = format!(
        "PUT /v1/p/p-a/objects/{} HTTP/1.1\r\nhost: {address}\r\nauthorization: Bearer {alice}\r\ncontent-length: {}\r\n\r\n",
        object.0,
        object.1.len()
    );
    stream.write_all(head.as_bytes()).expect("a head");
    let started = Instant::now();
    stream
        .set_read_timeout(Some(Duration::from_secs(90)))
        .expect("a timeout");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).expect("an answer");
    let waited = started.elapsed().as_secs();
    assert!((58..80).contains(&waited), "{waited}");
    assert!(answer.starts_with("HTTP/1.1 408 "), "{answer}");
    assert!(answer.contains("body-timeout"), "{answer}");
}

fn run(service: &Service, sql: &str) {
    service.runtime.block_on(async {
        let (client, connection) =
            tokio_postgres::connect(&service.infra.admin_url(), tokio_postgres::NoTls)
                .await
                .expect("admin");
        tokio::spawn(connection);
        client.batch_execute(sql).await.expect("runs");
    });
}

/// An event that names `edges` other objects.
fn wide(edges: usize) -> Obj {
    let parents: Vec<String> = (0..edges).map(|i| format!("{i:064x}")).collect();
    let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
    event("wide", &parents)
}

/// A14 and A23: what one object may name, and that a refusal says why. The size limit
/// of an object is what it was.
#[test]
fn an_object_that_names_too_many_others_is_refused_with_the_reason() {
    let service = Service::start();
    let (_, bob) = owner_and_contributor(&service);
    let most = wide(1_000);
    let accepted = (0..5).any(|_| service.put_object("p-a", &bob, &most).status == 201);
    assert!(accepted, "the largest object there may be, on a busy host");
    let edges = "select count(*) from edges where project = 'p-a'";
    assert_eq!(count(&service, edges), 1_000);

    let over = wide(1_001);
    let refusal = service
        .put_object("p-a", &bob, &over)
        .refused(413, "resource-limit");
    let why = refusal["detail"].as_str().expect("a reason");
    assert!(why.contains("1001") && why.contains("1000 "), "{why}");
    let refs: Vec<_> = (0..1_000).map(|i| json!({"id": format!("r{i}")})).collect();
    let proposal = frame(
        ObjectKind::Proposal,
        &json!({"v": 1, "base": "a".repeat(64), "module": "m", "ops": [], "attribution": [], "disposition": "amended", "promptRefs": refs, "rationale": "r"}),
    );
    service
        .put_object("p-a", &bob, &proposal)
        .refused(413, "resource-limit");
    for refused in [&over, &proposal] {
        assert!(!has_row(&service, "p-a", &refused.0));
        assert!(!in_bucket(&service, "p-a", &refused.0));
    }

    let most_bytes = 16 * 1024 * 1024;
    let framing = blob(&"x".repeat(most_bytes - 100)).1.len() - (most_bytes - 100);
    let large = blob(&"x".repeat(most_bytes - framing));
    assert_eq!(large.1.len(), most_bytes);
    service.put_object("p-a", &bob, &large).expect(201);
    assert_eq!(used(&service, "p-a"), size(&most) + size(&large));
}

/// A14: a transaction that holds somebody's name gives up after a second, also
/// when each of its statements is short, and B1 holds for what it leaves.
#[test]
fn a_write_that_holds_a_name_too_long_gives_up_as_a_whole() {
    let service = Service::start();
    let (alice, bob) = owner_and_contributor(&service);
    run(
        &service,
        "create function slow() returns trigger as $$ begin perform pg_sleep(0.6); return new; end; $$ language plpgsql; \
         create trigger slow before insert on decision_uploads for each row execute function slow(); \
         create trigger slow before insert on grants for each row execute function slow(); \
         create trigger slow before insert on audit for each row when (new.action in ('decision', 'member.token')) execute function slow();",
    );
    let named = decision(&"b".repeat(64), "approved", "bob");
    let owner = json!({"role": "ci"});
    let grants = "select count(*) from grants where created_by <> 'operator'";
    service
        .put_object("p-a", &bob, &named)
        .refused(503, "unavailable");
    service
        .post("/v1/p/p-a/tokens", Some(&alice), owner.clone())
        .refused(503, "unavailable");
    assert!(!has_row(&service, "p-a", &named.0));
    assert!(!in_bucket(&service, "p-a", &named.0), "bytes with no row");
    assert_eq!(used(&service, "p-a"), 0);
    assert_eq!(count(&service, grants), 0);

    run(
        &service,
        "drop trigger slow on decision_uploads; drop trigger slow on audit; drop trigger slow on grants",
    );
    service.put_object("p-a", &bob, &named).expect(201);
    service
        .post("/v1/p/p-a/tokens", Some(&alice), owner)
        .expect(200);
}

/// A17.
#[test]
fn a_gc_leaves_an_expired_row_that_somebody_holds_to_the_next_one() {
    let service = Service::start();
    run(
        &service,
        "insert into sessions (hash, principal, chain, expires_at) select 's' || n, 'bob', 'c', now() - interval '1 hour' from generate_series(1, 12000) n; \
         insert into orgs values ('org-1'); insert into projects (id, org) values ('p-a', 'org-1'); \
         insert into grants (hash, org, project, role, created_by, root, standing, expires_at) select 'g' || n, 'org-1', 'p-a', 'ci', 'bob', 'bob', 0, now() - interval '1 hour' from generate_series(1, 3) n",
    );
    let left = "select (select count(*) from sessions) + (select count(*) from grants)";
    std::thread::scope(|scope| {
        let holding = scope.spawn(|| {
            run(
                &service,
                "begin; select 1 from sessions where hash = 's7' for update; select 1 from grants where hash = 'g2' for update; \
                 select pg_sleep(15); commit",
            );
        });
        std::thread::sleep(Duration::from_millis(600));
        operate(&service, &["gc"]);
        assert!(!holding.is_finished(), "the gc waited");
        assert_eq!(count(&service, left), 2);
    });
    operate(&service, &["gc"]);
    assert_eq!(count(&service, left), 0);
}

/// Opens a transaction that holds a row until it is committed or dropped.
fn holding(service: &Service, row: &str) -> tokio_postgres::Client {
    service.runtime.block_on(async {
        let (client, connection) =
            tokio_postgres::connect(&service.infra.admin_url(), tokio_postgres::NoTls)
                .await
                .expect("admin");
        tokio::spawn(connection);
        let held = format!("begin; {row} for update");
        client.batch_execute(&held).await.expect("holds");
        client
    })
}

/// A project where a merge report is about to be written, and waits for the byte
/// count, which is what uploads queue for and somebody holds.
fn report_that_waits() -> (Service, String, tokio_postgres::Client) {
    let service = Service::start();
    let (alice, bob) = owner_and_contributor(&service);
    let events = [event("main", &[]), event("alien", &[])];
    let [main, alien] = [&events[0], &events[1]].map(compiled);
    service.upload("p-a", &bob, &events);
    service.upload("p-a", &bob, &[main.clone(), alien.clone()]);
    run(
        &service,
        "create function slow_commit() returns trigger as $$ begin perform pg_sleep(0.8); return null; end; $$ language plpgsql; \
         create constraint trigger slow_commit after insert on objects deferrable initially deferred for each row \
         when (new.uploaded_by = 'merge-worker') execute function slow_commit();",
    );
    let point = |name: &str, snapshot: &Obj| {
        let body = json!({"expected": null, "next": snapshot.0, "closure": [snapshot.0]});
        service.cas("p-a", &bob, name, body).expect(200);
    };
    point("branches/main", &main);
    std::thread::sleep(Duration::from_secs(1));
    let held = "select 1 from project_usage where project = 'p-a'";
    let holder = holding(&service, held);
    point("branches/alien", &alien);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !report_waits(&service) {
        assert!(Instant::now() < deadline, "the report never waited");
        std::thread::sleep(Duration::from_millis(10));
    }
    (service, alice, holder)
}

fn report_waits(service: &Service) -> bool {
    count(service, "select count(*) from pg_stat_activity where wait_event_type = 'Lock' and query like 'insert into objects%'") > 0
}

fn let_go(service: &Service, holder: &tokio_postgres::Client) {
    service
        .runtime
        .block_on(holder.batch_execute("commit"))
        .expect("lets go");
}

/// A22. The change is through while the report still waits, so it did not wait
/// for the report.
#[test]
fn a_merge_report_waits_for_uploads_without_holding_the_project() {
    let (service, alice, holder) = report_that_waits();
    service
        .put_json(
            &format!("/v1/p/p-a/members/{CAROL}"),
            &alice,
            json!({"role": "reviewer"}),
        )
        .expect(200);
    assert!(report_waits(&service), "the change waited for the report");
    let_go(&service, &holder);
}

/// A22 with B2: what is on its way when the operator freezes the project.
#[test]
fn a_merge_report_that_a_freeze_overtakes_leaves_nothing_and_comes_after_the_thaw() {
    let (service, _, holder) = report_that_waits();
    run(&service, "update projects set frozen = true");
    let_go(&service, &holder);
    std::thread::sleep(Duration::from_secs(3));
    let written = |service: &Service| {
        let reports = "select count(*) from objects where uploaded_by = 'merge-worker'";
        let listed = service
            .runtime
            .block_on(bucket(service).list("p-a", None))
            .expect("a listing");
        (
            conflict_refs(service),
            count(service, reports),
            listed.objects.len(),
        )
    };
    assert_eq!(written(&service), (0, 0, 4));
    operate(&service, &["thaw", "--project", "p-a"]);
    let deadline = Instant::now() + Duration::from_secs(30);
    while conflict_refs(&service) != 1 {
        assert!(Instant::now() < deadline, "the held job never ran");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(written(&service), (1, 1, 5));
}

/// A26 (M4): the operator freezes the project while the row of the report is
/// being committed. The switch waits for it, or nothing is written after it.
#[test]
fn a_freeze_that_has_answered_is_followed_by_no_report() {
    let (service, _, holder) = report_that_waits();
    let_go(&service, &holder);
    let committing = "select count(*) from pg_stat_activity where wait_event = 'PgSleep'";
    let deadline = Instant::now() + Duration::from_secs(10);
    while count(&service, committing) == 0 {
        assert!(Instant::now() < deadline, "no report was written");
        std::thread::sleep(Duration::from_millis(2));
    }
    operate(&service, &["freeze", "--project", "p-a"]);
    let reports = "select count(*) from objects where uploaded_by = 'merge-worker'";
    let then = count(&service, reports);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(count(&service, reports), then);
}
