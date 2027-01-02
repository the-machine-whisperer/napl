mod support;

use napl_sync::app::run;
use serde_json::{json, Value};
use support::{land, parts_of, Commit, Fake, Repo, Request, BATCH, MARKER};

fn commit(repo: &Repo, number: usize) -> Commit {
    repo.commit(
        &format!("# Greet\nSay hello {number} times.\n"),
        &format!("fn hello() {{ {number}; }}\n"),
    )
}

fn pushed_once(batch: bool) -> (Fake, Repo, Commit) {
    let fake = Fake::start();
    fake.state().batch = batch.then_some(BATCH);
    let repo = Repo::logged_in(&fake);
    let first = commit(&repo, 1);
    let pushed = repo.run(&["push"]);
    assert_eq!(pushed.body["outcome"], "pushed", "{}", pushed.body);
    (fake, repo, first)
}

fn swaps(requests: &[Request]) -> usize {
    requests
        .iter()
        .filter(|request| request.path.ends_with("branches/main:cas"))
        .count()
}

fn uploaded(requests: &[Request]) -> Vec<String> {
    let mut names = Vec::new();
    for request in requests {
        if request.method == "PUT" {
            let name = request.path.rsplit('/').next().expect("a name");
            names.push(name.trim_end_matches("?relayed=true").to_string());
        } else if request.method == "POST" && request.path.ends_with("/objects") {
            let parts = parts_of(&request.body).expect("a batch");
            names.extend(parts.into_iter().map(|part| part.name));
        }
    }
    names
}

fn holds(fake: &Fake, name: &str) -> bool {
    fake.state().objects.contains_key(name)
}

fn detail(body: &Value) -> &str {
    body["detail"].as_str().expect("a detail")
}

#[test]
fn a_swap_answered_closure_missing_sends_what_is_named_and_is_made_once_more() {
    for batch in [true, false] {
        let (fake, repo, first) = pushed_once(batch);
        fake.state().objects.remove(&first.state);
        commit(&repo, 2);
        let mark = fake.mark();
        let pushed = repo.run(&["push"]);
        assert_eq!(pushed.body["outcome"], "pushed", "{}", pushed.body);
        assert_eq!(swaps(&fake.since(mark)), 2);
        assert!(uploaded(&fake.since(mark)).contains(&first.state));
        assert!(holds(&fake, &first.state));
    }
}

#[test]
fn a_swap_answered_closure_missing_again_ends_there_and_code_is_never_sent() {
    let (fake, repo, first) = pushed_once(true);
    fake.state().claims_missing = vec![first.state.clone(), first.code.clone()];
    commit(&repo, 2);
    let mark = fake.mark();
    let refused = repo.run(&["push"]);
    assert_eq!(refused.exit_code, 33, "{}", refused.body);
    assert_eq!(refused.body["serverOutcome"], "closure-missing");
    assert_eq!(swaps(&fake.since(mark)), 2);
    let sent = uploaded(&fake.since(mark));
    assert!(sent.contains(&first.state));
    assert!(!sent.contains(&first.code), "{sent:?}");
    assert!(
        detail(&refused.body).contains(&first.code),
        "{}",
        refused.body
    );
}

#[test]
fn an_object_neither_side_holds_is_named() {
    let (fake, repo, first) = pushed_once(true);
    let lost = "ab".repeat(32);
    let mut records = serde_json::Map::new();
    records.insert(format!("provenance/{}", first.state), json!([lost]));
    fake.state()
        .records
        .insert("branches/main".to_string(), Value::Object(records));
    land(&repo, "p-1", "Say hello and bow.");
    let mark = fake.mark();
    let refused = repo.run(&["push"]);
    assert_eq!(refused.exit_code, 33, "{}", refused.body);
    assert_eq!(swaps(&fake.since(mark)), 2);
    assert!(detail(&refused.body).contains(&lost), "{}", refused.body);
    assert!(!uploaded(&fake.since(mark)).contains(&lost));
}

#[test]
fn recheck_asks_about_all_the_branch_reaches_and_sends_what_is_gone() {
    let (fake, repo, first) = pushed_once(true);
    let landing = land(&repo, "p-1", "Say hello and bow.");
    assert_eq!(repo.run(&["push"]).exit_code, 0);
    for name in [&first.state, &landing.provenance, &landing.theirs] {
        fake.state().objects.remove(name);
    }
    let unaware = repo.run(&["push"]);
    assert_eq!(unaware.body["outcome"], "up-to-date", "{}", unaware.body);
    assert!(!holds(&fake, &first.state));
    let mark = fake.mark();
    let checked = repo.run(&["push", "--recheck"]);
    assert_eq!(checked.body["outcome"], "pushed", "{}", checked.body);
    for name in [&first.state, &landing.provenance, &landing.theirs] {
        assert!(holds(&fake, name), "{name}");
    }
    assert_eq!(swaps(&fake.since(mark)), 0);
    let again = repo.run(&["push", "--recheck"]);
    assert_eq!(again.body["outcome"], "up-to-date", "{}", again.body);
}

#[test]
fn the_filter_and_the_size_limit_see_what_a_repair_sends_before_it_is_sent() {
    let marked = format!("# Greet\n{MARKER}\n");
    let large = format!("# Greet\n{}\n", "a".repeat(16 * 1024 * 1024));
    for (prompt, exit) in [(marked, 32), (large, 23)] {
        for recheck in [false, true] {
            let fake = Fake::start();
            let repo = Repo::logged_in(&fake);
            let first = repo.commit(&prompt, "fn hello() {}\n");
            let stored = repo.store().join("objects").join(&first.prompt[..2]);
            let envelope = std::fs::read(stored.join(&first.prompt[2..])).expect("loose");
            fake.state().objects.insert(first.prompt.clone(), envelope);
            let permissive = |_: &str| Vec::new();
            let argv = ["push".to_string()];
            let pushed = run(&argv, &repo.env(), Some(&permissive));
            assert_eq!(pushed.exit_code, 0, "{}", pushed.body);
            fake.state().objects.remove(&first.prompt);
            let mark = fake.mark();
            let refused = if recheck {
                repo.run(&["push", "--recheck"])
            } else {
                commit(&repo, 2);
                repo.run(&["push"])
            };
            assert_eq!(refused.exit_code, exit, "{}", refused.body);
            assert!(!uploaded(&fake.since(mark)).contains(&first.prompt));
            if recheck {
                assert_eq!(uploaded(&fake.since(mark)), Vec::<String>::new());
            }
        }
    }
}

#[test]
fn a_pull_of_an_object_the_server_no_longer_has_names_recheck() {
    let (fake, _, first) = pushed_once(true);
    fake.state().objects.remove(&first.state);
    let empty = Repo::logged_in(&fake);
    let pulled = empty.run(&["pull"]);
    assert_eq!(pulled.exit_code, 25, "{}", pulled.body);
    assert!(
        detail(&pulled.body).contains(&first.state),
        "{}",
        pulled.body
    );
    assert!(
        detail(&pulled.body).contains("napl-sync push --recheck"),
        "{}",
        pulled.body
    );
}
