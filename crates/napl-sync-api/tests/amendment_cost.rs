#![cfg(feature = "it")]

mod common;

use common::service::*;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MODULES: usize = 20;
const AMENDMENTS: usize = 30;
const FURTHER_LANDINGS: usize = 200;
const SECTIONS: usize = 8;
const SENTENCES: usize = 12;
const FUNCTIONS: usize = 40;

const BYTES_BAR: usize = 65_536;
const REQUESTS_BAR: usize = 10;
const SECONDS_BAR: f64 = 5.0;
const LOAD_BAR_PER_CORE: f64 = 2.0;
const ARRIVAL_LIMIT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
struct Counted {
    route: String,
    bytes: usize,
    at: Instant,
}

struct Meter {
    url: String,
    seen: Arc<Mutex<Vec<Counted>>>,
}

impl Meter {
    fn before(server: &str) -> Meter {
        let upstream = server
            .strip_prefix("http://")
            .expect("plain HTTP")
            .to_string();
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let counted = seen.clone();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let client = client.expect("a connection");
                let (upstream, counted) = (upstream.clone(), counted.clone());
                std::thread::spawn(move || relay(client, &upstream, &counted));
            }
        });
        Meter { url, seen }
    }

    fn take(&self) -> Vec<Counted> {
        std::mem::take(&mut self.seen.lock().expect("the count"))
    }
}

fn route_of(method: &str, target: &str, body: &[u8]) -> String {
    let path = target.split('?').next().unwrap_or_default();
    let shown: Vec<&str> = path
        .split('/')
        .map(|part| {
            let named = part.len() == 64 && part.bytes().all(|byte| byte.is_ascii_hexdigit());
            if named {
                "{object}"
            } else {
                part
            }
        })
        .collect();
    let kind = body
        .starts_with(b"napl-store ")
        .then(|| body.split(|byte| *byte == b' ').nth(1))
        .flatten()
        .map(|kind| format!(" ({})", String::from_utf8_lossy(kind)));
    let names = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|sent| Some(format!(" ({} names)", sent["names"].as_array()?.len())));
    format!(
        "{method} {}{}",
        shown.join("/"),
        kind.or(names).unwrap_or_default()
    )
}

fn relay(client: TcpStream, upstream: &str, seen: &Mutex<Vec<Counted>>) {
    let mut server = TcpStream::connect(upstream).expect("the server");
    let mut answers = server.try_clone().expect("clone");
    let mut back = client.try_clone().expect("clone");
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut answers, &mut back);
        let _ = back.shutdown(Shutdown::Write);
    });
    let mut requests = BufReader::new(client);
    loop {
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            if requests.read_line(&mut head).unwrap_or(0) == 0 {
                let _ = server.shutdown(Shutdown::Write);
                return;
            }
        }
        let header = |wanted: &str| {
            head.lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
                .map(|(_, value)| value.trim().to_string())
        };
        assert_eq!(header("transfer-encoding"), None, "uncounted: {head}");
        let length: usize = header("content-length")
            .map(|value| value.parse().expect("a length"))
            .unwrap_or(0);
        let mut body = vec![0; length];
        requests.read_exact(&mut body).expect("the whole body");
        let mut words = head.split_whitespace();
        let method = words.next().expect("a method");
        let target = words.next().expect("a target");
        seen.lock().expect("the count").push(Counted {
            route: route_of(method, target, &body),
            bytes: length,
            at: Instant::now(),
        });
        server
            .write_all(head.as_bytes())
            .and_then(|()| server.write_all(&body))
            .expect("forwarded");
    }
}

