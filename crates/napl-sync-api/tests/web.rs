#![cfg(feature = "it")]

mod common;

use common::machine::Machine;
use common::service::*;
use reqwest::header::HeaderMap;
use serde_json::{json, Value};
use std::sync::Barrier;
use std::time::{Duration, Instant};

struct Browser<'a> {
    service: &'a Service,
    http: reqwest::Client,
    cookie: Option<String>,
}

struct Page {
    status: u16,
    headers: HeaderMap,
    text: String,
}

impl Page {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
    }

    #[track_caller]
    fn expect(self, status: u16) -> Page {
        assert_eq!(self.status, status, "{}", self.text);
        self
    }
}

impl<'a> Browser<'a> {
    fn new(service: &'a Service) -> Browser<'a> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(120))
            .build()
            .expect("a client");
        Browser {
            service,
            http,
            cookie: None,
        }
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<String>,
    ) -> Page {
        self.service.runtime.block_on(async {
            let method = reqwest::Method::from_bytes(method.as_bytes()).expect("a method");
            let mut request = self
                .http
                .request(method, format!("{}{path}", self.service.base));
            if let Some(cookie) = &self.cookie {
                request = request.header("cookie", cookie);
            }
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            if let Some(body) = body {
                request = request.body(body);
            }
            let response = request.send().await.expect("the server answers");
            let status = response.status().as_u16();
            let headers = response.headers().clone();
            let text = response.text().await.expect("a body");
            Page {
                status,
                headers,
                text,
            }
        })
    }

    fn get(&self, path: &str) -> Page {
        self.request("GET", path, &[], None)
    }

    fn post(&self, path: &str, body: &str) -> Page {
        self.request(
            "POST",
            path,
            &[("content-type", "application/x-www-form-urlencoded")],
            Some(body.to_string()),
        )
    }

    fn path_of(&self, url: &str) -> String {
        url.strip_prefix(&self.service.base)
            .unwrap_or_else(|| panic!("{url} is not on {}", self.service.base))
            .to_string()
    }

    fn token_of(url: &str) -> &str {
        url.split_once("token=").expect("a token").1
    }

    fn sign_in(&mut self, url: &str) -> Page {
        let page = self.post("/app/sign-in", &format!("token={}", Self::token_of(url)));
        if page.status == 303 {
            let cookie = page.header("set-cookie");
            self.cookie = cookie.split(';').next().map(str::to_string);
        }
        page
    }
}

fn link(service: &Service, token: Option<&str>, body: Value) -> Reply {
    service.post("/v1/auth/web-links", token, body)
}

