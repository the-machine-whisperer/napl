mod support;

use std::time::{Duration, Instant};

use napl_store::store_hash::ObjectKind;
use serde_json::{json, Value};
use support::{napl_sync, until, Commit, Fake, Fault, Loop, Ran, Repo, FAULT_BODY};

const TOKEN: &str = "grant-5c1e90ab77d24f13-secret";
const NOTICE: &str = "trying again";

fn busy(method: &'static str, path: &'static str, times: usize) -> Fault {
    Fault {
        method,
        path,
        times,
        status: 503,
        outcome: "unavailable",
        seconds: Some(0),
        ..Fault::default()
    }
}

fn committed(fake: &Fake) -> (Repo, Commit) {
    let repo = Repo::logged_in(fake);
    let commit = repo.commit("# Greet\n", "fn greet() {}\n");
    (repo, commit)
}

fn count(fake: &Fake, mark: usize, method: &str, ending: &str) -> usize {
    fake.since(mark)
        .iter()
        .filter(|request| request.method == method && request.path.ends_with(ending))
        .count()
}

fn puts(fake: &Fake) -> usize {
    fake.since(0)
        .iter()
        .filter(|request| request.method == "PUT")
        .count()
}

fn notices(ran: &Ran) -> usize {
    ran.err.lines().filter(|line| line.contains(NOTICE)).count()
}

fn outcome(ran: &Ran) -> (i32, &str) {
    (ran.code, ran.body["outcome"].as_str().unwrap_or_default())
}

fn pushed_to(fake: &Fake, commit: &Commit) -> bool {
    fake.state().refs.get("branches/main") == Some(&commit.snapshot)
}

#[test]
fn a_503_on_a_read_an_object_and_the_ref_still_ends_as_pushed() {
    let fake = Fake::start();
    let (repo, commit) = committed(&fake);
    fake.state().faults = vec![
        busy("GET", "/demo/refs", 1),
        busy("POST", "objects:missing", 1),
        Fault {
            in_header: true,
            ..busy("PUT", "/objects/", 1)
        },
        busy("POST", ":cas", 1),
    ];
    let mark = fake.mark();
    let ran = napl_sync(&repo, &["push"], &[]);
    assert_eq!(outcome(&ran), (0, "pushed"), "{}{}", ran.out, ran.err);
    assert!(pushed_to(&fake, &commit));
    assert_eq!(count(&fake, mark, "GET", "/demo/refs"), 2);
    assert_eq!(count(&fake, mark, "POST", ":cas"), 2);
    assert_eq!(count(&fake, mark, "GET", "/refs/branches/main"), 1);
    assert_eq!(ran.err.lines().count(), 1, "{}", ran.err);
    assert_eq!(notices(&ran), 1, "{}", ran.err);
    assert!(!ran.out.contains(NOTICE), "{}", ran.out);
}

#[test]
fn a_swap_that_was_carried_out_and_answered_503_is_not_sent_again() {
    let fake = Fake::start();
    let (repo, commit) = committed(&fake);
    fake.state().faults = vec![Fault {
        carried_out: true,
        ..busy("POST", ":cas", 1)
    }];
    let mark = fake.mark();
    let ran = napl_sync(&repo, &["push"], &[]);
    assert_eq!(outcome(&ran), (0, "pushed"), "{}{}", ran.out, ran.err);
    assert!(pushed_to(&fake, &commit));
    assert_eq!(count(&fake, mark, "POST", ":cas"), 1);
}

#[test]
fn a_ref_somebody_else_moved_behind_a_503_ends_as_a_moved_ref_does() {
    let fake = Fake::start();
    let (repo, first) = committed(&fake);
    assert_eq!(repo.run(&["push"]).exit_code, 0);
    let other = Repo::clone_of(&repo);
    let theirs = other.commit("# Greet\nTheirs.\n", "fn theirs() {}\n");
    assert_eq!(other.run(&["push"]).exit_code, 0);
    fake.state()
        .refs
        .insert("branches/main".to_string(), first.snapshot);
    repo.commit("# Greet\nMine.\n", "fn mine() {}\n");
    fake.state().faults = vec![Fault {
        moves: Some(("branches/main".to_string(), theirs.snapshot.clone())),
        ..busy("POST", ":cas", 1)
    }];
    let mark = fake.mark();
    let ran = napl_sync(&repo, &["push"], &[]);
    assert_eq!(outcome(&ran), (12, "diverged"), "{}{}", ran.out, ran.err);
    assert_eq!(ran.body["remote"], theirs.snapshot.as_str());
    assert_eq!(count(&fake, mark, "POST", ":cas"), 1);
}

