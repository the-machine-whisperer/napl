#![cfg(unix)]

mod support;

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use support::{command, files_under, napl_sync, ran, until, Fake, Loop, Ran, Repo};

const TOKEN: &str = "grant-7f3a9c2e51d04b88-secret";
const PROBE: &[u8] = b"probe";

struct Counter {
    url: String,
    address: String,
    connections: Arc<AtomicUsize>,
    probes: Arc<AtomicUsize>,
}

impl Counter {
    fn start() -> Counter {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("addr").to_string();
        let connections = Arc::new(AtomicUsize::new(0));
        let probes = Arc::new(AtomicUsize::new(0));
        let (counted, probed) = (connections.clone(), probes.clone());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut first = [0u8; 4096];
                let read = stream.read(&mut first).unwrap_or(0);
                if first[..read].starts_with(PROBE) {
                    probed.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
                counted.fetch_add(1, Ordering::SeqCst);
                let _ = stream
                    .write_all(b"HTTP/1.1 401 X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            }
        });
        Counter {
            url: format!("http://{address}"),
            address,
            connections,
            probes,
        }
    }

    fn connections(&self) -> usize {
        let before = self.probes.load(Ordering::SeqCst);
        TcpStream::connect(&self.address)
            .expect("probe")
            .write_all(PROBE)
            .expect("probe");
        until("the counting server stopped", || {
            self.probes.load(Ordering::SeqCst) > before
        });
        self.connections.load(Ordering::SeqCst)
    }
}

