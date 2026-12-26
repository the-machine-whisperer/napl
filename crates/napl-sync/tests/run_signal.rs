#![cfg(unix)]

mod support;

use std::time::{Duration, Instant};

use support::{Fake, Repo};

#[test]
fn run_pushes_and_pulls_until_sigterm_then_stops_cleanly() {
    let fake = Fake::start();
    let repo = Repo::logged_in(&fake);
    let commit = repo.commit("# Greet\n", "fn a() {}\n");
    let worker = std::thread::spawn(move || repo.run(&["run", "--interval", "1"]));
    let deadline = Instant::now() + Duration::from_secs(120);
    while fake.state().refs.get("branches/main") != Some(&commit.snapshot) {
        assert!(Instant::now() < deadline, "the loop never pushed");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(100));
    unsafe {
        libc::kill(libc::getpid(), libc::SIGTERM);
    }
    let reply = worker.join().expect("the loop returns");
    assert_eq!(
        (reply.exit_code, reply.body["outcome"].as_str()),
        (0, Some("stopped")),
        "{}",
        reply.body
    );
    assert!(
        reply.body["cycles"].as_u64().unwrap_or(0) >= 1,
        "{}",
        reply.body
    );
}
