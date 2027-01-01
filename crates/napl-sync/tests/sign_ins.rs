#![cfg(unix)]

mod support;

use serde_json::{json, Value};
use support::{command, napl_sync, ran, until, Fake, Loop, Ran, Repo};

type Invited = (&'static str, Vec<&'static str>);

fn invite(fake: &Fake, invited: &[Invited]) {
    fake.state().invited.extend(invited.iter().cloned());
}

fn log_in(repo: &Repo, fake: &Fake) -> Ran {
    let login = napl_sync(repo, &["login", "--server", &fake.url], &[]);
    assert_eq!(login.code, 0, "{}{}", login.out, login.err);
    login
}

fn linked_to(repo: &Repo, fake: &Fake, project: &str) {
    let link = napl_sync(
        repo,
        &["link", "--project", project, "--server", &fake.url],
        &[],
    );
    assert_eq!(link.code, 0, "{}{}", link.out, link.err);
}

fn workspace(fake: &Fake, config: &Repo, project: &str) -> Repo {
    let mut repo = Repo::new();
    repo.config = config.config.clone();
    linked_to(&repo, fake, project);
    repo.commit(&format!("# {project}\n"), "fn greet() {}\n");
    repo
}

struct World {
    fake: Fake,
    home: Repo,
    alpha: Repo,
    beta: Repo,
}