fn point_at(repo: &Repo, server: &str) {
    let body = format!(r#"{{"v":1,"server":"{server}","project":"demo"}}"#);
    std::fs::write(repo.path().join(".napl/remote.json"), body).expect("remote.json");
}

fn linked(fake: &Fake) -> Repo {
    let repo = Repo::new();
    let link = napl_sync(
        &repo,
        &["link", "--project", "demo", "--server", &fake.url],
        &[],
    );
    assert_eq!(link.code, 0, "{}{}", link.out, link.err);
    fake.state().grants.insert(TOKEN.to_string());
    repo
}

fn sync(repo: &Repo, args: &[&str], server: Option<&str>) -> Ran {
    let mut vars = vec![("NAPL_SYNC_TOKEN", TOKEN)];
    vars.extend(server.map(|server| ("NAPL_SYNC_SERVER", server)));
    let ran = napl_sync(repo, args, &vars);
    assert!(!ran.shows(TOKEN), "{}{}", ran.out, ran.err);
    ran
}

fn nothing_holds_the_token(repo: &Repo) {
    assert!(!files_under(&repo.path().join(".napl")).contains(TOKEN));
    assert!(!files_under(&repo.config).contains(TOKEN));
}

fn refused(ran: &Ran, names: &[&str]) {
    assert_eq!(ran.code, 2, "{}{}", ran.out, ran.err);
    assert_eq!(ran.body["outcome"], "usage", "{}", ran.body);
    let detail = ran.body["detail"].as_str().unwrap_or_default();
    for name in names.iter().chain(&["NAPL_SYNC_SERVER"]) {
        assert!(detail.contains(name), "{name} in {detail}");
    }
}

const SENDING: [&[&str]; 5] = [
    &["push"],
    &["push", "--dry-run"],
    &["pull"],
    &["run", "--interval", "1"],
    &["whoami"],
];

#[test]
fn a_changed_remote_json_gets_no_connection_and_no_token() {
    let fake = Fake::start();
    let repo = linked(&fake);
    repo.commit("# Greet\n", "fn greet() {}\n");
    let pushed = sync(&repo, &["push"], Some(&fake.url));
    assert_eq!(pushed.code, 0, "{}{}", pushed.out, pushed.err);

    let taker = Counter::start();
    point_at(&repo, &taker.url);
    let mark = fake.mark();
    for args in SENDING {
        let ran = sync(&repo, args, Some(&fake.url));
        refused(&ran, &[&taker.url, &fake.url]);
    }
    assert_eq!(taker.connections(), 0);
    assert!(fake.since(mark).is_empty(), "{:?}", fake.since(mark));
    nothing_holds_the_token(&repo);
}

#[test]
fn an_unset_or_unreadable_server_variable_is_refused() {
    let taker = Counter::start();
    let repo = Repo::new();
    repo.commit("# Greet\n", "fn greet() {}\n");
    point_at(&repo, &taker.url);
    for args in SENDING {
        refused(&sync(&repo, args, None), &[&taker.url]);
        for value in [
            "",
            "not a url",
            "sync.example.org",
            "ftp://sync.example.org",
        ] {
            let ran = sync(&repo, args, Some(value));
            refused(&ran, &[&taker.url]);
            assert!(
                value.is_empty() || !ran.shows(value),
                "{}{}",
                ran.out,
                ran.err
            );
        }
        refused(&sync(&repo, args, Some(TOKEN)), &[&taker.url]);
        let mut bytes = command(&repo, args, &[("NAPL_SYNC_TOKEN", TOKEN)]);
        bytes.env(
            "NAPL_SYNC_SERVER",
            std::ffi::OsString::from_vec(b"http://127.0.0.1\xff".to_vec()),
        );
        let ran = ran(bytes);
        assert!(!ran.shows(TOKEN), "{}{}", ran.out, ran.err);
        refused(&ran, &[&taker.url]);
    }
    assert_eq!(taker.connections(), 0);
    nothing_holds_the_token(&repo);
}

#[test]
fn whoami_with_a_server_flag_is_held_to_the_variable() {
    let fake = Fake::start();
    let repo = linked(&fake);
    let taker = Counter::start();
    let flagged = ["whoami", "--server", taker.url.as_str()];

    refused(
        &sync(&repo, &flagged, Some(&fake.url)),
        &[&taker.url, &fake.url],
    );
    refused(&sync(&repo, &flagged, None), &[&taker.url]);
    assert_eq!(taker.connections(), 0);

    point_at(&repo, &taker.url);
    let slashed = format!("{}/", fake.url);
    let ran = sync(&repo, &["whoami", "--server", &slashed], Some(&fake.url));
    assert_eq!(ran.body["principal"], "grant", "{}{}", ran.out, ran.err);
    assert_eq!(taker.connections(), 0);
}

#[test]
fn the_same_server_written_differently_is_accepted() {
    let fake = Fake::start();
    let repo = linked(&fake);
    let port = fake.url.rsplit(':').next().expect("port").to_string();
    let lower = format!("http://localhost:{port}");
    for (held, named) in [
        (lower.clone(), format!("{lower}/")),
        (format!("{lower}/"), lower.clone()),
        (format!("http://LocalHost:{port}"), lower.clone()),
        (lower.clone(), format!("HTTP://LOCALHOST:{port}//")),
    ] {
        point_at(&repo, &held);
        let ran = sync(&repo, &["whoami"], Some(&named));
        assert_eq!(
            ran.body["principal"], "grant",
            "{held} {named}: {}",
            ran.err
        );
    }

    for (held, named) in [
        ("https://127.0.0.1", "https://127.0.0.1:443/"),
        ("https://127.0.0.1:443", "https://127.0.0.1"),
    ] {
        point_at(&repo, held);
        let ran = sync(&repo, &["whoami"], Some(named));
        assert_eq!(ran.code, 34, "{held} {named}: {}{}", ran.out, ran.err);
    }

    for (held, named) in [
        ("https://127.0.0.1", "https://127.0.0.1:8443"),
        ("https://127.0.0.1", "http://127.0.0.1"),
        ("https://127.0.0.1/a", "https://127.0.0.1/A"),
        ("https://127.0.0.1", "https://localhost"),
    ] {
        point_at(&repo, held);
        refused(&sync(&repo, &["whoami"], Some(named)), &[held, named]);
    }
}

#[test]
fn run_checks_again_when_remote_json_changes_between_rounds() {
    let fake = Fake::start();
    let repo = linked(&fake);
    let first = repo.commit("# Greet\n", "fn greet() {}\n");
    let running = Loop::start(
        &repo,
        &[
            ("NAPL_SYNC_TOKEN", TOKEN),
            ("NAPL_SYNC_SERVER", fake.url.as_str()),
        ],
    );
    until("the loop never pushed", || {
        fake.state().refs.get("branches/main") == Some(&first.snapshot)
    });
    point_at(&repo, &format!("{}/", fake.url));
    let second = repo.commit("# Greet\n\nMore.\n", "fn greet() {}\n");
    until("the loop stopped at the same server", || {
        fake.state().refs.get("branches/main") == Some(&second.snapshot)
    });

    let taker = Counter::start();
    point_at(&repo, &taker.url);
    let stopped = running.ended();
    assert!(!stopped.shows(TOKEN), "{}{}", stopped.out, stopped.err);
    refused(&stopped, &[&taker.url, &fake.url]);
    assert_eq!(taker.connections(), 0);
    nothing_holds_the_token(&repo);
}

#[test]
fn without_a_token_the_server_variable_has_no_effect() {
    let fake = Fake::start();
    let repo = Repo::logged_in(&fake);
    repo.commit("# Greet\n", "fn greet() {}\n");
    let taker = Counter::start();
    let pushed = napl_sync(&repo, &["push"], &[("NAPL_SYNC_SERVER", &taker.url)]);
    assert_eq!(pushed.body["outcome"], "pushed", "{}", pushed.err);
    assert_eq!(taker.connections(), 0);
}

fn land(repo: &Repo, vars: &[(&str, &str)]) -> Ran {
    let binaries = Path::new(env!("CARGO_BIN_EXE_napl-sync"))
        .parent()
        .expect("binary directory");
    let bin = repo.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    std::fs::write(bin.join("napl"), "#!/usr/bin/env bash\necho '{}'\n").expect("napl");
    std::fs::set_permissions(bin.join("napl"), std::fs::Permissions::from_mode(0o755))
        .expect("mode");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../action/scripts/land.sh");
    let mut step = Command::new("bash");
    step.arg(script)
        .current_dir(repo.path())
        .env_clear()
        .env(
            "PATH",
            format!("{}:{}:/usr/bin:/bin", bin.display(), binaries.display()),
        )
        .env("HOME", repo.path().join("home"))
        .env("XDG_CONFIG_HOME", &repo.config)
        .env("XDG_DATA_HOME", repo.path().join("data"))
        .env("NAPL_SYNC", "true")
        .envs(vars.iter().copied());
    let ran = ran(step);
    assert!(!ran.shows(TOKEN), "{}{}", ran.out, ran.err);
    ran
}

#[test]
fn the_land_step_pushes_only_to_the_server_its_input_names() {
    let fake = Fake::start();
    let repo = linked(&fake);
    let commit = repo.commit("# Greet\n", "fn greet() {}\n");
    let git = Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(repo.path())
        .status()
        .expect("git");
    assert!(git.success());
    let mark = fake.mark();

    let missing = land(&repo, &[("SYNC_TOKEN", TOKEN)]);
    assert_eq!(missing.code, 1, "{}{}", missing.out, missing.err);
    assert!(
        missing.shows("::error::sync-token needs sync-server"),
        "{}{}",
        missing.out,
        missing.err
    );
    assert!(fake.since(mark).is_empty(), "{:?}", fake.since(mark));

    let taker = Counter::start();
    point_at(&repo, &taker.url);
    let different = land(&repo, &[("SYNC_TOKEN", TOKEN), ("SYNC_SERVER", &fake.url)]);
    assert_eq!(different.code, 2, "{}{}", different.out, different.err);
    for name in ["NAPL_SYNC_SERVER", &taker.url, &fake.url] {
        assert!(different.shows(name), "{}{}", different.out, different.err);
    }
    assert_eq!(taker.connections(), 0);
    assert!(fake.since(mark).is_empty(), "{:?}", fake.since(mark));

    point_at(&repo, &fake.url);
    let present = land(&repo, &[("SYNC_TOKEN", TOKEN), ("SYNC_SERVER", &fake.url)]);
    assert_eq!(present.code, 0, "{}{}", present.out, present.err);
    assert_eq!(
        fake.state().refs.get("branches/main"),
        Some(&commit.snapshot)
    );
    nothing_holds_the_token(&repo);
}