#[test]
fn a_swap_of_records_alone_is_sent_again_only_when_they_are_not_there() {
    for (carried_out, swaps) in [(false, 2), (true, 1)] {
        let fake = Fake::start();
        let (repo, commit) = committed(&fake);
        assert_eq!(repo.run(&["push"]).exit_code, 0);
        let transition = "a".repeat(64);
        let provenance = repo.json(
            ObjectKind::Provenance,
            &json!({"v": 1, "transition": transition, "proposals": [], "decisions": []}),
        );
        let records = repo.store().join("provenance");
        std::fs::create_dir_all(&records).expect("records");
        std::fs::write(records.join(&transition), format!("{provenance}\n")).expect("record");
        fake.state().faults = vec![Fault {
            carried_out,
            ..busy("POST", ":cas", 1)
        }];
        let mark = fake.mark();
        let ran = napl_sync(&repo, &["push"], &[]);
        assert_eq!(outcome(&ran), (0, "pushed"), "{}{}", ran.out, ran.err);
        assert_eq!(ran.body["records"], true, "{}", ran.body);
        assert_eq!(count(&fake, mark, "POST", ":cas"), swaps);
        assert_eq!(
            fake.state().records["branches/main"][format!("provenance/{transition}")],
            json!([provenance])
        );
        assert!(pushed_to(&fake, &commit));
    }
}

#[test]
fn a_frozen_refused_or_broken_answer_is_not_tried_again() {
    for (status, said, code, ended) in [
        (503, "frozen", 33, "refused"),
        (401, "unauthenticated", 30, "unauthenticated"),
        (409, "conflict", 33, "refused"),
        (413, "quota-exceeded", 33, "refused"),
        (502, "unavailable", 34, "unavailable"),
        (0, "hang-up", 34, "unavailable"),
    ] {
        let fake = Fake::start();
        let repo = Repo::logged_in(&fake);
        repo.commit("# Greet\n", "fn greet() {}\n");
        fake.state().grants.insert(TOKEN.to_string());
        fake.state().faults = vec![Fault {
            status,
            outcome: said,
            ..busy("PUT", "/objects/", 100)
        }];
        let ran = napl_sync(
            &repo,
            &["push"],
            &[
                ("NAPL_SYNC_TOKEN", TOKEN),
                ("NAPL_SYNC_SERVER", fake.url.as_str()),
            ],
        );
        assert_eq!(
            outcome(&ran),
            (code, ended),
            "{status} {}{}",
            ran.out,
            ran.err
        );
        assert_eq!(puts(&fake), 1, "{status}");
        assert_eq!(notices(&ran), 0, "{status} {}", ran.err);
    }
}

