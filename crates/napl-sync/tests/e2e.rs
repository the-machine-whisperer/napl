mod support;

use std::io::{BufRead as _, BufReader, Read as _};
use std::process::{Command, Stdio};

use napl_store::store_hash::ObjectKind;
use napl_store::store_io::{acquire_lock, release_lock, PUBLISH_LOCK};
use napl_sync::contract::CONTRACT;
use serde_json::{json, Value};
use support::{writes, Fake, Repo, MARKER};

fn binary(repo: &Repo, args: &[&str]) -> (i32, Value, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl-sync"))
        .args(args)
        .current_dir(repo.path())
        .env("XDG_CONFIG_HOME", &repo.config)
        .env("NAPL_SYNC_CREDENTIALS", "file")
        .env_remove("NAPL_SYNC_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    let mut lines = BufReader::new(child.stderr.take().expect("stderr"));
    let mut said = String::new();
    lines.read_line(&mut said).expect("read stderr");
    lines.read_to_string(&mut said).expect("read rest");
    let output = child.wait_with_output().expect("wait");
    let text = if output.stdout.is_empty() {
        said.as_bytes().to_vec()
    } else {
        output.stdout
    };
    let body = serde_json::from_slice(&text).unwrap_or(Value::Null);
    (output.status.code().expect("code"), body, said)
}

#[test]
fn login_whoami_link_and_logout_through_the_binary_keep_the_token_private() {
    let fake = Fake::start();
    let repo = Repo::new();
    repo.commit("# Greet\n", "fn greet() {}\n");

    let (code, body, said) = binary(&repo, &["login", "--server", &fake.url]);
    assert_eq!(
        (code, body["outcome"].as_str()),
        (0, Some("logged-in")),
        "{body}"
    );
    assert!(said.contains("BCDF-GHJK"), "{said}");
    let credentials = repo.config.join("napl/credentials.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&credentials)
            .expect("credentials")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let (code, body, _) = binary(&repo, &["whoami", "--server", &fake.url]);
    assert_eq!(
        (code, body["principal"].as_str()),
        (0, Some("p-1")),
        "{body}"
    );

    let (code, body, _) = binary(&repo, &["link", "--project", "demo"]);
    assert_eq!(
        (code, body["outcome"].as_str()),
        (0, Some("linked")),
        "{body}"
    );
    let remote: Value =
        serde_json::from_slice(&std::fs::read(repo.path().join(".napl/remote.json")).unwrap())
            .unwrap();
    assert_eq!(
        remote,
        json!({"v": 1, "server": fake.url, "project": "demo"})
    );
    let ignored = std::fs::read_to_string(repo.path().join(".napl/.gitignore")).unwrap();
    assert!(ignored.lines().any(|line| line == "sync-state.json"));

    let redact = repo.path().join(".napl/redact.json");
    std::fs::write(&redact, "{").unwrap();
    let mark = fake.mark();
    for args in [&["push"][..], &["push", "--dry-run"]] {
        let (code, body, _) = binary(&repo, args);
        assert_eq!(
            (code, body["outcome"].as_str()),
            (32, Some("secret-detected")),
            "{body}"
        );
    }
    assert!(
        fake.since(mark)
            .iter()
            .all(|request| request.body.is_empty()),
        "a push the filter blocks sends a body: {:?}",
        fake.since(mark)
    );
    std::fs::remove_file(&redact).unwrap();

    let (code, body, _) = binary(&repo, &["pull"]);
    assert_eq!(
        (code, body["relation"].as_str()),
        (0, Some("ahead")),
        "{body}"
    );

    let (code, body, _) = binary(
        &repo,
        &[
            "service",
            "print",
            "--format",
            "systemd",
            "--interval",
            "30",
        ],
    );
    assert_eq!(code, 0, "{body}");
    assert!(
        body["content"]
            .as_str()
            .unwrap()
            .contains(" run --interval 30\n"),
        "{body}"
    );

    let (code, body, _) = binary(&repo, &["logout"]);
    assert_eq!((code, body["revoked"].as_bool()), (0, Some(true)), "{body}");
    let left: Value = serde_json::from_slice(&std::fs::read(&credentials).unwrap()).unwrap();
    assert_eq!(left["servers"], json!({}));
    let (code, body, _) = binary(&repo, &["pull"]);
    assert_eq!(
        (code, body["outcome"].as_str()),
        (30, Some("unauthenticated")),
        "{body}"
    );

    let (code, body, _) = binary(&repo, &["frobnicate"]);
    assert_eq!(
        (code, body["outcome"].as_str()),
        (2, Some("usage")),
        "{body}"
    );
}

#[test]
fn a_first_push_uploads_the_spec_closure_and_only_promises_code() {
    let fake = Fake::start();
    let repo = Repo::logged_in(&fake);
    let commit = repo.commit("# Greet\nSay hello.\n", "fn greet() {}\n");

    let mark = fake.mark();
    let dry = repo.run(&["push", "--dry-run"]);
    assert_eq!(dry.body["outcome"], "dry-run", "{}", dry.body);
    assert_eq!(dry.body["to"], commit.snapshot.as_str());
    assert!(
        writes(&fake.since(mark)).is_empty(),
        "a dry run writes nothing"
    );

    let pushed = repo.run(&["push"]);
    assert_eq!(
        (pushed.exit_code, pushed.body["outcome"].as_str()),
        (0, Some("pushed")),
        "{}",
        pushed.body
    );
    let state = fake.state();
    assert_eq!(state.refs["branches/main"], commit.snapshot);
    assert!(state.objects.contains_key(&commit.prompt));
    assert!(state.objects.contains_key(&commit.attribution));
    assert!(state.objects.contains_key(&commit.state));
    assert!(
        !state.objects.contains_key(&commit.code),
        "code never leaves the machine"
    );
    let cas = state
        .log
        .iter()
        .find(|request| request.path.ends_with("branches/main:cas"))
        .expect("a compare-and-swap");
    let request: Value = serde_json::from_slice(&cas.body).unwrap();
    assert_eq!(request["promised"], json!([commit.code]));
    assert_eq!(request["expected"], Value::Null);
    drop(state);
    assert!(
        !fake.sent_bytes("fn greet() {}"),
        "code bytes are in no request body"
    );
    let recorded = repo.sync_state();
    assert_eq!(recorded["relation"], "same");
    assert_eq!(recorded["local"], commit.snapshot.as_str());
    assert_eq!(recorded["branch"], "main");

    let mark = fake.mark();
    let again = repo.run(&["push"]);
    assert_eq!(
        (again.exit_code, again.body["outcome"].as_str()),
        (0, Some("up-to-date")),
        "{}",
        again.body
    );
    assert!(
        writes(&fake.since(mark)).is_empty(),
        "a no-op push sends no body"
    );

    let next = repo.commit("# Greet\nSay hi.\n", "fn greet() { println!() }\n");
    let third = repo.run(&["push"]);
    assert_eq!(third.body["outcome"], "pushed", "{}", third.body);
    assert_eq!(third.body["from"], commit.snapshot.as_str());
    assert_eq!(fake.state().refs["branches/main"], next.snapshot);
}

#[test]
fn a_checkout_behind_the_hosted_branch_pulls_without_moving_head() {
    let fake = Fake::start();
    let first = Repo::logged_in(&fake);
    let base = first.commit("# Greet\n", "fn a() {}\n");
    assert_eq!(first.run(&["push"]).exit_code, 0);
    let second = Repo::clone_of(&first);
    std::fs::write(second.path().join("lib.rs"), "working tree\n").unwrap();
    let ahead = first.commit("# Greet\nMore.\n", "fn b() {}\n");
    assert_eq!(first.run(&["push"]).exit_code, 0);

    let mark = fake.mark();
    let refused = second.run(&["push"]);
    assert_eq!(
        (refused.exit_code, refused.body["outcome"].as_str()),
        (12, Some("behind")),
        "{}",
        refused.body
    );
    assert!(
        writes(&fake.since(mark)).is_empty(),
        "a behind push uploads nothing"
    );
    assert_eq!(second.sync_state()["relation"], "behind");
    assert_eq!(second.sync_state()["remote"], ahead.snapshot.as_str());

    let pulled = second.run(&["pull"]);
    assert_eq!(
        (pulled.exit_code, pulled.body["relation"].as_str()),
        (0, Some("behind")),
        "{}",
        pulled.body
    );
    assert_eq!(
        second.head().as_deref(),
        Some(base.snapshot.as_str()),
        "pull does not move HEAD"
    );
    assert_eq!(
        std::fs::read_to_string(second.path().join("lib.rs")).unwrap(),
        "working tree\n"
    );
    let stored = napl_store::store_io::read_object(&second.store(), &ahead.prompt).unwrap();
    assert!(
        stored.is_some(),
        "the pulled prompt blob is in the local store"
    );
    let code = napl_store::store_io::read_object(&second.store(), &ahead.code).unwrap();
    assert!(code.is_none(), "hosted holds no code to pull");
}

#[test]
fn a_cas_that_loses_the_race_is_a_409_reported_as_diverged_and_never_retried() {
    let fake = Fake::start();
    let repo = Repo::logged_in(&fake);
    repo.commit("# Greet\n", "fn a() {}\n");
    assert_eq!(repo.run(&["push"]).exit_code, 0);
    let other = Repo::clone_of(&repo);
    let theirs = other.commit("# Greet\nTheirs.\n", "fn theirs() {}\n");
    assert_eq!(other.run(&["push"]).exit_code, 0);
    let base = fake.state().refs["branches/main"].clone();
    let ancestor = repo.head().unwrap();
    fake.state()
        .refs
        .insert("branches/main".to_string(), ancestor.clone());
    fake.state().race = Some(("branches/main".to_string(), base));
    let mine = repo.commit("# Greet\nMine.\n", "fn mine() {}\n");

    let mark = fake.mark();
    let lost = repo.run(&["push"]);
    assert_eq!(
        (lost.exit_code, lost.body["outcome"].as_str()),
        (12, Some("diverged")),
        "{}",
        lost.body
    );
    assert_eq!(lost.body["remote"], theirs.snapshot.as_str());
    let swaps = fake
        .since(mark)
        .iter()
        .filter(|request| request.path.ends_with(":cas"))
        .count();
    assert_eq!(swaps, 1, "a branch 409 is never retried");
    assert_eq!(repo.sync_state()["relation"], "diverged");
    assert_eq!(repo.head(), Some(mine.snapshot), "HEAD is untouched");
    assert_eq!(fake.state().refs["branches/main"], theirs.snapshot);
    let pulled = repo.run(&["pull"]);
    assert_eq!(pulled.body["relation"], "diverged", "{}", pulled.body);
}

#[test]
fn a_filter_hit_names_the_object_and_rule_and_sends_nothing() {
    let fake = Fake::start();
    let repo = Repo::logged_in(&fake);
    let commit = repo.commit(&format!("# Greet\ntoken {MARKER}\n"), "fn a() {}\n");

    let mark = fake.mark();
    let blocked = repo.run(&["push"]);
    assert_eq!(
        (blocked.exit_code, blocked.body["outcome"].as_str()),
        (32, Some("secret-detected")),
        "{}",
        blocked.body
    );
    let finding = &blocked.body["findings"][0];
    assert_eq!(finding["object"], commit.prompt.as_str());
    assert_eq!(finding["rules"], json!(["test-rule"]));
    assert_eq!(finding["module"], "greet");
    assert!(writes(&fake.since(mark)).is_empty());
    assert!(fake.state().objects.is_empty());
    assert!(!fake.sent_bytes(MARKER));
}

fn proposal(repo: &Repo, id: &str, base: &str, note: &str, approval: Option<&str>) -> String {
    let prompt = repo.object(ObjectKind::Blob, b"# Greet\n");
    let object = repo.json(
        ObjectKind::Proposal,
        &json!({"v": 1, "id": id, "base": base, "basePrompt": prompt, "resultPrompt": prompt,
                "module": "greet", "modulePath": "greet.napl", "ops": [], "rationale": note, "promptRefs": []}),
    );
    let mut names = vec![object.clone()];
    if let Some(outcome) = approval {
        names.push(repo.json(
            ObjectKind::Decision,
            &json!({"v": 1, "subject": {"kind": "proposal", "id": object}, "outcome": outcome,
                    "principal": "local-uid-1", "surface": "tty", "at": "2026-01-01T00:00:00Z"}),
        ));
    }
    let refs = repo.store().join("proposals");
    std::fs::create_dir_all(&refs).unwrap();
    let lines: String = names.iter().map(|name| format!("{name}\n")).collect();
    std::fs::write(refs.join(id), lines).unwrap();
    object
}

fn land(repo: &Repo, id: &str, proposal: &str, transition: &str) {
    let provenance = repo.json(
        ObjectKind::Provenance,
        &json!({"v": 1, "transition": transition, "proposals": [proposal], "decisions": []}),
    );
    let records = repo.store().join("provenance");
    std::fs::create_dir_all(&records).unwrap();
    std::fs::write(records.join(transition), format!("{provenance}\n")).unwrap();
    std::fs::remove_file(repo.store().join("proposals").join(id)).unwrap();
}

#[test]
fn an_approved_proposal_gets_its_ref_and_loses_it_once_landed() {
    let fake = Fake::start();
    let repo = Repo::logged_in(&fake);
    let first = repo.commit("# Greet\n", "fn a() {}\n");
    let approved = proposal(
        &repo,
        "p-approved",
        &first.snapshot,
        "approved note",
        Some("approved"),
    );
    repo.commit("# Greet\nMore.\n", "fn b() {}\n");
    proposal(
        &repo,
        "p-shared",
        &first.snapshot,
        "unapproved shared note",
        None,
    );
    proposal(
        &repo,
        "p-rejected",
        &first.snapshot,
        "rejected shared note",
        Some("rejected"),
    );

    let pushed = repo.run(&["push"]);
    assert_eq!(pushed.exit_code, 0, "{}", pushed.body);
    assert_eq!(fake.state().refs["proposals/p-approved"], approved);
    assert!(
        fake.state().objects.contains_key(&first.snapshot),
        "the base snapshot goes with the proposal even when the branch moved past it"
    );
    assert!(!fake.state().refs.contains_key("proposals/p-shared"));
    assert!(!fake.sent_bytes("unapproved shared note"));
    assert!(!fake.sent_bytes("rejected shared note"));

    let mark = fake.mark();
    assert_eq!(repo.run(&["push"]).body["outcome"], "up-to-date");
    assert!(writes(&fake.since(mark)).is_empty());

    land(&repo, "p-approved", &approved, &"a".repeat(64));
    let done = repo.run(&["push"]);
    assert_eq!(
        done.body["proposals"][0]["result"], "removed",
        "{}",
        done.body
    );
    assert!(!fake.state().refs.contains_key("proposals/p-approved"));
}

#[test]
fn a_dead_access_token_is_refreshed_once_and_an_unreachable_server_changes_nothing() {
    let fake = Fake::start();
    let repo = Repo::logged_in(&fake);
    repo.commit("# Greet\n", "fn a() {}\n");
    fake.state().access = "rotated".to_string();
    let pushed = repo.run(&["push"]);
    assert_eq!(pushed.exit_code, 0, "{}", pushed.body);

    let credentials = repo.config.join("napl/credentials.json");
    let kept = std::fs::read_to_string(&credentials).unwrap();
    assert!(kept.contains("access-2"), "{kept}");
    let state = std::fs::read(repo.path().join(".napl/sync-state.json")).unwrap();
    repo.commit("# Greet\nOffline.\n", "fn b() {}\n");
    std::fs::write(
        repo.path().join(".napl/remote.json"),
        json!({"v": 1, "server": "http://127.0.0.1:1", "project": "demo"}).to_string(),
    )
    .unwrap();
    std::fs::write(&credentials, kept.replace(&fake.url, "http://127.0.0.1:1")).unwrap();
    for args in [&["push"][..], &["pull"]] {
        let offline = repo.run(args);
        assert_eq!(
            (offline.exit_code, offline.body["outcome"].as_str()),
            (34, Some("unavailable")),
            "{}",
            offline.body
        );
    }
    assert_eq!(
        std::fs::read(repo.path().join(".napl/sync-state.json")).unwrap(),
        state
    );
}

fn compiled(repo: &Repo, contract: u32) -> (String, String) {
    let blob = |text: &str| repo.object(ObjectKind::Blob, text.as_bytes());
    let code = blob("fn compiled() {}\n");
    let prompt = blob("# Compiled\n");
    let tree = repo.json(
        ObjectKind::Tree,
        &json!({"entries": [{"name": "lib.rs", "kind": "file", "hash": code, "mode": 33188}]}),
    );
    let surface = repo.json(
        ObjectKind::Surface,
        &json!({"items": ["compiled signature"]}),
    );
    let receipt = repo.json(ObjectKind::Receipt, &json!({"reported": {}}));
    let state = repo.json(
        ObjectKind::ModuleState,
        &json!({"contractVersion": contract, "module": "m", "target": "rust", "outputTree": tree,
                "surfaceHash": surface, "prompt": prompt, "inputKey": null, "sliceHash": null}),
    );
    let transition = repo.json(
        ObjectKind::Transition,
        &json!({"contractVersion": contract, "newState": state, "receipt": receipt, "surface": surface}),
    );
    let first_event = repo.json(
        ObjectKind::Event,
        &json!({"content": transition, "parents": []}),
    );
    let second_event = repo.json(
        ObjectKind::Event,
        &json!({"content": transition, "parents": [first_event]}),
    );
    let states = json!([{"module": "m", "state": state, "target": "rust"}]);
    let snapshot = |event: &str| {
        repo.json(
            ObjectKind::Snapshot,
            &json!({"contractVersion": contract, "event": event, "states": states}),
        )
    };
    let (first, second) = (snapshot(&first_event), snapshot(&second_event));
    repo.set_head(&second);
    (first, second)
}

#[test]
fn a_compiled_store_walks_its_history_and_keeps_code_surfaces_and_receipts_local() {
    let fake = Fake::start();
    let repo = Repo::logged_in(&fake);
    let (first, _) = compiled(&repo, CONTRACT);

    let dry = repo.run(&["push", "--dry-run"]);
    assert_eq!(dry.body["outcome"], "dry-run", "{}", dry.body);
    assert_eq!(dry.body["objects"], 7, "{}", dry.body);
    assert_eq!(dry.body["promised"], 3, "{}", dry.body);
    let pushed = repo.run(&["push"]);
    assert_eq!(pushed.body["outcome"], "pushed", "{}", pushed.body);
    assert!(!fake.sent_bytes("compiled signature"));

    fake.state()
        .refs
        .insert("branches/main".to_string(), first.clone());
    let ahead = repo.run(&["push", "--dry-run"]);
    assert_eq!(ahead.body["outcome"], "dry-run", "{}", ahead.body);
    assert_eq!(ahead.body["from"], first.as_str());
}

#[test]
fn a_store_of_an_older_contract_stops_with_the_migrate_hint_before_any_request() {
    let fake = Fake::start();
    let repo = Repo::logged_in(&fake);
    compiled(&repo, CONTRACT - 1);
    let mark = fake.mark();
    for args in [&["push"][..], &["pull"], &["run", "--interval", "1"]] {
        let stopped = repo.run(args);
        assert_eq!(
            (stopped.exit_code, stopped.body["outcome"].as_str()),
            (24, Some("unsupported-version")),
            "{}",
            stopped.body
        );
        assert_eq!(stopped.body["hint"], "napl migrate");
    }
    assert!(fake.since(mark).is_empty());
}

#[test]
fn a_landing_goes_with_its_proposal_and_only_a_decision_made_here_is_attested() {
    let fake = Fake::start();
    let repo = Repo::logged_in(&fake);
    let (_, head) = compiled(&repo, CONTRACT);
    let transition = transition_of(&repo, &head);
    let prompt = repo.object(ObjectKind::Blob, b"# Compiled\n");
    let proposal = repo.json(
        ObjectKind::Proposal,
        &json!({"v": 1, "id": "p", "base": null, "basePrompt": prompt, "resultPrompt": prompt, "module": "m"}),
    );
    let decided = |principal: &str| {
        repo.json(
            ObjectKind::Decision,
            &json!({"v": 1, "subject": {"kind": "proposal", "id": proposal}, "outcome": "approved",
                    "principal": principal, "surface": "tty", "at": "2026-01-01T00:00:00Z"}),
        )
    };
    let (mine, theirs) = (decided("me"), decided("them"));
    repo.decided_here(&mine);
    let provenance = repo.json(
        ObjectKind::Provenance,
        &json!({"v": 1, "transition": transition, "proposals": [proposal], "decisions": [mine, theirs]}),
    );
    let records = repo.store().join("provenance");
    std::fs::create_dir_all(&records).unwrap();
    std::fs::write(records.join(&transition), format!("{provenance}\n")).unwrap();

    for branch in ["topic", "main"] {
        std::fs::write(
            repo.path().join(".git/HEAD"),
            format!("ref: refs/heads/{branch}\n"),
        )
        .unwrap();
        let pushed = repo.run(&["push"]);
        assert_eq!(pushed.body["outcome"], "pushed", "{}", pushed.body);
        assert_eq!(pushed.body["landings"], 1);
    }
    let state = fake.state();
    for name in [&proposal, &provenance, &mine, &theirs] {
        assert!(state.objects.contains_key(name));
    }
    let puts = |name: &str| {
        state
            .log
            .iter()
            .filter(|request| request.method == "PUT" && request.path.contains(name))
            .map(|request| request.path.ends_with("?relayed=true"))
            .collect::<Vec<bool>>()
    };
    assert_eq!((puts(&mine), puts(&theirs)), (vec![false], vec![true]));
    let cas = state
        .log
        .iter()
        .find(|request| request.path.ends_with("branches/main:cas"))
        .expect("a compare-and-swap");
    let request: Value = serde_json::from_slice(&cas.body).unwrap();
    assert_eq!(request["decisions"].as_array().unwrap().len(), 2);
}

fn transition_of(repo: &Repo, snapshot: &str) -> String {
    let read = |name: &str| -> Value {
        let bytes = napl_store::store_io::read_object(&repo.store(), name)
            .unwrap()
            .unwrap();
        let start = bytes.iter().position(|byte| *byte == b'\n').unwrap() + 1;
        serde_json::from_slice(&bytes[start..]).unwrap()
    };
    let event = read(snapshot)["event"].as_str().unwrap().to_string();
    read(&event)["content"].as_str().unwrap().to_string()
}

#[test]
fn a_pull_waits_for_the_publication_lock_before_it_writes_what_it_fetched() {
    let fake = Fake::start();
    let first = Repo::logged_in(&fake);
    first.commit("# Greet\n", "fn a() {}\n");
    assert_eq!(first.run(&["push"]).exit_code, 0);
    let second = Repo::clone_of(&first);
    let ahead = first.commit("# Greet\nMore.\n", "fn b() {}\n");
    assert_eq!(first.run(&["push"]).exit_code, 0);

    let held = acquire_lock(&second.store(), PUBLISH_LOCK, "", &|_| true).unwrap();
    let mut pull = Command::new(env!("CARGO_BIN_EXE_napl-sync"))
        .arg("pull")
        .current_dir(second.path())
        .env("XDG_CONFIG_HOME", &second.config)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert!(pull.try_wait().expect("poll").is_none(), "the pull waits");
    let early = napl_store::store_io::read_object(&second.store(), &ahead.prompt).unwrap();
    assert!(early.is_none(), "nothing is written while it waits");

    release_lock(held).unwrap();
    assert!(pull.wait().expect("wait").success());
    let stored = napl_store::store_io::read_object(&second.store(), &ahead.prompt).unwrap();
    assert!(stored.is_some());
    assert_eq!(second.sync_state()["remote"], ahead.snapshot.as_str());
}
