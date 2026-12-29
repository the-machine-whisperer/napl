#![cfg(unix)]

mod support;

use std::process::Command;

use napl_store::store_hash::{canonical_json, ObjectKind};
use napl_store::store_io::read_object;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use support::{command, files_under, napl_sync, ran, until, writes, Commit, Fake, Loop, Ran, Repo};

const TOKEN: &str = "grant-7f3a9c2e51d04b88-secret";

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

fn with_token(repo: &Repo, args: &[&str], token: &str, server: &str) -> Ran {
    napl_sync(
        repo,
        args,
        &[("NAPL_SYNC_TOKEN", token), ("NAPL_SYNC_SERVER", server)],
    )
}

fn outcome(ran: &Ran) -> (i32, &str) {
    (ran.code, ran.body["outcome"].as_str().unwrap_or_default())
}

fn assert_nowhere(token: &str, repo: &Repo, fake: &Fake, runs: &[&Ran]) {
    for ran in runs {
        assert!(!ran.shows(token), "{}{}", ran.out, ran.err);
    }
    assert!(!files_under(&repo.path().join(".napl")).contains(token));
    assert!(!files_under(&repo.config).contains(token));
    assert!(!fake.sent_bytes(token));
}

fn auth_posts(fake: &Fake) -> Vec<String> {
    fake.since(0)
        .into_iter()
        .map(|request| request.path)
        .filter(|path| {
            path.starts_with("/v1/auth/device")
                || path == "/v1/auth/token"
                || path == "/v1/auth/refresh"
        })
        .collect()
}

#[test]
fn a_project_token_signs_in_push_pull_and_whoami_and_stores_nothing() {
    let fake = Fake::start();
    let repo = linked(&fake);
    let commit = repo.commit("# Greet\n", "fn greet() {}\n");

    let pushed = with_token(&repo, &["push"], TOKEN, &fake.url);
    assert_eq!(outcome(&pushed), (0, "pushed"), "{}", pushed.body);
    assert_eq!(
        fake.state().refs.get("branches/main"),
        Some(&commit.snapshot)
    );
    let pulled = with_token(&repo, &["pull"], TOKEN, &fake.url);
    assert_eq!(outcome(&pulled), (0, "up-to-date"), "{}", pulled.body);
    let linked_server = with_token(&repo, &["whoami"], TOKEN, &fake.url);
    assert_eq!(linked_server.body["principal"], "grant");
    let elsewhere = Repo::new();
    let named = with_token(
        &elsewhere,
        &["whoami", "--server", &fake.url],
        TOKEN,
        &fake.url,
    );
    assert_eq!(named.body["principal"], "grant", "{}", named.err);

    assert!(!repo.config.exists(), "nothing is stored");
    assert!(!elsewhere.config.exists(), "nothing is stored");
    assert_eq!(auth_posts(&fake), Vec::<String>::new());
    assert_nowhere(TOKEN, &repo, &fake, &[&pushed, &pulled, &linked_server]);
}

#[test]
fn run_uses_the_project_token_and_never_prints_it() {
    let fake = Fake::start();
    let repo = linked(&fake);
    let commit = repo.commit("# Greet\n", "fn greet() {}\n");
    let running = Loop::start(
        &repo,
        &[("NAPL_SYNC_TOKEN", TOKEN), ("NAPL_SYNC_SERVER", &fake.url)],
    );
    until("the loop never pushed", || {
        fake.state().refs.get("branches/main") == Some(&commit.snapshot)
    });
    let first = running.line();
    let stopped = running.stop();
    assert_eq!(outcome(&stopped), (0, "stopped"), "{}", stopped.out);
    assert!(!first.to_string().contains(TOKEN));
    assert!(!repo.config.exists(), "nothing is stored");
    assert_nowhere(TOKEN, &repo, &fake, &[&stopped]);
}

#[test]
fn a_refused_project_token_ends_unauthenticated_and_nothing_is_refreshed() {
    let fake = Fake::start();
    let repo = Repo::logged_in(&fake);
    repo.commit("# Greet\n", "fn greet() {}\n");
    let stored = files_under(&repo.config);
    let refused = "grant-nobody-knows-0451";
    let mark = fake.mark();
    let mut runs = Vec::new();
    for args in [
        &["push"][..],
        &["pull"],
        &["whoami"],
        &["run", "--interval", "1"],
    ] {
        let ran = with_token(&repo, args, refused, &fake.url);
        assert_eq!(
            outcome(&ran),
            (30, "unauthenticated"),
            "{args:?}: {}",
            ran.body
        );
        runs.push(ran);
    }
    assert!(fake
        .since(mark)
        .iter()
        .all(|request| request.path != "/v1/auth/refresh"));
    assert_eq!(files_under(&repo.config), stored, "the login is untouched");
    assert_nowhere(refused, &repo, &fake, &runs.iter().collect::<Vec<&Ran>>());
}