#[test]
fn a_server_that_only_answers_503_ends_unavailable_after_five_tries() {
    let fake = Fake::start();
    let repo = Repo::logged_in(&fake);
    repo.commit("# Greet\n", "fn greet() {}\n");
    fake.state().grants.insert(TOKEN.to_string());
    fake.state().faults = vec![busy("GET", "/demo/refs", 100)];
    let mark = fake.mark();
    let ran = napl_sync(
        &repo,
        &["push"],
        &[
            ("NAPL_SYNC_TOKEN", TOKEN),
            ("NAPL_SYNC_SERVER", fake.url.as_str()),
        ],
    );
    assert_eq!(outcome(&ran), (34, "unavailable"), "{}{}", ran.out, ran.err);
    assert_eq!(count(&fake, mark, "GET", "/demo/refs"), 5);
    let detail = ran.body["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("5 tries"), "{detail}");
    assert_eq!(notices(&ran), 1, "{}", ran.err);
    assert!(
        !ran.shows(TOKEN) && !ran.shows(FAULT_BODY),
        "{}{}",
        ran.out,
        ran.err
    );
}

#[test]
fn a_503_that_names_no_wait_is_tried_after_half_a_second_and_then_longer() {
    let fake = Fake::start();
    let (repo, _) = committed(&fake);
    fake.state().faults = vec![Fault {
        seconds: None,
        ..busy("GET", "/demo/refs", 100)
    }];
    let started = Instant::now();
    let ran = napl_sync(&repo, &["push"], &[]);
    let took = started.elapsed();
    assert_eq!(outcome(&ran), (34, "unavailable"), "{}{}", ran.out, ran.err);
    assert!(took >= Duration::from_millis(7_500), "{took:?}");
    assert!(took < Duration::from_secs(40), "{took:?}");
}

#[test]
fn a_named_wait_is_held_to_ten_seconds() {
    let fake = Fake::start();
    let (repo, commit) = committed(&fake);
    fake.state().faults = vec![Fault {
        seconds: Some(3_600),
        in_header: true,
        ..busy("GET", "/demo/refs", 1)
    }];
    let started = Instant::now();
    let ran = napl_sync(&repo, &["push"], &[]);
    let took = started.elapsed();
    assert_eq!(outcome(&ran), (0, "pushed"), "{}{}", ran.out, ran.err);
    assert!(pushed_to(&fake, &commit));
    assert!(took >= Duration::from_secs(10), "{took:?}");
    assert!(took < Duration::from_secs(40), "{took:?}");
}

#[test]
fn a_device_login_that_polls_keeps_its_own_rhythm() {
    let fake = Fake::start();
    let repo = Repo::new();
    fake.state().faults = vec![
        busy("POST", "/v1/auth/device", 1),
        Fault {
            seconds: Some(10),
            ..busy("POST", "/v1/auth/token", 1)
        },
    ];
    let started = Instant::now();
    let ran = napl_sync(&repo, &["login", "--server", &fake.url], &[]);
    let took = started.elapsed();
    assert_eq!(outcome(&ran), (0, "logged-in"), "{}{}", ran.out, ran.err);
    assert!(took < Duration::from_secs(9), "{took:?}");
    assert_eq!(count(&fake, 0, "POST", "/v1/auth/token"), 3);
}

#[cfg(unix)]
#[test]
fn a_round_of_run_that_gives_up_is_followed_by_the_next() {
    let fake = Fake::start();
    let (repo, commit) = committed(&fake);
    fake.state().faults = vec![busy("GET", "/demo/refs", 7)];
    let running = Loop::start(&repo, &[]);
    until("the loop never pushed", || pushed_to(&fake, &commit));
    let stopped = running.stop();
    assert_eq!(outcome(&stopped), (0, "stopped"), "{}", stopped.out);
    assert_eq!(notices(&stopped), 1, "{}", stopped.err);
    let gave_up = stopped
        .err
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .any(|report| report["outcome"] == "unavailable");
    assert!(gave_up, "{}", stopped.err);
}

#[test]
fn a_swap_carried_out_by_the_last_try_counts() {
    let fake = Fake::start();
    let (repo, commit) = committed(&fake);
    fake.state().faults = vec![
        busy("POST", "/refs/branches/main:cas", 4),
        Fault {
            carried_out: true,
            ..busy("POST", "/refs/branches/main:cas", 1)
        },
    ];
    let mark = fake.mark();
    let ran = napl_sync(&repo, &["push"], &[]);
    assert_eq!(outcome(&ran), (0, "pushed"), "{}{}", ran.out, ran.err);
    assert!(pushed_to(&fake, &commit));
    assert_eq!(count(&fake, mark, "POST", "/refs/branches/main:cas"), 5);
}

#[test]
fn a_command_that_makes_something_asks_once() {
    for (args, path) in [
        (vec!["web"], "/v1/auth/web-links"),
        (
            vec!["invite", "--principal", "bob", "--role", "reviewer"],
            "/v1/p/demo/invitations",
        ),
        (vec!["token", "--role", "ci"], "/v1/p/demo/tokens"),
    ] {
        let fake = Fake::start();
        let (repo, _) = committed(&fake);
        fake.state().faults = vec![busy("POST", path, 100)];
        let mark = fake.mark();
        let ran = napl_sync(&repo, &args, &[]);
        assert_eq!(outcome(&ran), (34, "unavailable"), "{}{}", ran.out, ran.err);
        assert_eq!(count(&fake, mark, "POST", path), 1, "{args:?}");
        assert!(ran.shows("not asked again"), "{}{}", ran.out, ran.err);
        assert_eq!(notices(&ran), 0, "{}", ran.err);
    }
}
