#![cfg(feature = "it")]

mod common;

use common::service::{block_index, environment, free_port, Scratch};
use common::{Infra, PG_DB, PG_URL_TAIL};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SLOW: Duration = Duration::from_secs(5);
const LIMIT: Duration = Duration::from_secs(30);
const STARTS: Duration = Duration::from_secs(60);
const TODAY: Duration = Duration::from_secs(4);
const CROWD: usize = 8;
const ALICE: &str = "alice@example.org";

struct Running {
    child: Child,
    scratch: Scratch,
    started: Instant,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Running {
    fn said(&self) -> String {
        std::fs::read_to_string(self.scratch.0.join("said")).unwrap_or_default()
    }

    fn ends(&mut self, within: Duration) -> Option<bool> {
        while self.started.elapsed() < within {
            if let Some(status) = self.child.try_wait().expect("the command can be asked") {
                return Some(status.success());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    #[track_caller]
    fn succeeds(&mut self) -> String {
        assert_eq!(self.ends(STARTS), Some(true), "{}", self.said());
        self.said()
    }
}

fn run(infra: &Infra, args: &[&str], overrides: &[(&str, String)]) -> Running {
    let scratch = Scratch::new("command");
    let file = std::fs::File::create(scratch.0.join("said")).expect("a file for its words");
    let mut command = Command::new(env!("CARGO_BIN_EXE_napl-sync-api"));
    command
        .args(args)
        .stdout(Stdio::from(file.try_clone().expect("clone")))
        .stderr(Stdio::from(file));
    environment(infra, &mut command);
    command.envs(overrides.iter().map(|(name, value)| (*name, value)));
    Running {
        child: command.spawn().expect("the binary runs"),
        scratch,
        started: Instant::now(),
    }
}

struct Served {
    running: Running,
    base: String,
}

fn serve(infra: &Infra, overrides: &[(&str, String)]) -> Served {
    let listen = format!("127.0.0.1:{}", free_port());
    Served {
        running: run(infra, &["serve", "--listen", &listen], overrides),
        base: format!("http://{listen}"),
    }
}

type Answer = (u16, Vec<u8>, Duration);

async fn ask(
    method: reqwest::Method,
    url: String,
    token: Option<String>,
    body: Option<Vec<u8>>,
) -> Option<Answer> {
    let started = Instant::now();
    let mut request = reqwest::Client::new()
        .request(method, url)
        .timeout(Duration::from_secs(20));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(body) = body {
        request = request.body(body);
    }
    let response = request.send().await.ok()?;
    let status = response.status().as_u16();
    let bytes = response.bytes().await.ok()?.to_vec();
    Some((status, bytes, started.elapsed()))
}

impl Served {
    #[track_caller]
    fn listens(&mut self, runtime: &tokio::runtime::Runtime) {
        let url = format!("{}/healthz", self.base);
        while runtime
            .block_on(ask(reqwest::Method::GET, url.clone(), None, None))
            .is_none()
        {
            let over = self.running.child.try_wait().expect("the server").is_some();
            assert!(
                !over && self.running.started.elapsed() < STARTS,
                "the server does not listen: {}",
                self.running.said()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn pipe(mut from: TcpStream, mut to: TcpStream) {
    let _ = std::io::copy(&mut from, &mut to);
    let _ = to.shutdown(Shutdown::Write);
}

fn database_after(target: &str, delay: Option<Duration>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let address = listener.local_addr().expect("address").to_string();
    let target = target.to_string();
    std::thread::spawn(move || {
        for mut client in listener.incoming().flatten() {
            let target = target.clone();
            std::thread::spawn(move || {
                let Some(delay) = delay else {
                    let _ = std::io::copy(&mut client, &mut std::io::sink());
                    return;
                };
                std::thread::sleep(delay);
                let server = TcpStream::connect(&target).expect("the database");
                let up = (
                    client.try_clone().expect("clone"),
                    server.try_clone().expect("clone"),
                );
                std::thread::spawn(move || pipe(up.0, up.1));
                pipe(server, client);
            });
        }
    });
    address
}

fn database_at(address: &str, infra: &Infra) -> [(&'static str, String); 2] {
    [
        ("SYNC_CAS_DATABASE_URL", infra.service_url_at(address)),
        (
            "SYNC_CAS_ADMIN_DATABASE_URL",
            format!("postgres://{PG_URL_TAIL}@{address}/{PG_DB}"),
        ),
    ]
}

const PROVISION: [&str; 7] = [
    "provision",
    "--project",
    "p-a",
    "--org",
    "o-a",
    "--owner",
    ALICE,
];

#[test]
fn a_slow_database_does_not_fail_a_start() {
    let infra = Infra::up().expect("docker compose up --wait");
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let slow = database_at(&database_after(&infra.pg, Some(SLOW)), &infra);

    let mut server = serve(&infra, &slow);
    let mut migrate = run(&infra, &["migrate"], &slow);
    let mut provision = run(&infra, &PROVISION, &slow);
    migrate.succeeds();
    let said = provision.succeeds();
    let token = said
        .lines()
        .find(|line| !line.contains(' '))
        .expect("the owner grant")
        .to_string();
    server.listens(&runtime);

    let refs = format!("{}/v1/p/p-a/refs", server.base);
    let answers: Vec<Answer> = runtime.block_on(async {
        let mut crowd = tokio::task::JoinSet::new();
        for _ in 0..CROWD {
            crowd.spawn(ask(
                reqwest::Method::GET,
                refs.clone(),
                Some(token.clone()),
                None,
            ));
        }
        crowd
            .join_all()
            .await
            .into_iter()
            .map(|answer| answer.expect("the server answers"))
            .collect()
    });
    assert!(
        answers.iter().all(|(_, _, waited)| *waited < TODAY),
        "{:?}",
        answers
            .iter()
            .map(|(status, _, waited)| (*status, *waited))
            .collect::<Vec<_>>()
    );
    assert!(
        answers.iter().any(|(status, _, _)| *status == 503),
        "no request met the slow database"
    );
    drop(server);

    let never = database_at(&database_after(&infra.pg, None), &infra);
    let mut commands = [
        ("serve", serve(&infra, &never).running),
        (
            "serve --no-migrate",
            run(
                &infra,
                &["serve", "--listen", "127.0.0.1:0", "--no-migrate"],
                &never,
            ),
        ),
        ("migrate", run(&infra, &["migrate"], &never)),
        ("provision", run(&infra, &PROVISION, &never)),
    ];
    for (name, command) in &mut commands {
        let ended = command.ends(LIMIT + Duration::from_secs(10));
        let said = command.said();
        assert_eq!(ended, Some(false), "{name}: {said}");
        assert!(said.contains("30 seconds"), "{name}: {said}");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    DropsFirst,
    LosesFirstAnswer,
    CutsGets,
    DropsAll,
}

#[derive(Default)]
struct Faults {
    fault: Option<Fault>,
    seen: Vec<&'static str>,
}

#[derive(Clone)]
struct Bucket {
    address: String,
    faults: Arc<Mutex<Faults>>,
}

impl Bucket {
    fn now(&self, fault: Fault) {
        let mut faults = self.faults.lock().expect("faults");
        faults.fault = Some(fault);
        faults.seen.clear();
    }

    fn seen(&self, kind: &str) -> usize {
        let faults = self.faults.lock().expect("faults");
        faults.seen.iter().filter(|seen| **seen == kind).count()
    }
}

fn head_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|four| four == b"\r\n\r\n")
        .map(|at| at + 4)
}

fn request(client: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        if let Some(end) = head_end(&bytes) {
            let head = String::from_utf8_lossy(&bytes[..end - 2]).into_owned();
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if bytes.len() >= end + length {
                return Some((head, bytes[end..].to_vec()));
            }
        }
        let read = client.read(&mut buffer).ok().filter(|read| *read > 0)?;
        bytes.extend_from_slice(&buffer[..read]);
    }
}

fn pass(mut client: TcpStream, target: &str, faults: &Mutex<Faults>) {
    let Some((head, body)) = request(&mut client) else {
        return;
    };
    let kind = match head.split(' ').next() {
        Some("PUT") => "put",
        Some("GET") if head.contains("list-type=2") => "list",
        Some("GET") => "get",
        _ => "other",
    };
    let (fault, first) = {
        let mut faults = faults.lock().expect("faults");
        faults.seen.push(kind);
        let first = faults.seen.iter().filter(|seen| **seen == kind).count() == 1;
        (faults.fault.unwrap_or(Fault::None), first)
    };
    if fault == Fault::DropsAll || (fault == Fault::DropsFirst && first) {
        return;
    }
    let mut server = TcpStream::connect(target).expect("the bucket");
    let head = format!("{head}connection: close\r\n\r\n");
    server.write_all(head.as_bytes()).expect("the head");
    server.write_all(&body).expect("the body");
    let mut answer = Vec::new();
    server.read_to_end(&mut answer).expect("the answer");
    if fault == Fault::LosesFirstAnswer && first && kind == "put" {
        return;
    }
    let sent = match head_end(&answer).filter(|_| fault == Fault::CutsGets && kind == "get") {
        Some(end) => &answer[..end + 1],
        None => &answer[..],
    };
    let _ = client.write_all(sent);
}

fn bucket_before(target: &str) -> Bucket {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let bucket = Bucket {
        address: listener.local_addr().expect("address").to_string(),
        faults: Arc::default(),
    };
    let (target, faults) = (target.to_string(), bucket.faults.clone());
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let (target, faults) = (target.clone(), faults.clone());
            std::thread::spawn(move || pass(client, &target, &faults));
        }
    });
    bucket
}

fn refused_as_unavailable((status, body, waited): &Answer) {
    let said: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    assert_eq!(
        (*status, said["outcome"].as_str()),
        (503, Some("unavailable")),
        "{}",
        String::from_utf8_lossy(body)
    );
    let detail = said["detail"].as_str().unwrap_or("");
    assert!(!detail.contains("://"), "{detail}");
    assert!(*waited < TODAY, "{waited:?}");
}

#[test]
fn one_dropped_connection_to_the_bucket_is_not_the_clients_matter() {
    let infra = Infra::up().expect("docker compose up --wait");
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let bucket = bucket_before(&infra.s3);
    let through = [("SYNC_CAS_S3_ENDPOINT", format!("http://{}", bucket.address))];
    let mut server = serve(&infra, &through);
    server.listens(&runtime);
    let said = run(&infra, &PROVISION, &[]).succeeds();
    let token = said
        .lines()
        .find(|line| !line.contains(' '))
        .expect("the owner grant")
        .to_string();

    let send = |method: reqwest::Method, name: &str, body: Option<Vec<u8>>| {
        let url = format!("{}/v1/p/p-a/objects/{name}", server.base);
        runtime
            .block_on(ask(method, url, Some(token.clone()), body))
            .expect("the server answers")
    };
    let upload =
        |object: &(String, Vec<u8>)| send(reqwest::Method::PUT, &object.0, Some(object.1.clone()));
    let read = |object: &(String, Vec<u8>)| send(reqwest::Method::GET, &object.0, None);
    let [first, second, third] = ["first", "second", "third"].map(block_index);

    bucket.now(Fault::DropsFirst);
    let (status, body, _) = upload(&first);
    assert_eq!(status, 201, "{}", String::from_utf8_lossy(&body));
    let (status, body, _) = read(&first);
    assert_eq!((status, &body), (200, &first.1));
    assert_eq!((bucket.seen("put"), bucket.seen("get")), (2, 2));

    bucket.now(Fault::LosesFirstAnswer);
    let (status, body, _) = upload(&second);
    assert_eq!(status, 201, "{}", String::from_utf8_lossy(&body));
    assert!(bucket.seen("put") >= 2);
    let (status, body, _) = read(&second);
    assert_eq!((status, &body), (200, &second.1));

    bucket.now(Fault::DropsFirst);
    run(&infra, &["gc"], &through).succeeds();
    assert_eq!(bucket.seen("list"), 2);

    bucket.now(Fault::CutsGets);
    refused_as_unavailable(&read(&first));
    assert_eq!(bucket.seen("get"), 1);

    bucket.now(Fault::DropsAll);
    refused_as_unavailable(&upload(&third));
    refused_as_unavailable(&read(&first));
    assert_eq!((bucket.seen("put"), bucket.seen("get")), (2, 2));
}