#[test]
fn a_sign_in_link_is_single_use_expires_and_opens_only_the_members_projects() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    service.provision("org-2", "p-b", DAVE);
    let alice = service.token(ALICE);
    service
        .put_json(
            &format!("/v1/p/p-a/members/{BOB}"),
            &alice,
            json!({"role": "contributor"}),
        )
        .expect(200);
    let bob = service.token(BOB);
    let grant = service
        .post("/v1/p/p-a/tokens", Some(&alice), json!({"role": "ci"}))
        .expect(200)
        .json();
    link(&service, None, json!({})).refused(401, "unauthenticated");
    link(&service, grant["token"].as_str(), json!({})).refused(401, "unauthenticated");
    link(&service, Some(&bob), json!({"project": "p-b"})).refused(404, "project-absent");
    link(&service, Some(&bob), json!({"project": "p-nope"})).refused(404, "project-absent");

    let minted = link(&service, Some(&bob), json!({"project": "p-a"}))
        .expect(200)
        .json();
    assert_eq!(minted["expiresIn"], 300);
    let url = minted["url"].as_str().expect("url").to_string();
    let mut browser = Browser::new(&service);
    let path = browser.path_of(&url);

    let confirm = browser.get(&path).expect(200);
    assert!(confirm.text.contains(BOB), "{}", confirm.text);
    assert!(confirm.header("set-cookie").is_empty());
    assert!(confirm
        .header("content-security-policy")
        .starts_with("default-src 'none'"));
    assert_eq!(confirm.header("referrer-policy"), "strict-origin");
    assert_eq!(confirm.header("cache-control"), "no-store");
    let token = Browser::token_of(&url).to_string();
    browser
        .request(
            "POST",
            "/app/sign-in",
            &[("sec-fetch-site", "cross-site")],
            Some(format!("token={token}")),
        )
        .expect(403);

    let signed = browser.sign_in(&url).expect(303);
    assert_eq!(signed.header("location"), "/app/p/p-a");
    let cookie = signed.header("set-cookie");
    assert!(cookie.starts_with("napl_web="), "{cookie}");
    assert!(
        cookie.contains("HttpOnly") && cookie.contains("SameSite=Lax"),
        "{cookie}"
    );
    assert!(!cookie.contains("Secure"), "loopback: {cookie}");
    browser.sign_in(&url).expect(400);
    Browser::new(&service).get(&path).expect(400);

    let projects = browser.get("/app").expect(200);
    assert!(projects.text.contains("/app/p/p-a") && !projects.text.contains("p-b"));
    browser.get("/app/p/p-a").expect(200);
    for other in [
        "/app/p/p-b",
        "/app/p/p-b/spec",
        "/app/p/p-b/proposals",
        "/app/p/p-nope",
    ] {
        browser.get(other).expect(404);
    }
    browser.post("/app/p/p-a", "").expect(405);
    Browser::new(&service).get("/app").expect(401);
    let mut forged = Browser::new(&service);
    forged.cookie = Some(format!("napl_web={}", "0".repeat(64)));
    forged.get("/app/p/p-a").expect(401);
    let cookie_only = browser.get("/v1/auth/me").expect(401);
    assert!(cookie_only.text.contains("unauthenticated"));

    let stale = link(&service, Some(&bob), json!({})).expect(200).json()["url"]
        .as_str()
        .expect("url")
        .to_string();
    service.admin_rows("update web_links set expires_at = now() - interval '1 second'");
    let mut late = Browser::new(&service);
    late.get(&late.path_of(&stale)).expect(400);
    late.sign_in(&stale).expect(400);

    let signed_out = browser.post("/app/sign-out", "").expect(200);
    assert!(signed_out.header("set-cookie").contains("Max-Age=0"));
    browser.get("/app").expect(401);

    let again = link(&service, Some(&bob), json!({})).expect(200).json();
    let mut second = Browser::new(&service);
    second
        .sign_in(again["url"].as_str().expect("url"))
        .expect(303);
    second.get("/app/p/p-a").expect(200);
    service
        .post("/v1/auth/revoke", Some(&bob), json!({}))
        .expect(204);
    second.get("/app/p/p-a").expect(401);

    let logs = service.logs();
    assert!(!logs.contains(&token), "the log holds a link token");
    assert!(logs.contains("\"route\":\"/app/sign-in\""), "{logs}");
}

const RACERS: usize = 20;
const ROUNDS: usize = 20;