fn napl_sync_binary() -> PathBuf {
    let built = Command::new(env!("CARGO"))
        .args(["build", "--locked", "-p", "napl-sync", "--bin", "napl-sync"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status()
        .expect("cargo runs");
    assert!(built.success(), "the napl-sync binary does not build");
    Path::new(env!("CARGO_BIN_EXE_napl-sync-api")).with_file_name("napl-sync")
}

struct Developer {
    binary: PathBuf,
    home: PathBuf,
    workspace: PathBuf,
}

impl Developer {
    fn sync(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.binary);
        command
            .args(args)
            .current_dir(&self.workspace)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("XDG_DATA_HOME", self.home.join("data"))
            .env("NAPL_SYNC_CREDENTIALS", "file");
        command
    }

    #[track_caller]
    fn synced(&self, args: &[&str]) -> Value {
        let output = self.sync(args).output().expect("napl-sync runs");
        assert!(
            output.status.success(),
            "{args:?}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("json")
    }

    fn sign_in(&self, service: &Service, server: &str, principal: &str) {
        let mut child = self
            .sync(&["login", "--server", server])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("napl-sync runs");
        let mut said = BufReader::new(child.stderr.take().expect("stderr"));
        let mut line = String::new();
        while !line.contains("enter the code") {
            line.clear();
            assert!(
                said.read_line(&mut line).expect("a line") > 0,
                "no code was shown"
            );
        }
        let code = line.split_whitespace().last().expect("a user code");
        let (ok, message) = operator(&service.infra, &["approve", code, "--principal", principal]);
        assert!(ok, "{message}");
        let mut rest = String::new();
        said.read_to_string(&mut rest).expect("the rest");
        assert!(child.wait().expect("login ends").success(), "{rest}");
    }
}

fn module_name(module: usize) -> String {
    format!("m{module:02}")
}

fn sentence(module: usize, section: usize, number: usize, revision: usize) -> String {
    format!(
        "In part {section} of module {module:02} request {number} is answered within its limit at revision {revision}."
    )
}

fn prompt(module: usize, revisions: &[usize]) -> String {
    let sections: Vec<String> = (0..SECTIONS)
        .map(|section| {
            let sentences: Vec<String> = (0..SENTENCES)
                .map(|number| {
                    sentence(
                        module,
                        section,
                        number,
                        revisions[section * SENTENCES + number],
                    )
                })
                .collect();
            format!("## Part {section}\n{}", sentences.join(" "))
        })
        .collect();
    sections.join("\n\n")
}

fn code(module: usize, revisions: &[usize]) -> String {
    (0..FUNCTIONS)
        .map(|function| {
            let revision: usize = revisions.iter().skip(function).step_by(FUNCTIONS).sum();
            format!(
                "pub fn answers_{module}_{function}(request: u64) -> u64 {{ request + {revision} }}\n"
            )
        })
        .collect()
}

fn change(developer: &Developer, scratch: &Path, module: usize, revisions: &[usize]) {
    let name = module_name(module);
    write_prompt(&developer.workspace, &name, &[], &prompt(module, revisions));
    land(
        &developer.workspace,
        scratch,
        &name,
        &code(module, revisions),
    );
}

struct Amendment {
    module: usize,
    requests: Vec<Counted>,
    landed: Instant,
    seconds: f64,
    load: f64,
}

impl Amendment {
    fn bytes(&self) -> usize {
        self.requests.iter().map(|request| request.bytes).sum()
    }
}

fn load_per_core() -> f64 {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|line| line.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or_default()
        / cores as f64
}

fn nearest_rank<T: PartialOrd + Copy>(mut values: Vec<T>, percent: usize) -> T {
    values.sort_by(|a, b| a.partial_cmp(b).expect("ordered"));
    values[(percent * values.len()).div_ceil(100) - 1]
}

fn arrive(
    service: &Service,
    developer: &Developer,
    meter: &Meter,
    token: &str,
) -> (Vec<Counted>, Instant, f64) {
    let landed = Instant::now();
    let head = head_of(&developer.workspace);
    meter.take();
    let mut push = developer
        .sync(&["push"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("napl-sync runs");
    let seconds = loop {
        let named = service.get("/v1/p/p-a/refs/branches/main", Some(token));
        if named.json()["value"].as_str() == Some(head.as_str()) {
            break landed.elapsed().as_secs_f64();
        }
        let ended = push.try_wait().expect("napl-sync");
        assert!(
            ended.is_none_or(|status| status.success()),
            "the push failed: {:?}",
            push.wait_with_output()
        );
        assert!(
            landed.elapsed() < ARRIVAL_LIMIT,
            "an amendment did not arrive"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let output = push.wait_with_output().expect("napl-sync ends");
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    assert!(
        output.status.success() && reply["outcome"] == "pushed",
        "{reply} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    (meter.take(), landed, seconds)
}

fn the_count_is_right(service: &Service, meter: &Meter) {
    meter.take();
    service.runtime.block_on(async {
        for _ in 0..2 {
            service
                .http
                .post(format!("{}/v1/p/p-a/objects:missing", meter.url))
                .body(vec![b'x'; 10_000])
                .send()
                .await
                .expect("answered")
                .bytes()
                .await
                .expect("a body");
        }
    });
    let counted = meter.take();
    let bytes: Vec<usize> = counted.iter().map(|request| request.bytes).collect();
    assert_eq!(bytes, [10_000, 10_000], "{counted:?}");
}

struct Bench {
    service: Service,
    meter: Meter,
    alice: String,
    scratch: Scratch,
    developer: Developer,
    revisions: Vec<Vec<usize>>,
    landings: usize,
}

impl Bench {
    fn new() -> Bench {
        let service = Service::start();
        service.provision("org-1", "p-a", ALICE);
        let alice = service.token(ALICE);
        service
            .put_json(
                &format!("/v1/p/p-a/members/{BOB}"),
                &alice,
                json!({"role": "contributor"}),
            )
            .expect(200);
        let meter = Meter::before(&service.base);
        the_count_is_right(&service, &meter);

        private_data();
        let scratch = Scratch::new("cost");
        let developer = Developer {
            binary: napl_sync_binary(),
            home: scratch.0.join("home"),
            workspace: scratch.0.join("ws"),
        };
        write(
            &developer.workspace.join(".git/HEAD"),
            "ref: refs/heads/main\n",
        );
        std::fs::create_dir_all(developer.workspace.join(".napl")).expect("ws");
        let revisions = vec![vec![0; SECTIONS * SENTENCES]; MODULES];
        for (module, unchanged) in revisions.iter().enumerate() {
            change(&developer, &scratch.0, module, unchanged);
        }
        developer.sign_in(&service, &meter.url, BOB);
        developer.synced(&["link", "--project", "p-a"]);
        meter.take();
        let first = developer.synced(&["push"]);
        assert_eq!(first["outcome"], "pushed", "{first}");
        let requests = meter.take();
        let prompts: usize = (0..MODULES)
            .map(|module| prompt(module, &revisions[module]).len())
            .sum();
        println!(
            "first push of {MODULES} modules, {prompts} bytes of prompt text: {} requests, {} bytes",
            requests.len(),
            requests.iter().map(|request| request.bytes).sum::<usize>()
        );
        Bench {
            service,
            meter,
            alice,
            scratch,
            developer,
            revisions,
            landings: 0,
        }
    }

    fn land(&mut self) -> usize {
        let number = self.landings;
        self.landings += 1;
        let module = number % MODULES;
        self.revisions[module][(number * 7) % (SECTIONS * SENTENCES)] = number + 1;
        change(
            &self.developer,
            &self.scratch.0,
            module,
            &self.revisions[module],
        );
        module
    }

    fn amendments(&mut self) -> Vec<Amendment> {
        let mut amendments = Vec::new();
        for _ in 0..AMENDMENTS {
            let module = self.land();
            let load = load_per_core();
            let (requests, landed, seconds) =
                arrive(&self.service, &self.developer, &self.meter, &self.alice);
            amendments.push(Amendment {
                module,
                requests,
                landed,
                seconds,
                load: load.max(load_per_core()),
            });
        }
        assert_eq!(amendments.len(), AMENDMENTS);
        report(&amendments);
        amendments
    }
}

fn measure() -> Vec<Amendment> {
    Bench::new().amendments()
}

fn bytes_at_95(amendments: &[Amendment]) -> usize {
    nearest_rank(amendments.iter().map(Amendment::bytes).collect(), 95)
}

fn report(amendments: &[Amendment]) {
    println!("amendment | module | requests | bytes | seconds | load per core");
    for (number, amendment) in amendments.iter().enumerate() {
        println!(
            "{} | {} | {} | {} | {:.3} | {:.2}",
            number + 1,
            module_name(amendment.module),
            amendment.requests.len(),
            amendment.bytes(),
            amendment.seconds,
            amendment.load
        );
    }
    let bytes: Vec<usize> = amendments.iter().map(Amendment::bytes).collect();
    let requests: Vec<usize> = amendments.iter().map(|one| one.requests.len()).collect();
    let seconds: Vec<f64> = amendments.iter().map(|one| one.seconds).collect();
    let loads: Vec<f64> = amendments.iter().map(|one| one.load).collect();
    for percent in [50, 95, 100] {
        println!(
            "p{percent}: {} bytes, {} requests, {:.3} s, load per core {:.2}",
            nearest_rank(bytes.clone(), percent),
            nearest_rank(requests.clone(), percent),
            nearest_rank(seconds.clone(), percent),
            nearest_rank(loads.clone(), percent)
        );
    }
    let typical = nearest_rank(bytes, 95);
    let shown = amendments
        .iter()
        .find(|one| one.bytes() == typical)
        .expect("the p95 amendment");
    println!("the requests of the amendment at the p95 of the bytes:");
    for request in &shown.requests {
        println!("  {:>7} {}", request.bytes, request.route);
    }
    let typical = nearest_rank(seconds, 95);
    let slow = amendments
        .iter()
        .find(|one| one.seconds == typical)
        .expect("the p95 amendment");
    println!("the seconds from the landing of the amendment at the p95 of the time:");
    for request in &slow.requests {
        let after = request.at.duration_since(slow.landed).as_secs_f64();
        println!("  {after:>7.3} {}", request.route);
    }
    println!("  {:>7.3} a GET of the ref names the landing", slow.seconds);
}

#[test]
fn an_amendment_costs_at_most_ten_requests_and_64_kib() {
    let amendments = measure();
    let bytes = nearest_rank(amendments.iter().map(Amendment::bytes).collect(), 95);
    let requests: Vec<usize> = amendments.iter().map(|one| one.requests.len()).collect();
    assert!(
        bytes <= BYTES_BAR && requests.iter().all(|count| *count <= REQUESTS_BAR),
        "bytes p95 {bytes} (bar {BYTES_BAR}), requests of each amendment {requests:?} (bar {REQUESTS_BAR})"
    );
}

#[test]
#[ignore = "a time on a shared machine: run it with --ignored and read its verdict"]
fn an_amendment_is_visible_within_five_seconds_of_its_landing() {
    let amendments = measure();
    let seconds = nearest_rank(amendments.iter().map(|one| one.seconds).collect(), 95);
    let load = nearest_rank(amendments.iter().map(|one| one.load).collect(), 50);
    let said = format!("time p95 {seconds:.3} s (bar {SECONDS_BAR} s), load per core {load:.2}");
    if seconds <= SECONDS_BAR {
        println!("pass: {said}");
    } else if load > LOAD_BAR_PER_CORE {
        panic!("cannot-decide: {said}");
    } else {
        panic!("fail: {said}");
    }
}

#[test]
fn after_200_more_landings_an_amendment_costs_within_a_tenth_of_what_it_did() {
    let mut bench = Bench::new();
    let before = bytes_at_95(&bench.amendments());
    for _ in 0..FURTHER_LANDINGS {
        bench.land();
    }
    bench.meter.take();
    let caught_up = bench.developer.synced(&["push"]);
    assert_eq!(caught_up["outcome"], "pushed", "{caught_up}");
    let requests = bench.meter.take();
    println!(
        "the push of {FURTHER_LANDINGS} more landings: {} requests, {} bytes",
        requests.len(),
        requests.iter().map(|request| request.bytes).sum::<usize>()
    );
    let after = bytes_at_95(&bench.amendments());
    println!("bytes p95 of an amendment: {before} before, {after} after {FURTHER_LANDINGS} more landings");
    assert!(
        after.abs_diff(before) * 10 <= before,
        "bytes p95 went from {before} to {after}, more than a tenth"
    );
}
