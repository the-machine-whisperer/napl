#![cfg(feature = "it")]

mod common;

use common::service::{
    advance, closure_of, copy_tree, decision, environment, frame, free_port, greeting_workspace,
    head_of, land, napl_binary, operator, private_data, write_prompt, Scratch, Service, ALICE, BOB,
    DAVE, PROMPT,
};
use common::Infra;
use napl_store::store_hash::{verify_object, ObjectKind};
use napl_sync_api::merge::{anchors, conflict_ref, OWED_SQL};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const AFTER_A_START: Duration = Duration::from_secs(10);
const FEATURE: &str = "branches/feature";

#[derive(Default)]
struct Rules {
    held: Vec<&'static str>,
    refused: Vec<&'static str>,
    slowed: Duration,
    slow_paths: Option<(&'static str, Duration)>,
    waiting: Vec<String>,
    seen: Vec<String>,
}

type Shared = Arc<(Mutex<Rules>, Condvar)>;

/// The bucket as the servers of a test see it: a forwarder that holds, slows or
/// refuses requests and remembers each.
struct Bucket {
    endpoint: String,
    rules: Shared,
}

fn pass(rules: &Shared, method: &str, path: &str) -> bool {
    let (lock, changed) = &**rules;
    let mut now = lock.lock().expect("rules");
    let request = format!("{method} {path}");
    now.seen.push(request.clone());
    if now.refused.contains(&method) {
        return false;
    }
    if now.held.contains(&method) {
        now.waiting.push(request.clone());
        while now.held.contains(&method) {
            now = changed.wait(now).expect("rules");
        }
        now.waiting.retain(|one| one != &request);
    }
    let slowed = match (method, now.slow_paths) {
        ("GET", Some((part, by))) if path.contains(part) => by,
        ("GET", _) => now.slowed,
        _ => Duration::ZERO,
    };
    drop(now);
    std::thread::sleep(slowed);
    true
}

fn forward(client: TcpStream, upstream: &str, rules: &Shared) -> Option<()> {
    let mut server = TcpStream::connect(upstream).ok()?;
    let (mut answers, mut back) = (server.try_clone().ok()?, client.try_clone().ok()?);
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut answers, &mut back);
        let _ = back.shutdown(Shutdown::Both);
    });
    let mut refusing = client.try_clone().ok()?;
    let mut reader = BufReader::new(client);
    loop {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            if reader.read_until(b'\n', &mut head).ok()? == 0 {
                return None;
            }
        }
        let text = String::from_utf8_lossy(&head).into_owned();
        let mut first = text.split_whitespace();
        let (method, target) = (first.next()?, first.next()?);
        let path = target.split('?').next()?;
        let length = text
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse().ok())
            .unwrap_or(0usize);
        let mut body = vec![0; length];
        reader.read_exact(&mut body).ok()?;
        if !pass(rules, method, path) {
            let refusal = b"HTTP/1.1 500 Refused\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
            refusing.write_all(refusal).ok()?;
            return None;
        }
        server.write_all(&head).ok()?;
        server.write_all(&body).ok()?;
    }
}