#[test]
fn twenty_redemptions_of_one_link_at_once_sign_in_exactly_one() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    for statement in [
        "create table overlap (waiting bigint not null)",
        "create function held_open() returns trigger language plpgsql security definer as $$ begin \
         perform pg_sleep(0.1); insert into overlap select count(*) from pg_stat_activity \
         where datname = current_database() and wait_event_type = 'Lock'; return new; end $$",
        "create trigger held_open before insert on web_sessions for each row execute function held_open()",
    ] {
        service.admin_rows(statement);
    }
    let sessions = || -> i64 { service.admin_rows("select count(*) from web_sessions")[0].get(0) };
    let mut sent_early = Vec::new();
    let mut waiting = Vec::new();
    for round in 0..ROUNDS {
        let minted = link(&service, Some(&alice), json!({})).expect(200).json();
        let url = minted["url"].as_str().expect("url");
        let form = format!("token={}", Browser::token_of(url));
        let before = sessions();
        let start = Barrier::new(RACERS);
        let answers: Vec<(Instant, Instant, Page)> = std::thread::scope(|scope| {
            let racers: Vec<_> = (0..RACERS)
                .map(|_| {
                    scope.spawn(|| {
                        let browser = Browser::new(&service);
                        start.wait();
                        let sent = Instant::now();
                        let page = browser.post("/app/sign-in", &form);
                        (sent, Instant::now(), page)
                    })
                })
                .collect();
            racers
                .into_iter()
                .map(|racer| racer.join().expect("redeems"))
                .collect()
        });
        let used = Browser::new(&service)
            .post("/app/sign-in", &form)
            .expect(400);
        let (signed, refused): (Vec<_>, Vec<_>) =
            answers.iter().partition(|(_, _, page)| page.status == 303);
        let statuses: Vec<u16> = answers.iter().map(|(_, _, page)| page.status).collect();
        assert_eq!(signed.len(), 1, "round {round}: {statuses:?}");
        for (_, _, page) in refused {
            assert_eq!(
                (page.status, &page.text),
                (used.status, &used.text),
                "round {round}: {statuses:?}"
            );
            assert!(page.header("set-cookie").is_empty(), "round {round}");
        }
        assert_eq!(sessions() - before, 1, "round {round}");
        let first = answers.iter().map(|(_, answered, _)| *answered).min();
        sent_early.push(
            answers
                .iter()
                .filter(|(sent, _, _)| Some(*sent) < first)
                .count(),
        );
        let held: i64 =
            service.admin_rows("select coalesce(max(waiting), 0) from overlap")[0].get(0);
        waiting.push(held);
        service.admin_rows("delete from overlap");
    }
    println!(
        "web link, {ROUNDS} rounds of {RACERS}: sent before the first answer min {:?}; \
         waiting in the database while one was open, per round {waiting:?}",
        sent_early.iter().min()
    );
    assert!(
        sent_early.iter().all(|sent| *sent == RACERS),
        "{sent_early:?}"
    );
    assert!(waiting.iter().all(|held| *held > 0), "{waiting:?}");
}

const HOSTILE: &str = "Show <script>alert(1)</script> as text.";

fn sentences(said: &str) -> String {
    format!("{HOSTILE} {said} Wave goodbye.")
}

fn draft(workspace: &std::path::Path, id: &str, marker: &str) {
    let base = std::fs::read_to_string(workspace.join(PROMPT)).expect("prompt");
    let result = prompt_text(&sentences(&format!("{marker} result.")));
    let draft = json!({
        "v": 1, "id": id, "module": "base", "modulePath": PROMPT, "disposition": "amended",
        "ops": [], "attribution": [], "promptRefs": [], "rationale": format!("{marker} rationale"),
        "result": {"hash": napl_store::hash::content_hash(&result), "text": result},
    });
    napl::proposals::save_draft(workspace, id, &draft, &base).expect("a draft");
    let proposal = napl::proposals::find(workspace, id).expect("the proposal");
    napl::proposals::record(workspace, &proposal, None).expect("shared");
}

fn deviates(workspace: &std::path::Path, said: &str) {
    let judged = napl::verdicts::sentences(workspace, None).expect("sentences");
    let found = judged
        .iter()
        .find(|judged| judged.text == said)
        .unwrap_or_else(|| panic!("no sentence reads {said:?}: {judged:?}"));
    let fresh = napl::verdicts::Fresh {
        sentence: found.sentence.clone(),
        verdict: "code-deviates".to_string(),
        spec_hash: found.spec_hash.clone(),
        code_fingerprint: found.fingerprint(),
        evidence: "EVIDENCEMARKER".to_string(),
    };
    napl::verdicts::record(
        workspace,
        &napl_store::hash::content_hash("bundle-1"),
        &json!({"harness": "claude-code", "model": "judge-model"}),
        &[fresh],
    )
    .expect("a verdict");
}

fn listed(service: &Service, token: &str, prefix: &str) -> Vec<String> {
    service
        .get("/v1/p/p-a/refs", Some(token))
        .expect(200)
        .json()["refs"]
        .as_array()
        .expect("refs")
        .iter()
        .filter_map(|entry| entry["ref"].as_str())
        .filter(|name| name.starts_with(prefix))
        .map(str::to_string)
        .collect()
}

