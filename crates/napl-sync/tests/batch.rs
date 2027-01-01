mod support;

use std::collections::BTreeSet;

use napl_store::store_hash::ObjectKind;
use napl_sync::app::run;
use napl_sync::objects::MAX_OBJECT_BYTES;
use napl_sync::Filter;
use serde_json::{json, Value};
use support::{
    decision, land, listed, parts_of, pending, proposal_object, Fake, Fault, Landing, Repo,
    Request, BATCH, MARKER,
};

const DEMO: &str = "/v1/p/demo/objects";

fn server(batch: bool) -> Fake {
    let fake = Fake::start();
    fake.state().batch = batch.then_some(BATCH);
    fake
}

fn uploaded(requests: &[Request]) -> BTreeSet<(String, bool)> {
    requests
        .iter()
        .flat_map(|request| match request.method.as_str() {
            "PUT" => {
                let (path, query) = request
                    .path
                    .split_once('?')
                    .unwrap_or((request.path.as_str(), ""));
                let name = path.rsplit('/').next().unwrap_or_default().to_string();
                vec![(name, query == "relayed=true")]
            }
            "POST" if request.path == DEMO => parts_of(&request.body)
                .expect("a batch that can be taken apart")
                .into_iter()
                .map(|part| (part.name, part.relayed))
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

fn puts(requests: &[Request]) -> usize {
    requests.iter().filter(|r| r.method == "PUT").count()
}

fn batches(requests: &[Request]) -> Vec<&Request> {
    requests
        .iter()
        .filter(|r| r.method == "POST" && r.path == DEMO)
        .collect()
}

fn started(fake: &Fake) -> Repo {
    let repo = Repo::logged_in(fake);
    repo.commit("# Greet\nSay hello.\n", "fn a() {}\n");
    assert_eq!(repo.run(&["push"]).body["outcome"], "pushed");
    repo
}

fn amend(repo: &Repo) -> (Landing, String) {
    let landing = land(repo, "p-one", "Say hi.");
    let prompt = repo.object(ObjectKind::Blob, b"# Waiting\n");
    let waiting = pending(repo, "p-two", &landing.commit.snapshot, &prompt);
    (landing, waiting)
}

#[test]
fn an_amendment_goes_in_one_upload_with_what_the_puts_would_send() {
    let mut runs = Vec::new();
    for batch in [false, true] {
        let fake = server(batch);
        let repo = started(&fake);
        let (landing, waiting) = amend(&repo);
        let mark = fake.mark();
        let pushed = repo.run(&["push"]);
        assert_eq!(pushed.body["outcome"], "pushed", "{}", pushed.body);
        let sent = fake.since(mark);
        if batch {
            assert_eq!((puts(&sent), batches(&sent).len()), (0, 1), "{sent:?}");
        } else {
            assert_eq!(
                batches(&sent).len(),
                0,
                "a server without the route is not tried"
            );
            assert!(puts(&sent) > 5);
        }
        let names = uploaded(&sent);
        for (name, relayed) in [
            (&landing.mine, false),
            (&landing.theirs, true),
            (&landing.provenance, false),
            (&landing.proposal, false),
            (&landing.commit.prompt, false),
            (&waiting, false),
        ] {
            assert!(names.contains(&(name.clone(), relayed)), "{name} {relayed}");
        }
        assert!(!names.iter().any(|(name, _)| *name == landing.commit.code));
        let state = fake.state();
        runs.push((
            names,
            state.objects.clone(),
            state.refs.clone(),
            state.records.clone(),
            pushed.body,
        ));
    }
    assert_eq!(runs[0], runs[1]);
}

#[test]
fn a_server_that_says_batch_and_does_not_know_the_route_gets_puts() {
    let fake = server(true);
    fake.state().faults.push(Fault {
        method: "POST",
        path: "/demo/objects",
        times: 99,
        status: 400,
        outcome: "usage",
        ..Fault::default()
    });
    let repo = Repo::logged_in(&fake);
    let commit = repo.commit("# Greet\n", "fn a() {}\n");
    let mark = fake.mark();
    let pushed = repo.run(&["push"]);
    assert_eq!(pushed.body["outcome"], "pushed", "{}", pushed.body);
    let sent = fake.since(mark);
    assert_eq!(batches(&sent).len(), 1);
    assert_eq!(puts(&sent), 7);
    assert_eq!(fake.state().refs["branches/main"], commit.snapshot);
}

#[test]
fn no_upload_holds_more_than_the_server_says() {
    for (objects, bytes) in [(3, BATCH.1), (256, 300)] {
        let fake = server(true);
        fake.state().batch = Some((objects, bytes));
        let repo = started(&fake);
        let (landing, waiting) = amend(&repo);
        let mark = fake.mark();
        let pushed = repo.run(&["push"]);
        assert_eq!(pushed.body["outcome"], "pushed", "{}", pushed.body);
        let sent = fake.since(mark);
        let together = batches(&sent);
        assert!(together.len() > 1, "{objects} {bytes}");
        for one in &together {
            assert!(one.body.len() <= bytes, "{}", one.body.len());
            assert!(parts_of(&one.body).expect("parts").len() <= objects);
        }
        assert_eq!(
            puts(&sent) > 0,
            bytes == 300,
            "what fits no batch goes by PUT"
        );
        let state = fake.state();
        for name in [&landing.provenance, &landing.commit.prompt, &waiting] {
            assert!(state.objects.contains_key(name), "{name}");
        }
    }
}

fn faulted(fake: &Fake, path: String, status: u16, outcome: &'static str, times: usize) {
    fake.state().faults.push(Fault {
        method: "PUT",
        path: Box::leak(path.into_boxed_str()),
        times,
        status,
        outcome,
        seconds: Some(0),
        ..Fault::default()
    });
}

#[test]
fn a_refused_object_means_by_either_form_what_it_meant_by_put() {
    let mut answers = Vec::new();
    for batch in [false, true] {
        let fake = server(batch);
        let repo = started(&fake);
        let (landing, waiting) = amend(&repo);
        let asked = decision(&repo, &"q".repeat(64), "a teammate");
        listed(&repo, "questions/q-0123456789abcdef", &[&asked]);
        faulted(&fake, format!("{asked}?relayed=true"), 403, "forbidden", 99);
        faulted(&fake, waiting.clone(), 403, "forbidden", 99);
        let pushed = repo.run(&["push"]);
        assert_eq!(pushed.exit_code, 0, "{}", pushed.body);
        assert_eq!(pushed.body["records"], false, "{}", pushed.body);
        assert_eq!(pushed.body["proposals"][0]["result"], "decision-only");
        assert_eq!(fake.state().refs["branches/main"], landing.commit.snapshot);

        let next = repo.commit("# Greet\nSay more.\n", "fn c() {}\n");
        faulted(&fake, next.state.clone(), 413, "quota-exceeded", 99);
        let stopped = repo.run(&["push"]);
        assert_eq!(
            (stopped.exit_code, stopped.body["serverOutcome"].as_str()),
            (33, Some("quota-exceeded")),
            "{}",
            stopped.body
        );
        assert_eq!(stopped.body["object"], next.state.as_str());
        assert_eq!(fake.state().refs["branches/main"], landing.commit.snapshot);
        answers.push((pushed.body, stopped.body));
    }
    assert_eq!(answers[0], answers[1]);
}

#[test]
fn a_failed_object_stops_the_uploads_after_its_batch() {
    let fake = server(true);
    fake.state().batch = Some((2, BATCH.1));
    let repo = started(&fake);
    let (landing, _) = amend(&repo);
    faulted(&fake, landing.mine.clone(), 422, "decision-invalid", 99);
    let mark = fake.mark();
    let stopped = repo.run(&["push"]);
    assert_eq!(
        stopped.body["serverOutcome"], "decision-invalid",
        "{}",
        stopped.body
    );
    let sent = fake.since(mark);
    assert!(batches(&sent).len() == 1 || batches(&sent).len() == 2);
    assert!(!uploaded(&sent)
        .iter()
        .any(|(name, _)| *name == landing.commit.snapshot));
    assert!(!sent.iter().any(|request| request.path.ends_with(":cas")));
}

#[test]
fn an_object_that_met_a_busy_server_or_a_stale_token_is_sent_again() {
    for status in [503, 401] {
        let fake = server(true);
        let repo = Repo::logged_in(&fake);
        let commit = repo.commit("# Greet\n", "fn a() {}\n");
        faulted(&fake, commit.state.clone(), status, "unavailable", 1);
        let mark = fake.mark();
        let pushed = repo.run(&["push"]);
        assert_eq!(pushed.body["outcome"], "pushed", "{status} {}", pushed.body);
        assert_eq!(pushed.body["uploaded"], 7, "{}", pushed.body);
        let sent = fake.since(mark);
        let together = batches(&sent);
        assert_eq!(together.len(), 2, "{status}");
        let again = parts_of(&together[1].body).expect("parts");
        assert_eq!(again[0].name, commit.state, "from the first that failed");
        assert!(fake.state().objects.contains_key(&commit.state));
    }
    let fake = server(true);
    let repo = Repo::logged_in(&fake);
    let commit = repo.commit("# Greet\n", "fn a() {}\n");
    faulted(&fake, commit.state, 503, "unavailable", 99);
    let mark = fake.mark();
    let given_up = repo.run(&["push"]);
    assert_eq!(given_up.exit_code, 34, "{}", given_up.body);
    let sent = fake.since(mark);
    assert_eq!(
        batches(&sent).len(),
        5,
        "the object is tried as often as by PUT"
    );
}

#[test]
fn no_batch_holds_more_than_64_objects_whatever_the_server_says() {
    let fake = server(true);
    let repo = Repo::logged_in(&fake);
    for number in 0..30 {
        repo.commit(
            &format!("# Greet {number}\n"),
            &format!("fn f{number}() {{}}\n"),
        );
    }
    let mark = fake.mark();
    let pushed = repo.run(&["push"]);
    assert_eq!(pushed.body["outcome"], "pushed", "{}", pushed.body);
    let sent = fake.since(mark);
    let sizes: Vec<usize> = batches(&sent)
        .iter()
        .map(|one| parts_of(&one.body).expect("parts").len())
        .collect();
    assert_eq!(sizes, [64, 64, 64, 18]);
    assert_eq!(puts(&sent), 0);
}

#[test]
fn a_batch_without_an_answer_ends_the_push_and_the_next_sends_what_is_absent() {
    let fake = server(true);
    let repo = started(&fake);
    let (landing, waiting) = amend(&repo);
    fake.state().batch = Some((2, BATCH.1));
    fake.state().faults.push(Fault {
        method: "PUT",
        path: Box::leak(landing.commit.state.clone().into_boxed_str()),
        times: 1,
        status: 0,
        carried_out: true,
        ..Fault::default()
    });
    let lost = repo.run(&["push"]);
    assert_eq!(
        (lost.exit_code, lost.body["outcome"].as_str()),
        (34, Some("unavailable")),
        "{}",
        lost.body
    );
    let kept: BTreeSet<String> = fake.state().objects.keys().cloned().collect();
    assert!(kept.contains(&landing.mine) && kept.contains(&landing.commit.state));
    let attested = repo.sync_state()["attested"].to_string();
    assert!(attested.contains(&landing.mine), "{attested}");

    let mark = fake.mark();
    let pushed = repo.run(&["push"]);
    assert_eq!(pushed.body["outcome"], "pushed", "{}", pushed.body);
    let again: BTreeSet<String> = uploaded(&fake.since(mark))
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| kept.contains(name))
        .collect();
    assert!(!again.contains(&landing.mine), "{again:?}");
    assert!(!again.contains(&landing.commit.state), "{again:?}");
    assert!(!again.contains(&landing.provenance), "{again:?}");
    let prompt = repo.object(ObjectKind::Blob, b"# Waiting\n");
    for name in &again {
        let header = String::from_utf8_lossy(&fake.state().objects[name]).into_owned();
        assert!(
            header.split(' ').nth(1) == Some("decision") || *name == waiting || *name == prompt,
            "sent twice: {name}"
        );
    }
    assert_eq!(fake.state().refs["branches/main"], landing.commit.snapshot);
}

#[test]
fn a_refusal_of_the_whole_request_is_read_as_the_put_of_the_first_object() {
    let mut answers = Vec::new();
    for batch in [false, true] {
        let fake = server(batch);
        let repo = started(&fake);
        amend(&repo);
        fake.state().frozen = true;
        let stopped = repo.run(&["push"]);
        assert_eq!(
            (stopped.exit_code, stopped.body["serverOutcome"].as_str()),
            (33, Some("frozen")),
            "{}",
            stopped.body
        );
        answers.push(stopped.body);
    }
    assert_eq!(answers[0], answers[1]);
}

fn sends_nothing(repo: &Repo, fake: &Fake, exit: i32, object: Option<&str>) {
    let mark = fake.mark();
    let stopped = repo.run(&["push"]);
    assert_eq!(stopped.exit_code, exit, "{}", stopped.body);
    if let Some(object) = object {
        assert_eq!(stopped.body["object"], object, "{}", stopped.body);
    }
    let sent = fake.since(mark);
    assert_eq!(uploaded(&sent), BTreeSet::new());
    assert!(!sent.iter().any(|request| request.path.ends_with(":cas")));
}

fn huge(start: &str) -> String {
    format!("{start}{}", "x".repeat(MAX_OBJECT_BYTES))
}

#[test]
fn a_push_the_size_limit_stops_has_sent_nothing() {
    for batch in [false, true] {
        let fake = server(batch);
        let repo = started(&fake);
        land(&repo, "p-one", "Say hi.");
        let large = repo.commit(&huge("# Greet\n"), "fn c() {}\n");
        sends_nothing(&repo, &fake, 23, Some(&large.prompt));

        let fake = server(batch);
        let repo = started(&fake);
        let object = proposal_object(&repo, "p-big", &repo.head().expect("head"), "none");
        let big = repo.json(
            ObjectKind::Decision,
            &json!({"v": 1, "subject": {"kind": "proposal", "id": object}, "outcome": "rejected",
                    "principal": "me", "surface": "tty", "at": "2026-01-01T00:00:00Z",
                    "reason": huge("")}),
        );
        let small = decision(&repo, &object, "me");
        repo.decided_here(&big);
        repo.decided_here(&small);
        listed(&repo, "proposals/p-big", &[&object, &big, &small]);
        sends_nothing(&repo, &fake, 23, Some(&big));

        let fake = server(batch);
        let repo = started(&fake);
        let landing = land(&repo, "p-one", "Say hi.");
        let record = repo.json(
            ObjectKind::Provenance,
            &json!({"v": 1, "transition": landing.commit.state, "proposals": [], "decisions": [],
                    "promptRefs": [{"excerpt": huge("")}]}),
        );
        listed(
            &repo,
            &format!("provenance/{}", landing.commit.state),
            &[&record],
        );
        sends_nothing(&repo, &fake, 23, Some(&record));

        let fake = server(batch);
        let repo = started(&fake);
        let landing = land(&repo, "p-one", "Say hi.");
        let prompt = repo.object(ObjectKind::Blob, huge("# Waiting\n").as_bytes());
        pending(&repo, "p-two", &landing.commit.snapshot, &prompt);
        sends_nothing(&repo, &fake, 23, Some(&prompt));
    }
}

fn pushed_with(repo: &Repo, filter: &Filter) -> Value {
    run(&["push".to_string()], &repo.env(), Some(filter)).body
}

#[test]
fn a_push_the_filter_stops_has_sent_nothing_decisions_included() {
    for batch in [false, true] {
        let fake = server(batch);
        let repo = Repo::logged_in(&fake);
        let first = repo.commit("# Greet\n", "fn a() {}\n");
        let body = format!("{MARKER} was agreed to later");
        let record = repo.object(ObjectKind::Blob, body.as_bytes());
        let state = repo.json(
            ObjectKind::ModuleState,
            &json!({
                "promptBlob": first.prompt,
                "blockIndex": repo.json(ObjectKind::BlockIndex, &json!({"of": first.prompt})),
                "targets": {"rust": {
                    "generatedTree": repo.json(ObjectKind::Tree, &json!({"entries": []})),
                    "attribution": record,
                }},
            }),
        );
        let event = repo.json(
            ObjectKind::Event,
            &json!({"parents": [], "module": "greet", "ordinal": 2, "timestamp": "2026-12-26T00:00:00Z",
                    "engine": "", "stateAfter": state, "payload": {"kind": "audit", "fields": {"noop": true}}}),
        );
        let snapshot = repo.json(
            ObjectKind::Snapshot,
            &json!({"parents": [first.snapshot], "seq": 2,
                    "root": {"greet": {"moduleState": state, "eventHead": event}}}),
        );
        repo.set_head(&snapshot);
        let lenient: Box<Filter> = Box::new(|_| Vec::new());
        assert_eq!(pushed_with(&repo, &lenient)["outcome"], "pushed");
        fake.state().objects.remove(&record);
        std::fs::remove_file(repo.path().join(".napl/sync-state.json")).expect("state");
        let object = proposal_object(&repo, "p-said", &snapshot, &first.prompt);
        let mine = decision(&repo, &object, "me");
        repo.decided_here(&mine);
        listed(&repo, "proposals/p-said", &[&object, &mine]);
        repo.commit("# Greet\nSay more.\n", "fn b() {}\n");
        sends_nothing(&repo, &fake, 32, None);
        assert!(!fake.state().objects.contains_key(&mine));

        let fake = server(batch);
        let repo = started(&fake);
        let landing = land(&repo, "p-one", "Say hi.");
        let prompt = repo.object(ObjectKind::Blob, format!("# {MARKER}\n").as_bytes());
        pending(&repo, "p-two", &landing.commit.snapshot, &prompt);
        sends_nothing(&repo, &fake, 32, None);
    }
}
