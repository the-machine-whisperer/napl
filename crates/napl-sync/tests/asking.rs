mod support;

use std::collections::BTreeSet;

use napl_store::store_hash::ObjectKind;
use serde_json::{json, Value};
use support::{land, Commit, Fake, Landing, Repo, Request, BATCH};

const QUESTION: &str = "/v1/p/demo/objects:missing";

fn server() -> Fake {
    let fake = Fake::start();
    fake.state().batch = Some(BATCH);
    fake
}

fn questions(requests: &[Request]) -> Vec<Vec<String>> {
    requests
        .iter()
        .filter(|request| request.path == QUESTION)
        .map(|request| {
            let body: Value = serde_json::from_slice(&request.body).expect("a question");
            body["names"]
                .as_array()
                .expect("names")
                .iter()
                .filter_map(|name| name.as_str().map(str::to_string))
                .collect()
        })
        .collect()
}

fn push(repo: &Repo, fake: &Fake) -> BTreeSet<String> {
    let mark = fake.mark();
    let pushed = repo.run(&["push"]);
    assert_eq!(pushed.body["outcome"], "pushed", "{}", pushed.body);
    let asked = questions(&fake.since(mark));
    assert!(asked.len() <= 1, "{}", asked.len());
    asked.into_iter().flatten().collect()
}

fn commit(repo: &Repo, number: usize) -> Commit {
    repo.commit(
        &format!("# Greet\nSay hello {number} times.\n"),
        &format!("fn hello() {{ {number}; }}\n"),
    )
}

fn walked(commit: &Commit) -> [String; 3] {
    [
        commit.snapshot.clone(),
        commit.state.clone(),
        commit.prompt.clone(),
    ]
}

fn all_of(names: &[String], asked: &BTreeSet<String>) -> bool {
    names.iter().all(|name| asked.contains(name))
}

fn none_of(names: &[String], asked: &BTreeSet<String>) -> bool {
    !names.iter().any(|name| asked.contains(name))
}

#[test]
fn a_push_asks_about_nothing_a_hosted_ref_reaches() {
    let fake = server();
    let repo = Repo::logged_in(&fake);
    let first = commit(&repo, 1);
    let at_first = push(&repo, &fake);
    assert!(all_of(&walked(&first), &at_first));
    assert!(at_first.contains(&first.code), "{at_first:?}");

    let second = commit(&repo, 2);
    let at_second = push(&repo, &fake);
    assert!(all_of(&walked(&second), &at_second));
    assert!(at_second.contains(&second.code));
    assert!(at_second.contains(&second.attribution));
    assert!(at_second.is_disjoint(&at_first), "{at_second:?}");
    assert_eq!(at_second.len(), 8, "{at_second:?}");
}

#[test]
fn a_memory_that_is_lost_torn_or_of_another_server_costs_one_question() {
    let fake = server();
    let repo = Repo::logged_in(&fake);
    let state = repo.path().join(".napl/sync-state.json");
    let mut commits = vec![commit(&repo, 0)];
    push(&repo, &fake);
    let key = format!("{}/demo", fake.url);
    assert!(repo.sync_state()["verified"][&key]
        .as_array()
        .expect("a memory")
        .contains(&json!(commits[0].attribution)));

    let damaged: [Option<&str>; 5] = [
        None,
        Some("{\"v\":1,\"verified\":{\""),
        Some("{\"v\":1,\"verified\":7}"),
        Some("{\"v\":1,\"verified\":{\"http://elsewhere/demo\":[]}}"),
        Some("[]"),
    ];
    for (number, damage) in damaged.into_iter().enumerate() {
        match damage {
            Some(text) => std::fs::write(&state, text).expect("a damaged state"),
            None => std::fs::remove_file(&state).expect("state"),
        }
        let hung: Vec<String> = commits.iter().map(|one| one.attribution.clone()).collect();
        let held: Vec<String> = commits.iter().flat_map(walked).collect();
        commits.push(commit(&repo, 2 * number + 1));
        let asked = push(&repo, &fake);
        assert!(all_of(&hung, &asked), "{damage:?}: asked again, once");
        assert!(none_of(&held, &asked), "{damage:?}");

        let hung: Vec<String> = commits.iter().map(|one| one.attribution.clone()).collect();
        commits.push(commit(&repo, 2 * number + 2));
        let asked = push(&repo, &fake);
        assert!(none_of(&hung, &asked), "{damage:?}: confirmed: {asked:?}");
    }
}

#[test]
fn what_the_server_does_not_confirm_is_asked_again() {
    let fake = server();
    let repo = Repo::logged_in(&fake);
    let first = commit(&repo, 1);
    push(&repo, &fake);
    fake.state().objects.remove(&first.attribution);
    std::fs::remove_file(repo.path().join(".napl/sync-state.json")).expect("state");
    fake.state().faults.push(support::Fault {
        method: "PUT",
        path: Box::leak(first.attribution.clone().into_boxed_str()),
        times: 1,
        status: 413,
        outcome: "quota-exceeded",
        ..support::Fault::default()
    });
    commit(&repo, 2);
    assert_eq!(repo.run(&["push"]).exit_code, 33);

    let asked = push(&repo, &fake);
    assert!(asked.contains(&first.attribution), "{asked:?}");
    assert!(fake.state().objects.contains_key(&first.attribution));
    commit(&repo, 3);
    assert!(!push(&repo, &fake).contains(&first.attribution));
}