#[test]
fn the_pages_show_the_project_escaped_and_without_a_draft() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    service
        .put_json(
            &format!("/v1/p/p-a/members/{BOB}"),
            &alice,
            json!({"role": "contributor"}),
        )
        .expect(200);
    let scratch = Scratch::new("web");
    let workspace = greeting_workspace(&scratch);
    amend_base(&workspace, &scratch.0, &sentences("Say hello."));
    let main = Machine::new(&service, &scratch, &workspace, BOB);
    main.sync(&["push"], 0);

    let checkout = scratch.0.join("feature");
    copy_tree(&workspace, &checkout);
    let feature = Machine::new(&service, &scratch, &checkout, BOB);
    write(&checkout.join(".git/HEAD"), "ref: refs/heads/feature\n");
    amend_base(&checkout, &scratch.0, &sentences("Say hi."));
    feature.sync(&["push"], 0);
    amend_base(&workspace, &scratch.0, &sentences("Say howdy."));
    main.sync(&["push"], 0);
    deviates(&workspace, "Say howdy.");
    approve(&workspace, "p-warm", &sentences("Say warm words."), BOB);
    draft(&workspace, "p-draft", "DRAFTMARKER");
    main.sync(&["push"], 0);
    assert_eq!(listed(&service, &alice, "proposals/"), ["proposals/p-warm"]);

    let deadline = Instant::now() + Duration::from_secs(30);
    while listed(&service, &alice, "conflicts/").is_empty() {
        assert!(Instant::now() < deadline, "no conflict was predicted");
        std::thread::sleep(Duration::from_millis(100));
    }

    let made = main.sync(&["web"], 0);
    assert_eq!(made["project"], "p-a");
    let url = made["url"].as_str().expect("url").to_string();
    let mut browser = Browser::new(&service);
    assert_eq!(
        browser.sign_in(&url).expect(303).header("location"),
        "/app/p/p-a"
    );

    let overview = browser.get("/app/p/p-a").expect(200);
    assert!(overview.text.contains("feature") && overview.text.contains("main"));
    let spec = browser.get("/app/p/p-a/spec").expect(200);
    assert!(
        spec.text
            .contains("Show &lt;script&gt;alert(1)&lt;/script&gt; as text."),
        "{}",
        spec.text
    );
    assert!(spec.text.contains("Say howdy."), "{}", spec.text);
    let other = browser
        .get("/app/p/p-a/spec?ref=branches%2Ffeature")
        .expect(200);
    assert!(other.text.contains("Say hi.") && !other.text.contains("Say howdy."));
    let diff = browser
        .get("/app/p/p-a/diff?from=branches%2Fmain&to=branches%2Ffeature")
        .expect(200);
    assert!(
        diff.text.contains("<caption>Changed sentences</caption>")
            && diff.text.contains("<td>Say howdy.</td><td>Say hi.</td>"),
        "{}",
        diff.text
    );
    let drift = browser.get("/app/p/p-a/drift").expect(200);
    assert!(
        drift.text.contains("Structural drift")
            && drift
                .text
                .contains("<td>Say howdy.</td><td>code-deviates</td>"),
        "{}",
        drift.text
    );
    assert!(
        !drift.text.contains("EVIDENCEMARKER"),
        "evidence stays on the machine"
    );
    assert!(
        drift
            .text
            .contains("href=\"/app/p/p-a/spec?ref=branches%2Fmain#m-base--greeting\""),
        "{}",
        drift.text
    );
    assert!(
        spec.text.contains("id=\"m-base--greeting\""),
        "{}",
        spec.text
    );
    let decided = browser.get("/app/p/p-a/decisions").expect(200);
    assert!(
        decided.text.contains("approved") && decided.text.contains(BOB),
        "{}",
        decided.text
    );
    let proposals = browser.get("/app/p/p-a/proposals").expect(200);
    assert!(
        proposals.text.contains("p-warm")
            && proposals.text.contains("Say warm words.")
            && proposals.text.contains("Say howdy."),
        "{}",
        proposals.text
    );
    let conflicts = browser.get("/app/p/p-a/conflicts").expect(200);
    assert!(
        conflicts.text.contains("feature against main") && conflicts.text.contains("Say hi."),
        "{}",
        conflicts.text
    );
    for page in [
        &overview, &spec, &other, &diff, &drift, &decided, &proposals, &conflicts,
    ] {
        assert!(!page.text.contains("DRAFTMARKER"), "{}", page.text);
        assert!(!page.text.contains("<script"), "{}", page.text);
    }
    for bad in [
        "/app/p/p-a/spec?ref=branches%2Fnope",
        "/app/p/p-a/spec?ref=%3Cscript%3E",
        "/app/p/p-a/diff?from=%22%3E%3Cscript%3E",
    ] {
        let page = browser.get(bad).expect(404);
        assert!(!page.text.contains("<script"), "{}", page.text);
    }

    under_approved(&service, &alice, &workspace);
    let after = browser.get("/app/p/p-a/proposals").expect(200);
    assert!(
        !after.text.contains("ONEVOICE") && !after.text.contains("p-one"),
        "{}",
        after.text
    );
    for page in ["decisions", "spec", "diff"] {
        let shown = browser.get(&format!("/app/p/p-a/{page}")).expect(200);
        assert!(!shown.text.contains("ONEVOICE"), "{page}: {}", shown.text);
    }
}

