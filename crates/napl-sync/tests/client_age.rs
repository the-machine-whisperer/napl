mod support;

use std::path::PathBuf;

use serde_json::{json, Value};
use support::{napl_sync, Commit, Fake, Fault, Ran, Repo};

const TOLD: &str = "support for this version of napl-sync ended";
const HEADERS: [&str; 5] = [
    "host",
    "authorization",
    "content-type",
    "content-length",
    "napl-client",
];

fn client() -> String {
    let named = concat!("napl-sync/", env!("CARGO_PKG_VERSION"));
    match option_env!("NAPL_SYNC_RELEASED") {
        Some(date) if !date.is_empty() => format!("{named}; released={date}"),
        _ => named.to_string(),
    }
}

fn committed(fake: &Fake) -> (Repo, Commit) {
    let repo = Repo::logged_in(fake);
    let commit = repo.commit("# Greet\n", "fn greet() {}\n");
    (repo, commit)
}

fn aged(fake: &Fake, link: &str) {
    fake.state().answer_headers = vec![
        "deprecation: @1767225600".to_string(),
        format!("link: <{link}>; rel=\"deprecation\""),
    ];
}

fn succeeded(ran: &Ran) {
    assert_eq!(ran.code, 0, "{}{}", ran.out, ran.err);
}

fn told(ran: &Ran) -> usize {
    ran.err.lines().filter(|line| line.contains(TOLD)).count()
}

fn notice(repo: &Repo) -> PathBuf {
    repo.path().join(".napl/sync-notice.json")
}

fn kept(repo: &Repo) -> Value {
    serde_json::from_slice(&std::fs::read(notice(repo)).expect("a notice")).expect("JSON")
}

#[test]
fn every_request_carries_the_client_header_and_nothing_more_about_the_client() {
    let fake = Fake::start();
    let repo = Repo::new();
    let mark = fake.mark();
    succeeded(&napl_sync(&repo, &["login", "--server", &fake.url], &[]));
    succeeded(&napl_sync(&repo, &["link", "--project", "demo"], &[]));
    repo.commit("# Greet\n", "fn greet() {}\n");
    for command in [["push"], ["pull"], ["whoami"], ["logout"]] {
        succeeded(&napl_sync(&repo, &command, &[]));
    }
    let requests = fake.since(mark);
    assert!(requests.len() > 8, "{requests:?}");
    for request in &requests {
        let mut sent = Vec::new();
        for line in &request.head {
            let (name, value) = line.split_once(": ").expect("a header");
            assert!(HEADERS.contains(&name), "{}: {line}", request.path);
            if name == "napl-client" {
                sent.push(value);
            }
        }
        assert_eq!(sent, [client().as_str()], "{}", request.path);
    }
}

#[test]
fn an_old_client_is_told_once_keeps_the_notice_without_a_token_and_drops_it() {
    let fake = Fake::start();
    let (repo, commit) = committed(&fake);
    let token = fake.state().access.clone();
    aged(
        &fake,
        &format!("https://napl.example/docs/sync?token={token}&a=1#client-versions"),
    );
    let pushed = napl_sync(&repo, &["push"], &[]);
    succeeded(&pushed);
    assert_eq!(pushed.body["outcome"], "pushed", "{}", pushed.out);
    assert_eq!(
        fake.state().refs.get("branches/main"),
        Some(&commit.snapshot)
    );
    assert_eq!(told(&pushed), 1, "{}", pushed.err);
    assert!(pushed.err.contains("2026-01-01"), "{}", pushed.err);
    assert!(!pushed.shows(&token), "{}{}", pushed.out, pushed.err);
    assert_eq!(
        kept(&repo),
        json!({"v": 1, "supportEnded": "2026-01-01", "link": "https://napl.example/docs/sync#client-versions"})
    );
    let ignored = std::fs::read_to_string(repo.path().join(".napl/.gitignore")).expect("ignore");
    assert!(
        ignored.lines().any(|line| line == "sync-notice.json"),
        "{ignored}"
    );

    fake.state().faults = vec![Fault {
        method: "GET",
        path: "refs/branches/main",
        times: 1,
        status: 502,
        outcome: "unavailable",
        ..Fault::default()
    }];
    fake.state().answer_headers.clear();
    assert_eq!(napl_sync(&repo, &["pull"], &[]).code, 34);
    assert!(
        notice(&repo).exists(),
        "a failing answer is no later answer"
    );

    let pulled = napl_sync(&repo, &["pull"], &[]);
    succeeded(&pulled);
    assert_eq!(told(&pulled), 0, "{}", pulled.err);
    assert!(!notice(&repo).exists());
}

#[test]
fn a_link_that_holds_the_token_is_left_out_and_a_dry_run_writes_nothing() {
    let fake = Fake::start();
    let (repo, _) = committed(&fake);
    let token = fake.state().access.clone();
    aged(&fake, &format!("https://napl.example/t/{token}"));
    let dry = napl_sync(&repo, &["push", "--dry-run"], &[]);
    succeeded(&dry);
    assert_eq!(told(&dry), 1, "{}", dry.err);
    assert!(!dry.shows(&token), "{}{}", dry.out, dry.err);
    assert!(!notice(&repo).exists());

    succeeded(&napl_sync(&repo, &["push"], &[]));
    assert_eq!(kept(&repo), json!({"v": 1, "supportEnded": "2026-01-01"}));
}