impl Bucket {
    fn before(service: &Service) -> Bucket {
        let upstream = service.infra.s3_config().endpoint;
        let upstream = upstream.trim_start_matches("http://").to_string();
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
        let endpoint = format!("http://{}", listener.local_addr().expect("address"));
        let rules = Shared::default();
        let shared = rules.clone();
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let (upstream, rules) = (upstream.clone(), shared.clone());
                std::thread::spawn(move || forward(client, &upstream, &rules));
            }
        });
        Bucket { endpoint, rules }
    }

    fn set(&self, change: impl FnOnce(&mut Rules)) {
        let (lock, changed) = &*self.rules;
        change(&mut lock.lock().expect("rules"));
        changed.notify_all();
    }

    fn hold(&self, method: &'static str) {
        self.set(|rules| rules.held.push(method));
    }

    fn release(&self) {
        self.set(|rules| {
            rules.held.clear();
            rules.refused.clear();
            rules.slow_paths = None;
        });
    }

    fn waits_for(&self, method: &str) {
        let (lock, _) = &*self.rules;
        let deadline = Instant::now() + Duration::from_secs(8);
        while !lock
            .lock()
            .expect("rules")
            .waiting
            .iter()
            .any(|one| one.starts_with(method))
        {
            assert!(Instant::now() < deadline, "no {method} came to the bucket");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// How often a request whose line holds `part` was sent.
    fn sent(&self, part: &str) -> usize {
        let (lock, _) = &*self.rules;
        let rules = lock.lock().expect("rules");
        rules.seen.iter().filter(|one| one.contains(part)).count()
    }
}

/// One server process, killed when dropped.
struct Server {
    child: Child,
    base: String,
    log: std::path::PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn start(service: &Service, bucket: &Bucket) -> Server {
        Server::start_on(bucket, &service.infra, &service._scratch)
    }

    fn start_on(bucket: &Bucket, infra: &Infra, scratch: &Scratch) -> Server {
        let port = free_port();
        let log = scratch.0.join(format!("server-{port}.log"));
        let file = std::fs::File::create(&log).expect("log file");
        let mut command = Command::new(env!("CARGO_BIN_EXE_napl-sync-api"));
        command
            .args([
                "serve",
                "--listen",
                &format!("127.0.0.1:{port}"),
                "--no-migrate",
            ])
            .stdout(Stdio::from(file.try_clone().expect("clone")))
            .stderr(Stdio::from(file));
        environment(infra, &mut command);
        command
            .env("SYNC_CAS_S3_ENDPOINT", &bucket.endpoint)
            .env_remove("SYNC_CAS_ADMIN_DATABASE_URL");
        let child = command.spawn().expect("the server starts");
        let server = Server {
            child,
            base: format!("http://127.0.0.1:{port}"),
            log,
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        while !TcpStream::connect(("127.0.0.1", port)).is_ok_and(|mut stream| {
            let ask = b"GET /healthz HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n";
            let mut answer = String::new();
            stream.write_all(ask).is_ok()
                && stream.read_to_string(&mut answer).is_ok()
                && answer.starts_with("HTTP/1.1 200")
        }) {
            assert!(Instant::now() < deadline, "the server never answered");
            std::thread::sleep(Duration::from_millis(25));
        }
        server
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn signal(&self, signal: &str) {
        let sent = Command::new("kill")
            .args([signal, &self.child.id().to_string()])
            .status()
            .expect("kill runs");
        assert!(sent.success());
    }
}

/// A project whose feature branch differs from its main branch in one sentence,
/// with two commits of the feature branch to go between.
struct Project {
    id: &'static str,
    token: String,
    base: String,
    features: [String; 2],
    at: usize,
    _scratch: Scratch,
}

fn edit(workspace: &std::path::Path, scratch: &Scratch, greeting: &str, code: u8) -> String {
    write_prompt(
        workspace,
        "base",
        &[],
        &format!("## Greeting\nSay {greeting}. Wave goodbye."),
    );
    let body = format!("pub fn greet() -> u8 {{ {code} }}\n");
    land(workspace, &scratch.0, "base", &body);
    head_of(workspace)
}

fn diverged(service: &Service, token: String, project: &'static str) -> Project {
    let scratch = Scratch::new("previews");
    let workspace = greeting_workspace(&scratch);
    let base = head_of(&workspace);
    let fork = scratch.0.join("fork");
    copy_tree(&workspace, &fork);
    edit(&workspace, &scratch, "hi", 2);
    let first = edit(&fork, &scratch, "howdy", 3);
    let second = edit(&fork, &scratch, "hey", 4);
    service.upload(project, &token, &closure_of(&workspace).objects);
    let body = json!({"expected": null, "next": base, "closure": [base]});
    service
        .cas(project, &token, "branches/main", body)
        .expect(200);
    advance(
        service,
        project,
        &token,
        "branches/main",
        &workspace,
        Some(&base),
    )
    .expect(200);
    advance(service, project, &token, FEATURE, &fork, None).expect(200);
    Project {
        id: project,
        token,
        base,
        features: [first, second],
        at: 1,
        _scratch: scratch,
    }
}

impl Project {
    fn head(&self) -> &str {
        &self.features[self.at]
    }

    /// Moves the feature branch to its other commit and is answered.
    #[track_caller]
    fn push(&mut self, service: &Service) {
        let from = self.head().to_string();
        self.at = 1 - self.at;
        let body = json!({"expected": from, "next": self.head(), "closure": [], "reset": true});
        service.cas(self.id, &self.token, FEATURE, body).expect(200);
    }
}

fn refs_of(service: &Service, token: &str, project: &str) -> Vec<(String, String)> {
    let listed = service
        .get(&format!("/v1/p/{project}/refs"), Some(token))
        .expect(200)
        .json();
    listed["refs"]
        .as_array()
        .expect("refs")
        .iter()
        .map(|entry| {
            (
                entry["ref"].as_str().expect("a ref").to_string(),
                entry["value"].as_str().expect("a value").to_string(),
            )
        })
        .collect()
}

/// The report on a source ref, if it has one.
fn report(service: &Service, token: &str, source: &str) -> Option<Value> {
    report_of(service, token, "p-a", source)
}

fn report_of(service: &Service, token: &str, project: &str, source: &str) -> Option<Value> {
    let wanted = conflict_ref(source);
    let (_, name) = refs_of(service, token, project)
        .into_iter()
        .find(|(name, _)| *name == wanted)?;
    let bytes = service
        .get(&format!("/v1/p/{project}/objects/{name}"), Some(token))
        .expect(200)
        .bytes
        .clone();
    let verified = verify_object(&name, &bytes).expect("a sound report");
    assert!(verified.kind == ObjectKind::Blob);
    Some(serde_json::from_slice(&verified.payload).expect("JSON"))
}

/// Waits until the report on the feature branch is about its present head.
#[track_caller]
fn previewed(service: &Service, project: &Project, since: Instant, server: &Server) {
    previewed_within(service, project, since, AFTER_A_START, server);
}

#[track_caller]
fn previewed_within(
    service: &Service,
    project: &Project,
    since: Instant,
    within: Duration,
    server: &Server,
) {
    loop {
        let found = report_of(service, &project.token, project.id, FEATURE);
        if found
            .as_ref()
            .is_some_and(|report| report["sourceValue"] == project.head())
        {
            return;
        }
        assert!(
            since.elapsed() < within,
            "no preview of {} after {:?}: {found:?}\n{}",
            project.head(),
            since.elapsed(),
            server.log()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A project with its first previews made, its servers stopped, and the bucket
/// the next ones reach through.
fn ready() -> (Service, Bucket, Server, Project) {
    let mut service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let token = service.token(ALICE);
    let _ = service.child.kill();
    let _ = service.child.wait();
    let bucket = Bucket::before(&service);
    let server = Server::start(&service, &bucket);
    service.base = server.base.clone();
    let project = diverged(&service, token, "p-a");
    previewed(&service, &project, Instant::now(), &server);
    (service, bucket, server, project)
}

/// Starts a server and points the test's requests at it.
fn restart(service: &mut Service, bucket: &Bucket) -> (Server, Instant) {
    let since = Instant::now();
    let server = Server::start(service, bucket);
    service.base = server.base.clone();
    (server, since)
}

/// M4. The server is gone between the answer to a push and its preview.
#[test]
fn a_preview_owed_when_the_server_is_killed_is_made_after_the_next_start() {
    let (mut service, bucket, mut server, mut project) = ready();
    for round in 0..10 {
        bucket.hold("GET");
        project.push(&service);
        drop(server);
        bucket.release();
        let (next, since) = restart(&mut service, &bucket);
        server = next;
        previewed(&service, &project, since, &server);
        println!(
            "round {round}: previewed {:?} after the start",
            since.elapsed()
        );
    }
}

fn execute(service: &Service, url: &str, sql: &str) {
    drop(holding(service, url, sql));
}

/// A session that ran some statements and stays open.
fn holding(service: &Service, url: &str, sql: &str) -> tokio_postgres::Client {
    service.runtime.block_on(async {
        let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
            .await
            .expect("a session");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        client.batch_execute(sql).await.expect("the statements run");
        client
    })
}

fn lock(service: &Service, rows: &str) -> tokio_postgres::Client {
    let sql = format!("begin; select 1 from {rows} for update");
    holding(service, &service.infra.admin_url(), &sql)
}

fn unlock(service: &Service, client: tokio_postgres::Client) {
    service
        .runtime
        .block_on(client.batch_execute("rollback"))
        .expect("rollback");
}

fn number(service: &Service, sql: &str) -> i64 {
    service.admin_rows(sql)[0].get(0)
}

fn owed(service: &Service) -> Vec<String> {
    service
        .admin_rows("select project from owed_previews order by 1")
        .iter()
        .map(|row| row.get(0))
        .collect()
}

fn moves(service: &Service) -> i64 {
    number(
        service,
        "select count(*) from audit where actor = 'merge-worker'",
    )
}

#[track_caller]
fn until(what: &str, within: Duration, done: impl Fn() -> bool) {
    let deadline = Instant::now() + within;
    while !done() {
        assert!(Instant::now() < deadline, "not {what} after {within:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[track_caller]
fn waiting_for_a_lock(service: &Service, statement: &str) {
    let sql = format!(
        "select count(*) from pg_stat_activity where wait_event_type = 'Lock' and query like '{statement}%'"
    );
    until(statement, Duration::from_secs(8), || {
        number(service, &sql) > 0
    });
}

#[track_caller]
fn nothing_owed(service: &Service) {
    until("settled", AFTER_A_START, || owed(service).is_empty());
}

/// M4. Killed at each step of making one, a server leaves the preview owed.
#[test]
fn a_server_killed_while_it_makes_a_preview_leaves_it_owed() {
    let (mut service, bucket, mut server, mut project) = ready();

    for method in ["GET", "PUT"] {
        bucket.hold(method);
        project.push(&service);
        bucket.waits_for(method);
        assert_eq!(owed(&service), ["p-a"], "while it waits for a {method}");
        drop(server);
        bucket.release();
        let (next, since) = restart(&mut service, &bucket);
        server = next;
        previewed(&service, &project, since, &server);
        nothing_owed(&service);
    }

    let report_ref = format!("refs where name = '{}'", conflict_ref(FEATURE));
    let held = lock(&service, &report_ref);
    let moved = moves(&service);
    project.push(&service);
    waiting_for_a_lock(&service, "insert into refs");
    drop(server);
    unlock(&service, held);
    assert_eq!(moves(&service), moved, "the report's ref did not move");
    assert_eq!(owed(&service), ["p-a"]);
    let (next, since) = restart(&mut service, &bucket);
    server = next;
    previewed(&service, &project, since, &server);
    nothing_owed(&service);

    bucket.hold("GET");
    project.push(&service);
    bucket.waits_for("GET");
    let held = lock(&service, "owed_previews");
    bucket.release();
    waiting_for_a_lock(&service, "delete from owed_previews");
    let moved = moves(&service);
    drop(server);
    unlock(&service, held);
    assert_eq!(owed(&service), ["p-a"], "the row outlives the maker");
    let (_server, _) = restart(&mut service, &bucket);
    nothing_owed(&service);
    assert_eq!(
        moves(&service),
        moved,
        "what was written is not written again"
    );
}

/// M4. The base snapshot is read once each time a preview is made.
#[test]
fn two_servers_on_one_database_make_one_preview_once() {
    let (mut service, bucket, server, mut project) = ready();
    let second = Server::start(&service, &bucket);
    let both = [server, second];
    bucket.set(|rules| rules.slowed = Duration::from_millis(300));
    for round in 0..4 {
        nothing_owed(&service);
        let reads = bucket.sent(&project.base);
        let writes = moves(&service);
        service.base = both[round % 2].base.clone();
        let since = Instant::now();
        project.push(&service);
        previewed(&service, &project, since, &both[round % 2]);
        nothing_owed(&service);
        std::thread::sleep(Duration::from_millis(4500));
        assert_eq!(bucket.sent(&project.base) - reads, 1, "round {round}");
        assert_eq!(moves(&service) - writes, 1, "round {round}");
    }
    let mut running = Vec::from(both);
    for round in 0..3 {
        bucket.hold("GET");
        project.push(&service);
        running.clear();
        bucket.release();
        let reads = bucket.sent(&project.base);
        let since = Instant::now();
        running = std::thread::scope(|scope| {
            let started: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| Server::start_on(&bucket, &service.infra, &service._scratch))
                })
                .collect();
            started
                .into_iter()
                .map(|one| one.join().expect("a server"))
                .collect()
        });
        service.base = running[0].base.clone();
        previewed(&service, &project, since, &running[0]);
        nothing_owed(&service);
        std::thread::sleep(Duration::from_millis(4500));
        assert_eq!(
            bucket.sent(&project.base) - reads,
            1,
            "both started, round {round}"
        );
    }
}

/// M4. A server that is silent, not gone, loses its claim, and one whose claim
/// the database ended writes nothing over what another made since.
#[test]
fn a_silent_maker_keeps_nobody_out_and_writes_nothing_later() {
    let (mut service, bucket, server, mut project) = ready();
    let other = Bucket::before(&service);
    let second = Server::start(&service, &other);

    bucket.hold("GET");
    project.push(&service);
    bucket.waits_for("GET");
    server.signal("-STOP");
    service.base = second.base.clone();
    let since = Instant::now();
    until("made by the other", Duration::from_secs(20), || {
        report(&service, &project.token, FEATURE)
            .is_some_and(|report| report["sourceValue"] == project.head())
    });
    println!("made by the other server after {:?}", since.elapsed());
    nothing_owed(&service);
    bucket.release();
    server.signal("-CONT");

    std::thread::sleep(Duration::from_secs(3));
    service.base = server.base.clone();
    bucket.hold("GET");
    project.push(&service);
    bucket.waits_for("GET");
    let ended = number(
        &service,
        "select count(pg_terminate_backend(pid)) from pg_locks where locktype = 'advisory' \
         and classid = 1 and objsubid = 2 and granted",
    );
    assert_eq!(ended, 1, "one claim");
    service.base = second.base.clone();
    previewed(&service, &project, Instant::now(), &second);
    project.push(&service);
    previewed(&service, &project, Instant::now(), &second);
    nothing_owed(&service);
    let moved = moves(&service);
    bucket.release();
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(moves(&service), moved, "{}", server.log());
    let found = report(&service, &project.token, FEATURE).expect("a report");
    assert_eq!(found["sourceValue"], project.head());
}

/// M4. A frozen or suspended project keeps its row until it may be written.
#[test]
fn a_held_project_is_previewed_after_its_release_by_a_server_started_meanwhile() {
    let (mut service, bucket, mut server, mut project) = ready();
    for (holding, release) in [("freeze", "thaw"), ("suspend", "resume")] {
        bucket.hold("GET");
        project.push(&service);
        bucket.waits_for("GET");
        drop(server);
        bucket.release();
        let (ok, said) = operator(&service.infra, &[holding, "--project", "p-a"]);
        assert!(ok, "{said}");
        let moved = moves(&service);
        let puts = bucket.sent("PUT ");
        let (next, _) = restart(&mut service, &bucket);
        server = next;
        std::thread::sleep(Duration::from_secs(5));
        assert_eq!(owed(&service), ["p-a"], "{holding}");
        assert_eq!(moves(&service), moved, "{holding}");
        assert_eq!(bucket.sent("PUT "), puts, "{holding}");
        assert!(!server.log().contains("merge preview"), "{}", server.log());
        let since = Instant::now();
        let (ok, said) = operator(&service.infra, &[release, "--project", "p-a"]);
        assert!(ok, "{said}");
        previewed(&service, &project, since, &server);
        nothing_owed(&service);
    }
}

/// M4. A preview that fails stays owed and is tried ever more rarely.
#[test]
fn a_preview_that_fails_stays_owed_and_is_made_once_it_can_be() {
    let (service, bucket, server, mut project) = ready();
    bucket.set(|rules| rules.refused.push("GET"));
    let reads = bucket.sent(&project.base);
    project.push(&service);
    std::thread::sleep(Duration::from_secs(15));
    let tries = bucket.sent(&project.base) - reads;
    println!("{tries} tries in 15 s");
    assert!((2..=5).contains(&tries), "{tries} tries in 15 s");
    assert_eq!(owed(&service), ["p-a"]);
    assert!(
        server.log().contains("merge preview of a project failed"),
        "{}",
        server.log()
    );
    bucket.release();
    until("made", Duration::from_secs(40), || {
        report(&service, &project.token, FEATURE)
            .is_some_and(|report| report["sourceValue"] == project.head())
    });
    nothing_owed(&service);
}

fn rows_read(service: &Service) -> i64 {
    std::thread::sleep(Duration::from_millis(2500));
    number(
        service,
        "select coalesce(sum(coalesce(seq_tup_read, 0) + coalesce(idx_tup_fetch, 0)), 0)::bigint \
         from pg_stat_user_tables",
    )
}

/// M4. A start reads the projects that are owed a preview and no other.
#[test]
fn a_start_with_ten_thousand_projects_owed_nothing_reads_a_bounded_number_of_rows() {
    let mut service = Service::start();
    let _ = service.child.kill();
    let _ = service.child.wait();
    execute(
        &service,
        &service.infra.admin_url(),
        "insert into orgs (org) select 'o-' || n from generate_series(1, 10000) n;
         insert into projects (id, org) select 'q-' || n, 'o-' || n from generate_series(1, 10000) n;
         insert into refs (org, project, name, value, updated_by)
             select 'o-' || n, 'q-' || n, name, repeat('a', 64), 'x'
             from generate_series(1, 10000) n, (values ('branches/main'), ('branches/feature')) v (name);
         analyze;",
    );
    let bucket = Bucket::before(&service);
    let before = rows_read(&service);
    let server = Server::start(&service, &bucket);
    std::thread::sleep(Duration::from_secs(7));
    drop(server);
    let read = rows_read(&service) - before;
    println!("rows read by a start and its looks: {read}");
    assert!(read < 100, "{read} rows were read");

    let plan: String = service.runtime.block_on(async {
        let (mut client, connection) =
            tokio_postgres::connect(&service.infra.service_url(), tokio_postgres::NoTls)
                .await
                .expect("the service login");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let tx = client.transaction().await.expect("begin");
        tx.batch_execute("set local app.previews = 'look'")
            .await
            .expect("the flag");
        let sql = format!("explain (analyze, costs off, timing off, summary off) {OWED_SQL}");
        let lines = tx.query(&sql, &[]).await.expect("a plan");
        lines
            .iter()
            .map(|line| line.get::<_, String>(0))
            .collect::<Vec<_>>()
            .join("\n")
    });
    println!("{plan}");
    assert!(plan.contains("owed_previews"), "{plan}");
    assert!(plan.contains("actual rows=0"), "{plan}");
    assert!(!plan.contains("projects"), "{plan}");
}

const SOURCES: [(&str, &str); 19] = [
    (
        "plain",
        "# Top {#a}\n\nText.\n\n## Sub {#b}\n\nMore.",
    ),
    (
        "backticks",
        "## Real {#a}\n\n```\n# Fenced {#x}\n```\n\n## After {#b}\n\nT.",
    ),
    (
        "backticks-info",
        "## Real {#a}\n\n```sh # {#y}\n# Fenced {#x}\n```\n## After {#b}\n\nT.",
    ),
    (
        "tildes",
        "## Real {#a}\n\n~~~\n# Fenced {#x}\n~~~\n\n## After {#b}\n\nT.",
    ),
    (
        "longer",
        "## Real {#a}\n\n````\n# Fenced {#x}\n````\n\n## After {#b}\n\nT.",
    ),
    (
        "longer-with-a-shorter-inside",
        "## Real {#a}\n\n````\n```\n# Fenced {#x}\n```\n````\n\n## After {#b}\n\nT.",
    ),
    (
        "indented",
        "## Real {#a}\n\n    ```\n# Fenced {#x}\n    ```\n\n## After {#b}\n\nT.",
    ),
    (
        "in-a-list",
        "## Real {#a}\n\n- item\n\n  ```\n# Fenced {#x}\n  ```\n\n## After {#b}",
    ),
    (
        "unclosed",
        "## Real {#a}\n\n```\n# Fenced {#x}\n\n## After {#b}\n\nT.",
    ),
    (
        "docs",
        "## Real {#a}\n\n:::docs\n# Fenced {#x}\n:::\n\n## After {#b}\n\nT.",
    ),
    (
        "pinned-test",
        "## Real {#a}\n\n::: test\nname: \"# Fenced {#x}\"\nexpect: {status: 1}\n:::\n\n## After {#b}\n\nT.",
    ),
    ("preamble", "Before.\n\n## Real {#a}\n\nT."),
    (
        "shared-titles",
        "## A\n\n### Notes\n\nx.\n\n## B\n\n### Notes\n\ny.",
    ),
    (
        "claimed-title",
        "## Other {#notes}\n\nx.\n\n## Notes\n\ny.",
    ),
    ("no-letters", "## !!!\n\nx.\n\n## Deux \u{e9}t\u{e9}s\n\ny."),
    (
        "not-an-anchor",
        "## Title {#Has Space}\n\nT.\n\n## Empty {#}\n\nT.",
    ),
    (
        "dotted",
        "## Release {#v1.2}\n\nT.\n\n## Path {#a/b}\n\nT.",
    ),
    ("no-space", "#Tight {#t}\n\nSee {#not} here.\n  ## Indented {#i}"),
    (
        "carriage-returns",
        "## Real {#a}\r\n\r\n```\r\n# Fenced {#x}\r\n```\r\n\r\n## After {#b}\r\n",
    ),
];

/// The anchors `napl` itself lists for the one module of a workspace.
fn anchors_by_napl(workspace: &std::path::Path) -> Vec<String> {
    let asked = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "napl_state", "arguments": {"depth": "digest"}}}),
    ];
    let mut child = Command::new(napl_binary())
        .arg("mcp")
        .current_dir(workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("napl mcp runs");
    let mut input = child.stdin.take().expect("stdin");
    for message in &asked {
        writeln!(input, "{message}").expect("a message");
    }
    drop(input);
    let output = child.wait_with_output().expect("napl mcp ends");
    let answers = String::from_utf8_lossy(&output.stdout).into_owned();
    let state = answers
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|answer| answer["id"] == 2)
        .expect("an answer to napl_state");
    state["result"]["structuredContent"]["modules"][0]["sections"]
        .as_array()
        .unwrap_or_else(|| panic!("no sections: {state}"))
        .iter()
        .map(|section| section["anchor"].as_str().expect("an anchor").to_string())
        .collect()
}

/// M5. The server's anchors are the ones `napl` gives.
#[test]
fn the_anchors_of_a_source_are_the_ones_napl_gives() {
    private_data();
    let scratch = Scratch::new("anchors");
    for (label, body) in SOURCES {
        let workspace = scratch.0.join(label);
        std::fs::create_dir_all(workspace.join(".napl")).expect("a workspace");
        write_prompt(&workspace, "base", &[], body);
        let source = std::fs::read_to_string(workspace.join(PROMPT)).expect("the prompt");
        let mut expected = anchors_by_napl(&workspace);
        println!("{label}: {expected:?}");
        expected.sort();
        expected.dedup();
        let found: Vec<String> = anchors(&source).into_iter().collect();
        assert_eq!(found, expected, "{label}");
    }
}

/// M5, by way of the server: a section that is only left inside a fence, and one
/// whose anchor changed because its twin is gone, are gone for a proposal.
#[test]
fn a_proposal_conflicts_when_the_anchor_it_edits_is_gone_for_napl() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    private_data();
    let scratch = Scratch::new("fenced");
    let workspace = scratch.0.join("ws");
    std::fs::create_dir_all(workspace.join(".napl")).expect("a workspace");
    let write = |body: &str, code: u8| {
        write_prompt(&workspace, "base", &[], body);
        let code = format!("pub fn greet() -> u8 {{ {code} }}\n");
        land(&workspace, &scratch.0, "base", &code);
        head_of(&workspace)
    };
    let before = "## Greeting\nSay hello.\n\n## Keep {#keep}\nStay here.\n\n## A\n\n### Notes\nOne.\n\n## B\n\n### Notes\nTwo.";
    let after = "## Greeting\nSay hello.\n\n```\n## Keep {#keep}\n```\n\n## A\n\n### Notes\nOne.\n\n## B\nTwo.";
    let base = write(before, 1);
    service.upload("p-a", &alice, &closure_of(&workspace).objects);
    let body = json!({"expected": null, "next": base, "closure": [base]});
    service
        .cas("p-a", &alice, "branches/main", body)
        .expect(200);
    write(after, 2);
    advance(
        &service,
        "p-a",
        &alice,
        "branches/main",
        &workspace,
        Some(&base),
    )
    .expect(200);

    for (id, section) in [("pr-1", "keep"), ("pr-2", "a.notes"), ("pr-3", "greeting")] {
        let proposal = frame(
            ObjectKind::Proposal,
            &json!({"v": 1, "base": base, "module": "base", "disposition": "amended", "rationale": id,
                "ops": [{"op": "add-sentence", "section": section, "text": "More."}],
                "attribution": [], "promptRefs": []}),
        );
        let approval = decision(&proposal.0, "approved", ALICE);
        service.upload("p-a", &alice, std::slice::from_ref(&approval));
        service.upload("p-a", &alice, std::slice::from_ref(&proposal));
        let body = json!({"expected": null, "next": proposal.0, "closure": [proposal.0], "decisions": [approval.0]});
        service
            .cas("p-a", &alice, &format!("proposals/{id}"), body)
            .expect(200);
    }
    nothing_owed(&service);
    let found = |id: &str| report(&service, &alice, &format!("proposals/{id}"));
    for (id, section) in [("pr-1", "keep"), ("pr-2", "a.notes")] {
        let report = found(id).unwrap_or_else(|| panic!("no report on {id}"));
        assert_eq!(
            report["conflicts"],
            json!([{"level": "section", "module": "base", "section": section}])
        );
    }
    assert_eq!(found("pr-3"), None);
}

/// A proposal on a section of a prompt of thousands of headings, whose main
/// branch has moved since it was made, so that its preview reads both texts.
fn proposes_on_a_large_prompt(service: &Service, project: &str, owner: &str) {
    let token = service.token(owner);
    let scratch = Scratch::new("large");
    let workspace = scratch.0.join("ws");
    std::fs::create_dir_all(workspace.join(".napl")).expect("a workspace");
    let write = |first: &str, code: u8| {
        let rest: String = (1..8000).map(|n| format!("## h{n}\na\n")).collect();
        write_prompt(&workspace, "base", &[], &format!("## h0\n{first}\n{rest}"));
        let code = format!("pub fn greet() -> u8 {{ {code} }}\n");
        land(&workspace, &scratch.0, "base", &code);
        head_of(&workspace)
    };
    let base = write("a", 1);
    service.upload(project, &token, &closure_of(&workspace).objects);
    let body = json!({"expected": null, "next": base, "closure": [base]});
    service
        .cas(project, &token, "branches/main", body)
        .expect(200);
    write("b", 2);
    advance(
        service,
        project,
        &token,
        "branches/main",
        &workspace,
        Some(&base),
    )
    .expect(200);
    let proposal = frame(
        ObjectKind::Proposal,
        &json!({"v": 1, "base": base, "module": "base", "disposition": "amended", "rationale": "x",
            "ops": [{"op": "add-sentence", "section": "h5", "text": "More."}],
            "attribution": [], "promptRefs": []}),
    );
    let approval = decision(&proposal.0, "approved", owner);
    service.upload(project, &token, std::slice::from_ref(&approval));
    service.upload(project, &token, std::slice::from_ref(&proposal));
    let body = json!({"expected": null, "next": proposal.0, "closure": [proposal.0], "decisions": [approval.0]});
    service
        .cas(project, &token, "proposals/pr-1", body)
        .expect(200);
}

/// M18. One prompt with thousands of headings keeps no other project waiting.
#[test]
fn a_prompt_of_thousands_of_headings_keeps_no_other_project_waiting() {
    let (service, _bucket, server, mut other) = ready();
    service.provision("org-0", "p-l", DAVE);
    proposes_on_a_large_prompt(&service, "p-l", DAVE);
    std::thread::sleep(Duration::from_millis(500));
    other.push(&service);
    let since = Instant::now();
    previewed(&service, &other, since, &server);
    println!(
        "the other project was previewed after {:?}",
        since.elapsed()
    );
}

/// M18. A preview has 30 seconds: then it is given up, its row goes, the log
/// says so without a word of the prompt, and the next push owes a new one.
#[test]
fn a_preview_that_outlasts_its_time_is_given_up_and_the_next_projects_is_made() {
    let (service, bucket, server, mut slow) = ready();
    service.provision("org-2", "p-b", DAVE);
    let mut next = diverged(&service, service.token(DAVE), "p-b");
    previewed(&service, &next, Instant::now(), &server);
    nothing_owed(&service);
    bucket.set(|rules| rules.slow_paths = Some(("objects/p-a/", Duration::from_secs(6))));
    slow.push(&service);
    std::thread::sleep(Duration::from_secs(1));
    next.push(&service);
    let since = Instant::now();
    previewed_within(&service, &next, since, Duration::from_secs(45), &server);
    println!("the next project was previewed after {:?}", since.elapsed());
    assert!(since.elapsed() > Duration::from_secs(20), "it did not wait");
    nothing_owed(&service);
    let log = server.log();
    assert!(
        log.contains("took longer than 30 seconds and is given up"),
        "{log}"
    );
    assert!(!log.contains("Wave goodbye"), "{log}");
    bucket.release();
    let stale = report(&service, &slow.token, FEATURE).expect("the report before");
    assert_ne!(stale["sourceValue"], slow.head());
    slow.push(&service);
    previewed(&service, &slow, Instant::now(), &server);
}

/// The public tables that hold nothing of one org.
const UNTENANTED: [&str; 12] = [
    "approval_failures",
    "chains",
    "device_codes",
    "erasures",
    "principals",
    "refresh_tokens",
    "schema_migrations",
    "service_freeze",
    "sessions",
    "standings",
    "web_links",
    "web_sessions",
];

fn names(service: &Service, sql: &str) -> Vec<String> {
    service
        .admin_rows(sql)
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// The owed previews are tenant data like the rest. They name nobody, so an
/// erasure of a person leaves them owed.
#[test]
fn the_owed_previews_are_kept_apart_by_org_and_stay_owed_after_an_erasure() {
    let mut service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    service.provision("org-2", "p-b", DAVE);
    let alice = service.token(ALICE);
    service
        .put_json(
            &format!("/v1/p/p-a/members/{BOB}"),
            &alice,
            json!({"role": "contributor"}),
        )
        .expect(200);
    let _ = service.child.kill();
    let _ = service.child.wait();

    let unguarded = names(
        &service,
        "select c.relname::text from pg_class c join pg_namespace n on n.oid = c.relnamespace \
         where n.nspname = 'public' and c.relkind = 'r' and not (c.relrowsecurity and c.relforcerowsecurity \
         and (select count(*) from pg_policy p where p.polrelid = c.oid and p.polname in ('tenant', 'admin_all')) = 2) \
         order by 1",
    );
    assert_eq!(unguarded, UNTENANTED);
    let policies = names(
        &service,
        "select policyname || ' ' || cmd from pg_policies where tablename = 'owed_previews' order by 1",
    );
    assert_eq!(
        policies,
        ["admin_all ALL", "preview_lookup SELECT", "tenant ALL"]
    );

    execute(
        &service,
        &service.infra.admin_url(),
        "insert into owed_previews (org, project, version) values ('org-1', 'p-a', 1), ('org-2', 'p-b', 1)",
    );
    service.runtime.block_on(async {
        let (mut client, connection) =
            tokio_postgres::connect(&service.infra.service_url(), tokio_postgres::NoTls)
                .await
                .expect("the service login");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        for (setting, value, seen) in [
            ("app.org", "", 0),
            ("app.org", "org-1", 1),
            ("app.previews", "look", 2),
        ] {
            let tx = client.transaction().await.expect("begin");
            tx.execute("select set_config($1, $2, true)", &[&setting, &value])
                .await
                .expect("a setting");
            let rows = tx.query(OWED_SQL, &[]).await.expect("rows");
            assert_eq!(rows.len(), seen, "{setting}={value}");
            let foreign = match value {
                "org-1" => "org-2",
                _ => "org-1",
            };
            let changed = tx
                .execute(
                    "update owed_previews set version = 2 where org = $1",
                    &[&foreign],
                )
                .await
                .expect("an update of nothing");
            assert_eq!(changed, 0, "{setting}={value}");
            let removed = tx
                .execute("delete from owed_previews where org = $1", &[&foreign])
                .await
                .expect("a delete of nothing");
            assert_eq!(removed, 0, "{setting}={value}");
            let written = tx
                .execute(
                    "insert into owed_previews (org, project, version) values ($1, 'p-x', 1)",
                    &[&foreign],
                )
                .await;
            assert!(written.is_err(), "{setting}={value}");
        }
    });

    let (ok, said) = operator(&service.infra, &["erase", "--principal", BOB]);
    assert!(ok, "{said}");
    assert_eq!(owed(&service), ["p-a", "p-b"]);
}

const UNTIL_SEVEN: [&str; 7] = [
    include_str!("../migrations/0001_schema.sql"),
    include_str!("../migrations/0002_row_level_security.sql"),
    include_str!("../migrations/0003_landings.sql"),
    include_str!("../migrations/0004_records.sql"),
    include_str!("../migrations/0005_web.sql"),
    include_str!("../migrations/0006_hosted_controls.sql"),
    include_str!("../migrations/0007_limited_sign_ins.sql"),
];

fn indexes_of_web_links(service: &Service, url: &str) -> Vec<String> {
    service.runtime.block_on(async {
        let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
            .await
            .expect("a session");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        client
            .query(
                "select indexdef from pg_indexes where tablename = 'web_links' order by indexname",
                &[],
            )
            .await
            .expect("indexes")
            .iter()
            .map(|row| row.get::<_, String>(0).replace("public.", ""))
            .collect()
    })
}

/// A database at migration 7 with projects in it migrates, owes what the old
/// server may have owed in memory, and has the index of web links by name and
/// limit.
#[test]
fn a_database_at_migration_seven_with_projects_in_it_migrates() {
    let (mut service, bucket, server, mut project) = ready();
    execute(
        &service,
        &service.infra.admin_url(),
        "create database napl_sync_seven",
    );
    let seven = format!("{}_seven", service.infra.admin_url());
    let mut schema = String::from(
        "create table schema_migrations (version integer primary key, applied_at timestamptz not null default now());",
    );
    for (at, migration) in UNTIL_SEVEN.iter().enumerate() {
        schema.push_str(migration);
        schema.push_str(&format!(
            "insert into schema_migrations (version) values ({});",
            at + 1
        ));
    }
    execute(&service, &seven, &schema);
    execute(
        &service,
        &seven,
        "insert into orgs (org) values ('o');
         insert into projects (id, org, version) values ('main-only', 'o', 4), ('two', 'o', 7),
             ('proposed', 'o', 2), ('empty', 'o', 0), ('deleted', 'o', 3);
         insert into refs (org, project, name, value, updated_by) values
             ('o', 'main-only', 'branches/main', 'a', 'x'),
             ('o', 'two', 'branches/main', 'a', 'x'), ('o', 'two', 'branches/feature', 'b', 'x'),
             ('o', 'proposed', 'proposals/p', 'c', 'x'),
             ('o', 'deleted', 'branches/feature', null, 'x');
         insert into web_links (hash, principal, chain, expires_at) values ('h', 'p', 'c', now());",
    );
    let mut command = Command::new(env!("CARGO_BIN_EXE_napl-sync-api"));
    command.arg("migrate");
    environment(&service.infra, &mut command);
    command.env("SYNC_CAS_ADMIN_DATABASE_URL", &seven).env(
        "SYNC_CAS_DATABASE_URL",
        format!("{}_seven", service.infra.service_url()),
    );
    let migrated = command.output().expect("migrate runs");
    assert!(
        migrated.status.success(),
        "{}",
        String::from_utf8_lossy(&migrated.stderr)
    );
    let seeded = holding(&service, &seven, "select 1");
    let owed_there: Vec<(String, i64)> = service.runtime.block_on(async {
        seeded
            .query("select project, version from owed_previews order by 1", &[])
            .await
            .expect("rows")
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect()
    });
    assert_eq!(
        owed_there,
        [("proposed".to_string(), 2), ("two".to_string(), 7)]
    );
    assert_eq!(
        indexes_of_web_links(&service, &seven),
        [
            "CREATE INDEX web_links_by_principal_and_limit ON web_links USING btree (principal, limited_to)",
            "CREATE UNIQUE INDEX web_links_pkey ON web_links USING btree (hash)",
        ]
    );

    bucket.hold("GET");
    project.push(&service);
    bucket.waits_for("GET");
    drop(server);
    bucket.release();
    execute(
        &service,
        &service.infra.admin_url(),
        "drop table owed_previews;
         drop index web_links_by_principal_and_limit;
         create index web_links_by_principal on web_links (principal);
         delete from schema_migrations where version = 8;",
    );
    let (ok, said) = operator(&service.infra, &["migrate"]);
    assert!(ok, "{said}");
    let (server, since) = restart(&mut service, &bucket);
    previewed(&service, &project, since, &server);
    nothing_owed(&service);
}
