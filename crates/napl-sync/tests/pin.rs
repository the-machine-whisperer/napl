#![cfg(unix)]

mod support;

use napl::requires::{check, install_command, refusal_detail, INSTALLED};
use serde_json::json;
use support::{compiled, files_under, napl_sync, Commit, Fake, Loop, Ran, Repo};

const PIN: &str = ".napl/requires.json";

fn pins() -> [(&'static str, String); 3] {
    let pin = |range: &str, contract: u32| {
        json!({"v": 1, "napl": range, "contract": contract}).to_string()
    };
    [
        ("unreadable", "not a pin".to_string()),
        ("out of range", pin("^99.0.0", 5)),
        ("contract 4", pin(&format!("^{INSTALLED}"), 4)),
    ]
}

fn fitting() -> String {
    json!({"v": 1, "napl": format!("^{INSTALLED}"), "contract": 5}).to_string()
}

fn ready(fake: &Fake) -> (Repo, Commit) {
    let repo = Repo::logged_in(fake);
    let commit = repo.commit("# Greet\n", "fn greet() {}\n");
    (repo, commit)
}

fn set_pin(repo: &Repo, text: &str) {
    std::fs::write(repo.path().join(PIN), text).expect("pin");
}

fn assert_refused(ran: &Ran, repo: &Repo) {
    let pin = check(repo.path());
    assert_eq!(ran.code, 24, "{}{}", ran.out, ran.err);
    assert_eq!(ran.body["outcome"], "unsupported-version", "{}", ran.body);
    assert_eq!(
        ran.body["detail"],
        refusal_detail(&pin).expect("a refusal"),
        "{}",
        ran.body
    );
    assert_eq!(ran.body["install"], install_command(&pin), "{}", ran.body);
}

#[test]
fn push_and_pull_ask_the_pin_before_they_send_read_or_write_anything() {
    for (name, pin) in pins() {
        for args in [&["push"][..], &["push", "--dry-run"], &["pull"]] {
            let fake = Fake::start();
            let (repo, _) = ready(&fake);
            set_pin(&repo, &pin);
            let held = files_under(&repo.path().join(".napl"));
            let mark = fake.mark();
            let ran = napl_sync(&repo, args, &[]);
            if name == "contract 4" && args[0] == "push" {
                assert_eq!(ran.code, 0, "{name} {args:?}: {}{}", ran.out, ran.err);
                assert!(!fake.since(mark).is_empty(), "{name} {args:?}");
            } else {
                assert_refused(&ran, &repo);
                assert_eq!(fake.since(mark).len(), 0, "{name} {args:?}");
                assert_eq!(files_under(&repo.path().join(".napl")), held, "{name}");
            }
        }
    }
}

#[test]
fn run_reports_a_refusing_pin_as_a_failed_round_and_reads_the_pin_again() {
    for (name, pin) in pins().into_iter().filter(|(name, _)| *name != "contract 4") {
        let fake = Fake::start();
        let (repo, commit) = ready(&fake);
        set_pin(&repo, &pin);
        let held = files_under(&repo.path().join(".napl"));
        let mark = fake.mark();
        let running = Loop::start(&repo, &[]);
        let first = running.line();
        assert_eq!(first["outcome"], "unsupported-version", "{name}: {first}");
        assert_eq!(first["exitCode"], 24, "{name}: {first}");
        assert_eq!(first["pin"], PIN, "{name}: {first}");
        assert_eq!(fake.since(mark).len(), 0, "{name}");
        assert_eq!(files_under(&repo.path().join(".napl")), held, "{name}");
        set_pin(&repo, &fitting());
        let next = running.line();
        assert_eq!(next["push"]["outcome"], "pushed", "{name}: {next}");
        assert_eq!(next["pull"]["outcome"], "up-to-date", "{name}: {next}");
        assert_eq!(
            fake.state().refs.get("branches/main"),
            Some(&commit.snapshot)
        );
        let stopped = running.stop();
        assert_eq!(
            (stopped.code, stopped.body["outcome"].as_str()),
            (0, Some("stopped")),
            "{}{}",
            stopped.out,
            stopped.err
        );
    }
}

#[test]
fn run_under_contract_4_pushes_and_refuses_the_pull() {
    let fake = Fake::start();
    let (repo, commit) = ready(&fake);
    set_pin(&repo, &pins()[2].1);
    let running = Loop::start(&repo, &[]);
    let first = running.line();
    assert_eq!(first["outcome"], "unsupported-version", "{first}");
    assert_eq!(first["install"], "napl migrate", "{first}");
    assert_eq!(first["push"]["outcome"], "pushed", "{first}");
    assert_eq!(first.get("pull"), None, "{first}");
    assert_eq!(
        fake.state().refs.get("branches/main"),
        Some(&commit.snapshot)
    );
    let stopped = running.stop();
    assert_eq!(stopped.code, 0, "{}{}", stopped.out, stopped.err);
}

#[test]
fn a_store_of_contract_4_without_a_pin_lets_push_go_and_refuses_the_pull() {
    let fake = Fake::start();
    let (repo, _) = ready(&fake);
    std::fs::remove_file(repo.path().join(PIN)).expect("unpin");
    let pushed = napl_sync(&repo, &["push"], &[]);
    assert_eq!(pushed.body["outcome"], "pushed", "{}", pushed.body);
    let mark = fake.mark();
    let pulled = napl_sync(&repo, &["pull"], &[]);
    assert_refused(&pulled, &repo);
    assert_eq!(pulled.body["install"], "napl migrate", "{}", pulled.body);
    assert_eq!(fake.since(mark).len(), 0);
}

#[test]
fn no_pin_and_a_pin_in_range_change_nothing() {
    for pin in [None, Some(fitting())] {
        let fake = Fake::start();
        let repo = Repo::logged_in(&fake);
        compiled(&repo, 5);
        match &pin {
            Some(pin) => set_pin(&repo, pin),
            None => std::fs::remove_file(repo.path().join(PIN)).expect("unpin"),
        }
        for (args, outcome) in [(["push"], "pushed"), (["pull"], "up-to-date")] {
            let ran = napl_sync(&repo, &args, &[]);
            assert_eq!(ran.body["outcome"], outcome, "{pin:?}: {}", ran.body);
        }
    }
}

#[test]
fn the_other_commands_do_not_ask_the_pin() {
    let fake = Fake::start();
    let (repo, _) = ready(&fake);
    set_pin(&repo, "not a pin");
    for args in [
        &["login", "--server", &fake.url][..],
        &["whoami"],
        &["link", "--project", "demo"],
        &["web"],
        &["invite", "--principal", "bob", "--role", "reviewer"],
        &["token", "--role", "ci"],
        &["service", "print"],
        &["logout"],
    ] {
        let ran = napl_sync(&repo, args, &[]);
        assert_ne!(ran.body["outcome"], "unsupported-version", "{args:?}");
    }
}