#[test]
fn a_project_token_goes_only_to_a_server_the_workspace_or_the_caller_named() {
    let fake = Fake::start();
    let other = Fake::start();
    let repo = Repo::new();
    let login = napl_sync(&repo, &["login", "--server", &fake.url], &[]);
    assert_eq!(login.code, 0, "{}", login.err);

    let mark = fake.mark();
    let unnamed = with_token(&repo, &["whoami"], TOKEN, &fake.url);
    assert_eq!(outcome(&unnamed), (2, "prerequisite"), "{}", unnamed.body);
    assert_eq!(unnamed.body["missing"], "link");
    assert!(fake.since(mark).is_empty(), "{:?}", fake.since(mark));

    other.state().grants.insert(TOKEN.to_string());
    let named = with_token(
        &repo,
        &["whoami", "--server", &other.url],
        TOKEN,
        &other.url,
    );
    assert_eq!(named.body["principal"], "grant", "{}", named.body);
    assert!(fake.since(mark).is_empty(), "{:?}", fake.since(mark));
}

#[test]
fn a_command_that_needs_a_person_refuses_a_project_token() {
    let fake = Fake::start();
    let repo = Repo::logged_in(&fake);
    let mark = fake.mark();
    for args in [
        &["login", "--server", &fake.url][..],
        &["logout"],
        &["web"],
        &["invite", "--principal", "bob", "--role", "reviewer"],
        &["token", "--role", "ci"],
    ] {
        let ran = with_token(&repo, args, TOKEN, &fake.url);
        assert_eq!(outcome(&ran), (2, "usage"), "{args:?}: {}", ran.body);
        assert!(
            ran.body["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("NAPL_SYNC_TOKEN"),
            "{args:?}: {}",
            ran.body
        );
        assert!(!ran.shows(TOKEN), "{}{}", ran.out, ran.err);
    }
    assert!(fake.since(mark).is_empty(), "{:?}", fake.since(mark));
}

fn broken(repo: &Repo, args: &[&str], value: &std::ffi::OsStr) -> Ran {
    let mut command: Command = command(repo, args, &[]);
    command.env("NAPL_SYNC_TOKEN", value);
    ran(command)
}

#[test]
fn an_empty_or_broken_project_token_is_usage_and_its_text_is_shown_nowhere() {
    let fake = Fake::start();
    let repo = Repo::logged_in(&fake);
    repo.commit("# Greet\n", "fn greet() {}\n");
    let mark = fake.mark();
    let mut given: Vec<std::ffi::OsString> = [
        "",
        "halfone halftwo",
        "halfone\thalftwo",
        "halfone\n",
        " halfone",
        "half\u{1}one",
        "half\u{a0}one",
    ]
    .into_iter()
    .map(Into::into)
    .collect();
    given.push(std::os::unix::ffi::OsStringExt::from_vec(
        b"half\xffone".to_vec(),
    ));
    for value in &given {
        for args in [&["push"][..], &["pull"], &["run"], &["whoami"]] {
            let ran = broken(&repo, args, value);
            assert_eq!(
                outcome(&ran),
                (2, "usage"),
                "{value:?} {args:?}: {}{}",
                ran.out,
                ran.err
            );
            assert!(!ran.shows("half"), "{}{}", ran.out, ran.err);
        }
    }
    assert!(fake.since(mark).is_empty(), "{:?}", fake.since(mark));
}

#[test]
fn a_token_typed_after_a_flag_is_not_echoed_back() {
    let fake = Fake::start();
    let repo = linked(&fake);
    let typed = format!("--token={TOKEN}");
    for args in [&["push", typed.as_str()][..], &[typed.as_str()]] {
        let ran = napl_sync(&repo, args, &[]);
        assert_eq!(outcome(&ran), (2, "usage"));
        assert!(!ran.shows(TOKEN), "{}{}", ran.out, ran.err);
    }
}

fn owner(fake: &Fake) -> Repo {
    let repo = Repo::new();
    for args in [
        &["login", "--server", &fake.url][..],
        &["link", "--project", "demo"],
    ] {
        let ran = napl_sync(&repo, args, &[]);
        assert_eq!(ran.code, 0, "{}{}", ran.out, ran.err);
    }
    repo
}

#[test]
fn invite_asks_for_an_invitation_and_answers_with_the_link() {
    let fake = Fake::start();
    let repo = owner(&fake);
    let invited = napl_sync(
        &repo,
        &[
            "invite",
            "--principal",
            "bob@example.org",
            "--role",
            "contributor",
        ],
        &[],
    );
    assert_eq!(outcome(&invited), (0, "invited"), "{}", invited.body);
    assert_eq!(
        invited.body["url"],
        format!("{}/invite/single-use", fake.url)
    );
    assert_eq!(invited.body["expiresIn"], 604800);
    assert_eq!(
        fake.state().invitations,
        vec![json!({"principal": "bob@example.org", "role": "contributor"})]
    );

    for args in [
        &["invite", "--role", "owner"][..],
        &["invite", "--principal", "bob"],
    ] {
        let ran = napl_sync(&repo, args, &[]);
        assert_eq!(outcome(&ran), (2, "usage"), "{args:?}: {}", ran.body);
    }
    assert_eq!(fake.state().invitations.len(), 1);

    fake.state().not_owner = true;
    let refused = napl_sync(
        &repo,
        &["invite", "--principal", "eve", "--role", "owner"],
        &[],
    );
    assert_eq!(outcome(&refused), (33, "refused"), "{}", refused.body);
    assert_eq!(refused.body["serverOutcome"], "forbidden");
}

#[test]
fn token_mints_a_project_token_that_is_printed_once_and_then_works() {
    let fake = Fake::start();
    let repo = owner(&fake);
    let minted = napl_sync(
        &repo,
        &["token", "--role", "ci", "--expires-in", "3600"],
        &[],
    );
    assert_eq!(outcome(&minted), (0, "token-minted"), "{}", minted.body);
    let token = minted.body["token"].as_str().expect("token").to_string();
    assert_eq!(minted.out.matches(&token).count(), 1, "{}", minted.out);
    assert!(!minted.err.contains(&token), "{}", minted.err);
    assert!(!files_under(&repo.path().join(".napl")).contains(&token));
    assert!(!files_under(&repo.config).contains(&token));
    assert_eq!(
        fake.state().minted,
        vec![json!({"role": "ci", "expiresIn": 3600})]
    );

    let unbounded = napl_sync(&repo, &["token", "--role", "reviewer"], &[]);
    assert_eq!(outcome(&unbounded), (0, "token-minted"));
    assert_eq!(fake.state().minted[1], json!({"role": "reviewer"}));

    let mark = fake.mark();
    for args in [
        &["token"][..],
        &["token", "--role", "ci", "--expires-in", "soon"],
        &["token", "--role", "ci", "--expires-in", "0"],
    ] {
        let ran = napl_sync(&repo, args, &[]);
        assert_eq!(outcome(&ran), (2, "usage"), "{args:?}: {}", ran.body);
    }
    assert!(fake.since(mark).is_empty());

    repo.commit("# Greet\n", "fn greet() {}\n");
    let pushed = with_token(&repo, &["push"], &token, &fake.url);
    assert_eq!(outcome(&pushed), (0, "pushed"), "{}", pushed.body);
}

fn conflict_ref(branch: &str) -> String {
    let digest: String = Sha256::digest(format!("branches/{branch}").as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("conflicts/{}", &digest[..32])
}

fn predict(fake: &Fake, branch: &str, source_value: &str) -> String {
    let report = json!({
        "v": 1,
        "source": format!("branches/{branch}"),
        "sourceValue": source_value,
        "target": "branches/main",
        "targetValue": "0".repeat(64),
        "conflicts": [{
            "level": "sentence", "module": "rust:greet", "atomIndex": 2, "subIndex": 1,
            "base": "It says hello.", "ours": "It says hi.", "theirs": "It says good day.",
        }],
    });
    let scratch = Repo::new();
    let hash = scratch.object(ObjectKind::Blob, &canonical_json(&report));
    let envelope = read_object(&scratch.store(), &hash)
        .expect("read")
        .expect("published");
    let mut state = fake.state();
    state.objects.insert(hash.clone(), envelope);
    state.refs.insert(conflict_ref(branch), hash);
    conflict_ref(branch)
}

fn named(name: &str) -> Value {
    json!([{
        "ref": name,
        "target": "branches/main",
        "conflicts": [{"level": "sentence", "module": "rust:greet", "atomIndex": 2, "subIndex": 1}],
    }])
}

fn on_a_feature_branch(fake: &Fake) -> (Repo, Commit) {
    let repo = Repo::logged_in(fake);
    std::fs::write(repo.path().join(".git/HEAD"), "ref: refs/heads/feature/x\n").expect("head");
    let commit = repo.commit("# Greet\n", "fn greet() {}\n");
    (repo, commit)
}

#[test]
fn a_predicted_conflict_of_this_branch_is_named_after_a_push_and_a_pull() {
    let fake = Fake::start();
    let (repo, commit) = on_a_feature_branch(&fake);

    let clean = napl_sync(&repo, &["push"], &[]);
    assert_eq!(outcome(&clean), (0, "pushed"), "{}", clean.body);
    assert_eq!(clean.body.get("predictedConflicts"), None);

    let name = predict(&fake, "feature/x", &commit.snapshot);
    for (args, expected) in [(["push"], "up-to-date"), (["pull"], "up-to-date")] {
        let ran = napl_sync(&repo, &args, &[]);
        assert_eq!(outcome(&ran), (0, expected), "{}", ran.body);
        assert_eq!(ran.body["predictedConflicts"], named(&name), "{}", ran.body);
    }

    predict(&fake, "feature/x", &"1".repeat(64));
    let stale = napl_sync(&repo, &["pull"], &[]);
    assert_eq!(stale.body.get("predictedConflicts"), None, "{}", stale.body);

    fake.state().refs.insert(name.clone(), "2".repeat(64));
    for args in [["push"], ["pull"]] {
        let unreadable = napl_sync(&repo, &args, &[]);
        assert_eq!(unreadable.code, 0, "{}", unreadable.body);
        assert_eq!(unreadable.body.get("predictedConflicts"), None);
    }

    fake.state().refs.remove(&name);
    predict(&fake, "feature/other", &commit.snapshot);
    let other = napl_sync(&repo, &["pull"], &[]);
    assert_eq!(other.body.get("predictedConflicts"), None, "{}", other.body);
}

#[test]
fn run_prints_a_line_when_the_predicted_conflict_changes() {
    let fake = Fake::start();
    let (repo, commit) = on_a_feature_branch(&fake);
    let running = Loop::start(&repo, &[]);
    let first = running.line();
    assert_eq!(first["push"]["outcome"], "pushed", "{first}");
    assert_eq!(first["pull"].get("predictedConflicts"), None, "{first}");
    let second = running.line();
    assert_eq!(second["push"]["outcome"], "up-to-date", "{second}");

    let name = predict(&fake, "feature/x", &commit.snapshot);
    let carried = |report: &Value| {
        ["push", "pull"]
            .iter()
            .find_map(|half| report[half].get("predictedConflicts").cloned())
    };
    let appeared = running.line();
    assert_eq!(carried(&appeared), Some(named(&name)), "{appeared}");

    fake.state().refs.remove(&name);
    while carried(&running.line()).is_some() {}
    let stopped = running.stop();
    assert_eq!(outcome(&stopped), (0, "stopped"), "{}", stopped.out);
}

fn refused_as(ran: &Ran, server: &str) {
    assert_eq!(outcome(ran), (33, "refused"), "{}", ran.body);
    assert_eq!(ran.body["serverOutcome"], server, "{}", ran.body);
    let message = format!("the project demo is {server}");
    assert_eq!(ran.body["message"], message.as_str(), "{}", ran.body);
    assert_eq!(ran.body["detail"], message.as_str(), "{}", ran.body);
}

#[test]
fn a_frozen_suspended_or_full_project_is_reported_as_the_server_says() {
    let fake = Fake::start();
    let repo = owner(&fake);
    repo.commit("# Greet\n", "fn greet() {}\n");

    fake.state().frozen = true;
    refused_as(&napl_sync(&repo, &["push"], &[]), "frozen");
    refused_as(&napl_sync(&repo, &["token", "--role", "ci"], &[]), "frozen");
    refused_as(
        &napl_sync(
            &repo,
            &["invite", "--principal", "bob", "--role", "owner"],
            &[],
        ),
        "frozen",
    );
    let read = napl_sync(&repo, &["pull"], &[]);
    assert_eq!(read.code, 0, "reads go on: {}", read.body);
    fake.state().frozen = false;

    fake.state().over_quota = true;
    refused_as(&napl_sync(&repo, &["push"], &[]), "quota-exceeded");
    fake.state().over_quota = false;

    fake.state().suspended = true;
    refused_as(&napl_sync(&repo, &["push"], &[]), "suspended");
    refused_as(&napl_sync(&repo, &["pull"], &[]), "suspended");
}

#[test]
fn run_keeps_going_while_the_project_is_frozen() {
    let fake = Fake::start();
    let repo = Repo::logged_in(&fake);
    let commit = repo.commit("# Greet\n", "fn greet() {}\n");
    fake.state().frozen = true;
    let running = Loop::start(&repo, &[]);
    let first = running.line();
    assert_eq!(first["outcome"], "refused", "{first}");
    assert_eq!(first["serverOutcome"], "frozen", "{first}");
    assert_eq!(first["pull"]["outcome"], "up-to-date", "{first}");
    until("the loop gave up on a frozen project", || {
        writes(&fake.since(0))
            .iter()
            .filter(|write| write.starts_with("PUT "))
            .count()
            >= 2
    });
    fake.state().frozen = false;
    until("the loop never pushed after the thaw", || {
        fake.state().refs.get("branches/main") == Some(&commit.snapshot)
    });
    let stopped = running.stop();
    assert_eq!(outcome(&stopped), (0, "stopped"), "{}", stopped.out);
}