fn world(order: [&'static str; 2]) -> World {
    let fake = Fake::start();
    let home = Repo::new();
    invite(&fake, &[("bob", vec![order[0]]), ("bob", vec![order[1]])]);
    log_in(&home, &fake);
    log_in(&home, &fake);
    let alpha = workspace(&fake, &home, "alpha");
    let beta = workspace(&fake, &home, "beta");
    World {
        fake,
        home,
        alpha,
        beta,
    }
}

fn outcome(ran: &Ran) -> (i32, &str) {
    (ran.code, ran.body["outcome"].as_str().unwrap_or_default())
}

fn entries(repo: &Repo, fake: &Fake) -> Vec<Value> {
    let bytes = std::fs::read(repo.config.join("napl/credentials.json")).expect("credentials");
    let file: Value = serde_json::from_slice(&bytes).expect("json");
    file["servers"][fake.url.as_str()]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn assert_no_token(fake: &Fake, runs: &[&Ran]) {
    let chains = fake.state().chains.clone();
    for ran in runs {
        for chain in &chains {
            assert!(!ran.shows(&chain.access), "{}{}", ran.out, ran.err);
            assert!(!ran.shows(&chain.refresh), "{}{}", ran.out, ran.err);
        }
    }
}

fn hosted(fake: &Fake, project: &str) -> Option<String> {
    fake.state()
        .hosted
        .get(project)
        .and_then(|held| held.refs.get("branches/main").cloned())
}

fn bearers(fake: &Fake, mark: usize, project: &str) -> Vec<String> {
    let prefix = format!("/v1/p/{project}/");
    fake.since(mark)
        .iter()
        .filter(|request| request.path.starts_with(&prefix))
        .flat_map(|request| request.head.clone())
        .filter(|line| line.to_ascii_lowercase().starts_with("authorization:"))
        .collect()
}

fn refreshes(fake: &Fake, mark: usize) -> usize {
    fake.since(mark)
        .iter()
        .filter(|request| request.path == "/v1/auth/refresh")
        .count()
}

fn chain_of(fake: &Fake, project: &str) -> usize {
    fake.state()
        .chains
        .iter()
        .position(|chain| chain.projects.iter().any(|one| one == project))
        .expect("a chain")
}

#[test]
fn two_orgs_of_one_server_are_both_served_in_either_order_of_login() {
    for order in [["alpha", "beta"], ["beta", "alpha"]] {
        let world = world(order);
        let mut runs = Vec::new();
        for (repo, project) in [(&world.alpha, "alpha"), (&world.beta, "beta")] {
            let mark = world.fake.mark();
            let pushed = napl_sync(repo, &["push"], &[]);
            assert_eq!(outcome(&pushed), (0, "pushed"), "{order:?} {}", pushed.body);
            assert_eq!(hosted(&world.fake, project), repo.head(), "{order:?}");
            let at = chain_of(&world.fake, project);
            let access = world.fake.state().chains[at].access.clone();
            let used = bearers(&world.fake, mark, project);
            assert!(!used.is_empty() && used.iter().all(|line| line.ends_with(&access)));
            let pulled = napl_sync(repo, &["pull"], &[]);
            assert_eq!(outcome(&pulled), (0, "up-to-date"), "{}", pulled.body);
            runs.push(pushed);
            runs.push(pulled);
        }
        assert_eq!(entries(&world.home, &world.fake).len(), 2, "{order:?}");
        assert_no_token(&world.fake, &runs.iter().collect::<Vec<&Ran>>());
    }
}

fn at_once(repos: &[&Repo]) -> Vec<Ran> {
    let started: Vec<_> = repos
        .iter()
        .map(|repo| {
            let push = command(repo, &["push"], &[]);
            std::thread::spawn(move || ran(push))
        })
        .collect();
    started
        .into_iter()
        .map(|one| one.join().expect("a push"))
        .collect()
}

#[test]
fn a_refresh_of_one_sign_in_never_touches_another_also_with_processes_at_once() {
    let world = world(["alpha", "beta"]);
    let mut second = Repo::clone_of(&world.alpha);
    second.config = world.home.config.clone();
    let other = entries(&world.home, &world.fake)[1].clone();
    world.fake.state().chains[0].access = "gone".to_string();
    let mark = world.fake.mark();
    for ran in at_once(&[&world.alpha, &second, &world.beta]) {
        assert_eq!(ran.code, 0, "{}{}", ran.out, ran.err);
    }
    assert_eq!(refreshes(&world.fake, mark), 1);
    assert_eq!(entries(&world.home, &world.fake)[1], other);

    for chain in &mut world.fake.state().chains {
        chain.access = "gone".to_string();
    }
    let mark = world.fake.mark();
    for ran in at_once(&[&world.alpha, &world.beta, &second, &world.beta]) {
        assert_eq!(ran.code, 0, "{}{}", ran.out, ran.err);
    }
    assert_eq!(refreshes(&world.fake, mark), 2);
    let chains = world.fake.state().chains.clone();
    for (entry, chain) in entries(&world.home, &world.fake).iter().zip(chains) {
        assert_eq!(entry["refreshToken"], chain.refresh.as_str());
        assert!(!chain.ended);
    }
}

#[test]
fn logout_removes_every_sign_in_of_the_server_and_says_how_many() {
    let world = world(["alpha", "beta"]);
    let out = napl_sync(&world.alpha, &["logout"], &[]);
    assert_eq!(outcome(&out), (0, "logged-out"), "{}", out.body);
    assert_eq!(out.body["removed"], true, "{}", out.body);
    assert_eq!(out.body["revoked"], true, "{}", out.body);
    assert_eq!(out.body["signIns"], 2, "{}", out.body);
    assert!(world.fake.state().chains.iter().all(|chain| chain.ended));
    assert!(entries(&world.home, &world.fake).is_empty());
    for repo in [&world.alpha, &world.beta] {
        let push = napl_sync(repo, &["push"], &[]);
        assert_eq!(outcome(&push), (30, "unauthenticated"), "{}", push.body);
    }
}

#[test]
fn whoami_shows_every_sign_in_and_answers_one_as_before() {
    let fake = Fake::start();
    let repo = Repo::new();
    invite(&fake, &[("bob", vec!["alpha"]), ("ann", vec!["beta"])]);
    log_in(&repo, &fake);
    let one = napl_sync(&repo, &["whoami", "--server", &fake.url], &[]);
    assert_eq!(
        one.body,
        json!({"v": 1, "outcome": "success", "server": fake.url, "principal": "bob",
            "projects": [{"project": "alpha", "role": "owner"}]}),
    );
    log_in(&repo, &fake);
    let two = napl_sync(&repo, &["whoami", "--server", &fake.url], &[]);
    assert_eq!(
        two.body,
        json!({"v": 1, "outcome": "success", "server": fake.url, "signIns": [
            {"principal": "bob", "projects": [{"project": "alpha", "role": "owner"}]},
            {"principal": "ann", "projects": [{"project": "beta", "role": "owner"}]},
        ]}),
    );
    assert_no_token(&fake, &[&one, &two]);
}

fn held_after(invited: &[Invited], end_first: bool) -> Vec<(String, Vec<String>)> {
    let fake = Fake::start();
    let repo = Repo::new();
    invite(&fake, invited);
    log_in(&repo, &fake);
    if end_first {
        fake.state().chains[0].ended = true;
    }
    for _ in 1..invited.len() {
        log_in(&repo, &fake);
    }
    let chains = fake.state().chains.clone();
    entries(&repo, &fake)
        .iter()
        .map(|entry| {
            let chain = chains
                .iter()
                .find(|chain| entry["refreshToken"] == chain.refresh.as_str())
                .expect("a chain");
            (chain.principal.clone(), chain.projects.clone())
        })
        .collect()
}

fn holding(sign_ins: &[(&str, &[&str])]) -> Vec<(String, Vec<String>)> {
    sign_ins
        .iter()
        .map(|(principal, projects)| {
            (
                principal.to_string(),
                projects.iter().map(|one| one.to_string()).collect(),
            )
        })
        .collect()
}

#[test]
fn login_drops_only_an_ended_sign_in_and_one_the_new_one_covers() {
    let a: Invited = ("bob", vec!["alpha"]);
    let wider: Invited = ("bob", vec!["alpha", "beta"]);
    let overlapping: Invited = ("bob", vec!["beta", "gamma"]);
    let other: Invited = ("ann", vec!["alpha"]);
    assert_eq!(
        held_after(&[a.clone(), a.clone()], false),
        holding(&[("bob", &["alpha"])])
    );
    assert_eq!(
        held_after(&[a.clone(), wider.clone()], false),
        holding(&[("bob", &["alpha", "beta"])])
    );
    assert_eq!(
        held_after(&[wider.clone(), a.clone()], false),
        holding(&[("bob", &["alpha", "beta"]), ("bob", &["alpha"])])
    );
    assert_eq!(
        held_after(&[wider.clone(), overlapping], false),
        holding(&[("bob", &["alpha", "beta"]), ("bob", &["beta", "gamma"])])
    );
    assert_eq!(
        held_after(&[a.clone(), other], false),
        holding(&[("bob", &["alpha"]), ("ann", &["alpha"])])
    );
    assert_eq!(
        held_after(&[wider, a], true),
        holding(&[("bob", &["alpha"])])
    );
}

#[test]
fn what_is_remembered_is_asked_again_when_it_is_out_of_date() {
    let world = world(["alpha", "beta"]);
    let pushed = napl_sync(&world.beta, &["push"], &[]);
    assert_eq!(outcome(&pushed), (0, "pushed"), "{}", pushed.body);

    world.fake.state().chains[1].projects = Vec::new();
    world.fake.state().chains[0].projects = vec!["alpha".to_string(), "beta".to_string()];
    let moved = napl_sync(&world.beta, &["push"], &[]);
    assert_eq!(outcome(&moved), (0, "up-to-date"), "{}", moved.body);
    let mark = world.fake.mark();
    let again = napl_sync(&world.beta, &["push"], &[]);
    assert_eq!(outcome(&again), (0, "up-to-date"), "{}", again.body);
    assert!(world
        .fake
        .since(mark)
        .iter()
        .all(|request| request.path != "/v1/auth/me"));

    world.fake.state().chains[1].projects = vec!["gamma".to_string()];
    let gamma = workspace(&world.fake, &world.home, "gamma");
    let granted = napl_sync(&gamma, &["push"], &[]);
    assert_eq!(outcome(&granted), (0, "pushed"), "{}", granted.body);

    world.fake.state().chains[1].ended = true;
    world.fake.state().chains[0]
        .projects
        .push("gamma".to_string());
    let ended = napl_sync(&gamma, &["push"], &[]);
    assert_eq!(outcome(&ended), (0, "up-to-date"), "{}", ended.body);
}

fn assert_names(ran: &Ran, project: &str, fake: &Fake) {
    let detail = ran.body["detail"].as_str().unwrap_or_default();
    assert!(detail.contains(project), "{}", ran.body);
    assert!(
        detail.contains(&format!("napl-sync login --server {}", fake.url)),
        "{}",
        ran.body
    );
}

#[test]
fn a_project_no_sign_in_reaches_is_refused_by_name_with_the_login_to_run() {
    for sign_ins in [1, 2] {
        let fake = Fake::start();
        let home = Repo::new();
        invite(&fake, &[("bob", vec!["alpha"]), ("bob", vec!["beta"])]);
        for _ in 0..sign_ins {
            log_in(&home, &fake);
        }
        let gamma = workspace(&fake, &home, "gamma");
        for args in [
            &["push"][..],
            &["pull"],
            &["web"],
            &["invite", "--principal", "eve", "--role", "reviewer"],
            &["token", "--role", "ci"],
        ] {
            let ran = napl_sync(&gamma, args, &[]);
            assert_eq!(
                outcome(&ran),
                (33, "refused"),
                "{sign_ins} {args:?}: {}",
                ran.body
            );
            assert_eq!(ran.body["serverOutcome"], "project-absent");
            assert_names(&ran, "gamma", &fake);
        }
        let named = napl_sync(&gamma, &["web", "--project", "delta"], &[]);
        assert_names(&named, "delta", &fake);

        for chain in &mut fake.state().chains {
            chain.ended = true;
        }
        let dead = napl_sync(&gamma, &["push"], &[]);
        assert_eq!(outcome(&dead), (30, "unauthenticated"), "{}", dead.body);
        assert_names(&dead, "gamma", &fake);
    }
}

#[test]
fn web_invite_and_token_use_the_sign_in_that_reaches_the_project() {
    let world = world(["alpha", "beta"]);
    for (repo, project) in [(&world.alpha, "alpha"), (&world.beta, "beta")] {
        let web = napl_sync(repo, &["web"], &[]);
        assert_eq!(outcome(&web), (0, "web-link"), "{}", web.body);
        assert_eq!(web.body["project"], project);
        let other = if project == "alpha" { "beta" } else { "alpha" };
        let named = napl_sync(repo, &["web", "--project", other], &[]);
        assert_eq!(outcome(&named), (0, "web-link"), "{}", named.body);
        let invited = napl_sync(
            repo,
            &["invite", "--principal", "eve", "--role", "reviewer"],
            &[],
        );
        assert_eq!(outcome(&invited), (0, "invited"), "{}", invited.body);
        let minted = napl_sync(repo, &["token", "--role", "ci"], &[]);
        assert_eq!(outcome(&minted), (0, "token-minted"), "{}", minted.body);
    }
}

#[test]
fn run_uses_the_sign_in_that_reaches_and_picks_up_a_later_login() {
    let fake = Fake::start();
    let home = Repo::new();
    invite(&fake, &[("bob", vec!["alpha"]), ("bob", vec!["beta"])]);
    log_in(&home, &fake);
    let beta = workspace(&fake, &home, "beta");
    let running = Loop::start(&beta, &[]);
    let first = running.line();
    assert_eq!(first["outcome"], "refused", "{first}");
    assert_eq!(first["serverOutcome"], "project-absent", "{first}");
    log_in(&home, &fake);
    until("the loop never used the new sign-in", || {
        hosted(&fake, "beta") == beta.head()
    });
    let stopped = running.stop();
    assert_eq!(outcome(&stopped), (0, "stopped"), "{}", stopped.out);
}

#[test]
fn a_credentials_file_of_the_earlier_form_is_one_sign_in() {
    let fake = Fake::start();
    let repo = Repo::new();
    invite(&fake, &[("bob", vec!["alpha"]), ("bob", vec!["beta"])]);
    log_in(&repo, &fake);
    let chain = fake.state().chains[0].clone();
    let earlier = |entry: Value| {
        let file = json!({"v": 1, "servers": {fake.url.as_str(): entry}});
        std::fs::write(repo.config.join("napl/credentials.json"), file.to_string())
            .expect("an earlier file");
    };
    earlier(
        json!({"accessToken": chain.access, "refreshToken": chain.refresh, "principal": "bob"}),
    );
    let alpha = workspace(&fake, &repo, "alpha");
    let pushed = napl_sync(&alpha, &["push"], &[]);
    assert_eq!(outcome(&pushed), (0, "pushed"), "{}", pushed.body);
    let me = napl_sync(&alpha, &["whoami"], &[]);
    assert_eq!(me.body["principal"], "bob", "{}", me.body);
    log_in(&repo, &fake);
    assert_eq!(entries(&repo, &fake).len(), 2);
    let kept = napl_sync(&alpha, &["push"], &[]);
    assert_eq!(outcome(&kept), (0, "up-to-date"), "{}", kept.body);

    earlier(json!({"accessToken": chain.access}));
    let unread = napl_sync(&alpha, &["push"], &[]);
    assert_eq!(outcome(&unread), (30, "unauthenticated"), "{}", unread.body);
}