/// M18. A prompt that no size limit refuses cannot end the server by its spec
/// page, and sections of one name still get ids of their own.
#[test]
fn a_spec_page_of_docs_openers_inside_docs_leaves_the_server_up() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    private_data();
    let scratch = Scratch::new("nested");
    let workspace = scratch.0.join("ws");
    std::fs::create_dir_all(workspace.join(".napl")).expect("a workspace");
    let body = format!(
        "## Notes\nOne.\n\n## Notes\nTwo.\n\n## Notes\nThree.\n\n:::docs\n{}:::",
        ":::docs x\n".repeat(4000)
    );
    write_prompt(&workspace, "base", &[], &body);
    land(
        &workspace,
        &scratch.0,
        "base",
        "pub fn greet() -> u8 { 1 }\n",
    );
    advance(&service, "p-a", &alice, "branches/main", &workspace, None).expect(200);
    let made = link(&service, Some(&alice), json!({})).expect(200).json();
    let mut browser = Browser::new(&service);
    browser
        .sign_in(made["url"].as_str().expect("url"))
        .expect(303);

    let spec = browser.get("/app/p/p-a/spec").expect(200);
    for id in ["m-base--notes", "m-base--notes-2", "m-base--notes-3"] {
        assert_eq!(
            spec.text.matches(&format!("id=\"{id}\"")).count(),
            1,
            "{id}"
        );
    }
    service.get("/healthz", None).expect(200);
}

/// A client that publishes a proposal the project's own policy does not yet
/// call approved: one of two approvals, listed beside a policy asking for two.
fn under_approved(service: &Service, token: &str, workspace: &std::path::Path) {
    let (object, decision) = approve(workspace, "p-one", &sentences("ONEVOICE words."), ALICE);
    let closure = closure_of(workspace);
    service.upload("p-a", token, &closure.objects);
    service.relay("p-a", token, &closure.decisions);
    let proposal: Vec<Obj> = closure
        .records
        .into_iter()
        .filter(|(name, _)| *name == object)
        .collect();
    service.upload("p-a", token, &proposal);
    service
        .cas(
            "p-a",
            token,
            "proposals/p-one",
            json!({"expected": null, "next": object, "closure": [object], "decisions": [decision]}),
        )
        .expect(200);
    let policy = blob(r#"{"v":1,"review":{"minApprovals":2}}"#);
    service.upload("p-a", token, std::slice::from_ref(&policy));
    let main = service
        .get("/v1/p/p-a/refs/branches/main", Some(token))
        .expect(200)
        .json();
    let mut records = main["records"].clone();
    records["proposals/p-one"] = json!([object, decision]);
    records["policy"] = json!([policy.0]);
    service
        .cas(
            "p-a",
            token,
            "branches/main",
            json!({"expected": main["value"], "next": main["value"], "closure": [], "records": records}),
        )
        .expect(200);
}