#[test]
fn a_server_made_anew_is_asked_about_everything() {
    let fake = server();
    let repo = Repo::logged_in(&fake);
    let first = commit(&repo, 1);
    push(&repo, &fake);
    let second = commit(&repo, 2);
    push(&repo, &fake);
    {
        let mut state = fake.state();
        state.objects.clear();
        state.refs.clear();
        state.records.clear();
    }
    let third = commit(&repo, 3);
    let asked = push(&repo, &fake);
    for one in [&first, &second, &third] {
        assert!(all_of(&walked(one), &asked));
        assert!(asked.contains(&one.attribution));
        let state = fake.state();
        assert!(state.objects.contains_key(&one.snapshot));
        assert!(state.objects.contains_key(&one.attribution));
    }
}

#[test]
fn memory_never_answers_for_what_the_swap_needs() {
    let fake = server();
    let repo = Repo::logged_in(&fake);
    commit(&repo, 1);
    push(&repo, &fake);
    let second = commit(&repo, 2);
    let key = format!("{}/demo", fake.url);
    let claimed: Vec<String> = walked(&second)
        .into_iter()
        .chain([second.attribution.clone()])
        .collect();
    let mut state = repo.sync_state();
    state["verified"] = json!({key: claimed});
    std::fs::write(repo.path().join(".napl/sync-state.json"), state.to_string()).expect("state");
    let asked = push(&repo, &fake);
    assert!(all_of(&walked(&second), &asked), "{asked:?}");
    assert_eq!(fake.state().refs["branches/main"], second.snapshot);
}

#[test]
fn what_another_hosted_ref_reaches_is_left_out_of_a_new_branch() {
    let fake = server();
    let repo = Repo::logged_in(&fake);
    let first = commit(&repo, 1);
    push(&repo, &fake);
    std::fs::write(repo.path().join(".git/HEAD"), "ref: refs/heads/topic\n").expect("HEAD");
    let second = commit(&repo, 2);
    let asked = push(&repo, &fake);
    assert!(all_of(&walked(&second), &asked));
    assert!(none_of(&walked(&first), &asked), "{asked:?}");
}

fn records_of(landing: &Landing) -> [String; 4] {
    [
        landing.provenance.clone(),
        landing.proposal.clone(),
        landing.mine.clone(),
        landing.theirs.clone(),
    ]
}

#[test]
fn the_records_the_server_confirmed_are_not_asked_about_again() {
    let fake = server();
    let repo = Repo::logged_in(&fake);
    commit(&repo, 0);
    push(&repo, &fake);
    let mut landed: Vec<Landing> = Vec::new();
    let mut carried = Vec::new();
    for number in 1..=3 {
        landed.push(land(
            &repo,
            &format!("p{number}"),
            &format!("Say {number}."),
        ));
        let mark = fake.mark();
        let asked = push(&repo, &fake);
        let (newest, older) = landed.split_last().expect("a landing");
        assert!(asked.contains(&newest.provenance));
        for one in older {
            assert!(none_of(&records_of(one), &asked), "{asked:?}");
            assert!(!asked.contains(&one.commit.prompt));
        }
        let swap = fake
            .since(mark)
            .into_iter()
            .find(|request| request.path.ends_with("branches/main:cas"))
            .expect("a swap");
        let body: Value = serde_json::from_slice(&swap.body).expect("a body");
        carried.push(body["records"].to_string().len());
    }
    println!("records of a swap after 1, 2 and 3 landings with a record: {carried:?} bytes");
}

#[test]
fn with_no_hosted_ref_the_question_goes_in_parts() {
    let fake = server();
    let repo = Repo::logged_in(&fake);
    let prompt = repo.object(ObjectKind::Blob, b"# Many\n");
    let entries: Vec<Value> = (0..10_001)
        .map(|number| {
            json!({"name": format!("f{number:05}.rs"), "kind": "file", "mode": 33188,
                   "hash": support::hex(format!("file {number}").as_bytes())})
        })
        .collect();
    let tree = repo.json(ObjectKind::Tree, &json!({"entries": entries}));
    let index = repo.json(ObjectKind::BlockIndex, &json!({"of": prompt}));
    let state = repo.json(
        ObjectKind::ModuleState,
        &json!({"promptBlob": prompt, "blockIndex": index,
                "targets": {"rust": {"generatedTree": tree}}}),
    );
    let snapshot = repo.json(
        ObjectKind::Snapshot,
        &json!({"parents": [], "seq": 1,
                "root": {"greet": {"moduleState": state, "eventHead": prompt}}}),
    );
    repo.set_head(&snapshot);
    let mark = fake.mark();
    let pushed = repo.run(&["push"]);
    assert_eq!(pushed.body["outcome"], "pushed", "{}", pushed.body);
    let sizes: Vec<usize> = questions(&fake.since(mark)).iter().map(Vec::len).collect();
    assert_eq!(sizes, [10_000, 6]);
}
