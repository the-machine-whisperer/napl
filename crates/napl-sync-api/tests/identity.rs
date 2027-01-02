#![cfg(feature = "it")]

mod common;

use common::service::*;
use napl_store::store_hash::ObjectKind;
use napl_sync_api::envelope::sha256_hex;
use reqwest::header::HeaderMap;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Barrier, Mutex};
use std::time::{Duration, Instant};

const LEAD: &str = "lead@example.org";
const WRONG: &str = "BBBB-BBBB";
const RACERS: usize = 20;
const ROUNDS: usize = 20;

struct Page {
    status: u16,
    headers: HeaderMap,
    text: String,
}

impl Page {
    #[track_caller]
    fn expect(self, status: u16) -> Page {
        assert_eq!(self.status, status, "{}", self.text);
        self
    }
}

fn browse(
    service: &Service,
    path: &str,
    headers: &[(&str, &str)],
    cookie: Option<&str>,
    form: Option<&str>,
) -> Page {
    service.runtime.block_on(async {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .build()
            .expect("a client");
        let method = if form.is_some() {
            reqwest::Method::POST
        } else {
            reqwest::Method::GET
        };
        let mut request = http.request(method, format!("{}{path}", service.base));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        if let Some(cookie) = cookie {
            request = request.header("cookie", cookie);
        }
        if let Some(form) = form {
            request = request
                .header("content-type", "application/x-www-form-urlencoded")
                .body(form.to_string());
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

fn page(service: &Service, path: &str, cookie: Option<&str>) -> Page {
    browse(service, path, &[], cookie, None)
}

fn cookie_of(page: &Page) -> String {
    page.headers["set-cookie"]
        .to_str()
        .expect("a cookie")
        .split(';')
        .next()
        .expect("a pair")
        .to_string()
}

fn web_token(service: &Service, token: &str) -> String {
    let link = service
        .post("/v1/auth/web-links", Some(token), json!({}))
        .expect(200)
        .json();
    let url = link["url"].as_str().expect("url");
    url.split_once("token=").expect("a token").1.to_string()
}

fn web_cookie(service: &Service, token: &str) -> String {
    let form = format!("token={}", web_token(service, token));
    cookie_of(&browse(service, "/app/sign-in", &[], None, Some(&form)).expect(303))
}

#[track_caller]
fn operate(service: &Service, args: &[&str]) -> String {
    let (ok, said) = operator(&service.infra, args);
    assert!(ok, "{args:?}: {said}");
    said
}

fn operators_link(service: &Service, org: &str, project: &str, owner: &str) -> String {
    let printed = operate(
        service,
        &[
            "provision",
            "--org",
            org,
            "--project",
            project,
            "--owner",
            owner,
            "--public-url",
            &service.base,
        ],
    );
    printed.lines().nth(1).expect("the link").to_string()
}

fn owners_link(service: &Service, token: &str, project: &str, name: &str, role: &str) -> String {
    let reply = service
        .post(
            &format!("/v1/p/{project}/invitations"),
            Some(token),
            json!({"principal": name, "role": role}),
        )
        .expect(200)
        .json();
    reply["url"].as_str().expect("url").to_string()
}

fn path_of(service: &Service, url: &str) -> String {
    url.strip_prefix(&service.base)
        .expect("on the server")
        .to_string()
}

fn accept(service: &Service, url: &str, code: &str, cookie: Option<&str>) -> Page {
    let token = url.split_once("invitation=").expect("an invitation").1;
    let form = format!("invitation={token}&code={code}");
    browse(service, "/app/join", &[], cookie, Some(&form))
}

/// Opens the link and types the code of one's own terminal.
#[track_caller]
fn joined(service: &Service, url: &str) -> Value {
    let (device, user) = service.device_code();
    accept(service, url, &user, None).expect(200);
    service.poll(&device).expect(200).json()
}

fn text(tokens: &Value, field: &str) -> String {
    tokens[field].as_str().expect(field).to_string()
}

fn access(tokens: &Value) -> String {
    text(tokens, "accessToken")
}

fn refresh(service: &Service, tokens: &Value) -> Reply {
    service.post(
        "/v1/auth/refresh",
        None,
        json!({"refreshToken": tokens["refreshToken"]}),
    )
}

fn put_member(service: &Service, token: &str, project: &str, name: &str, role: &str) -> Reply {
    service.put_json(
        &format!("/v1/p/{project}/members/{name}"),
        token,
        json!({"role": role}),
    )
}

fn remove(service: &Service, token: &str, project: &str, name: &str) -> Reply {
    service.send(
        "DELETE",
        &format!("/v1/p/{project}/members/{name}"),
        Some(token),
        None,
    )
}

fn projects(service: &Service, token: &str) -> Vec<String> {
    let me = service.get("/v1/auth/me", Some(token)).expect(200).json();
    me["projects"]
        .as_array()
        .expect("projects")
        .iter()
        .map(|entry| text(entry, "project"))
        .collect()
}

fn refs(service: &Service, token: &str, project: &str) -> u16 {
    service
        .get(&format!("/v1/p/{project}/refs"), Some(token))
        .status
}

fn execute(service: &Service, sql: &str) {
    service.runtime.block_on(async {
        let (client, connection) =
            tokio_postgres::connect(&service.infra.admin_url(), tokio_postgres::NoTls)
                .await
                .expect("admin");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        client.batch_execute(sql).await.expect("runs");
    });
}

/// Two orgs that know nothing of each other: alice owns `p-a` and `p-c` of the
/// first, dave owns `p-b` of the second.
fn two_orgs() -> (Service, String, String) {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    service.provision("org-1", "p-c", ALICE);
    service.provision("org-2", "p-b", DAVE);
    let alice = service.token(ALICE);
    let dave = service.token(DAVE);
    (service, alice, dave)
}

/// A1, along each way the limit could be lost.
#[test]
fn a_sign_in_from_an_owners_link_reaches_that_org_only_whatever_is_made_from_it() {
    let (service, alice, dave) = two_orgs();
    let first = joined(
        &service,
        &owners_link(&service, &alice, "p-a", LEAD, "owner"),
    );
    put_member(&service, &alice, "p-c", LEAD, "contributor").expect(200);
    put_member(&service, &dave, "p-b", LEAD, "owner").expect(200);

    let mut held = vec![("the link's own", access(&first))];
    let second = refresh(&service, &first).expect(200).json();
    held.push(("refreshed", access(&second)));
    let (device, user) = service.device_code();
    service
        .post(
            "/v1/auth/device/approve",
            Some(&access(&second)),
            json!({"userCode": user}),
        )
        .expect(204);
    let by_client = service.poll(&device).expect(200).json();
    held.push(("approved by the client", access(&by_client)));
    let web = web_cookie(&service, &access(&second));
    let (device, user) = service.device_code();
    let form = format!("code={user}");
    browse(&service, "/app/approve", &[], Some(&web), Some(&form)).expect(200);
    let by_web = service.poll(&device).expect(200).json();
    held.push(("approved in the browser", access(&by_web)));
    let again = refresh(&service, &by_web).expect(200).json();
    held.push(("approved, then refreshed", access(&again)));

    for (way, token) in &held {
        assert_eq!(projects(&service, token), ["p-a", "p-c"], "{way}");
        assert_eq!(refs(&service, token, "p-a"), 200, "{way}");
        assert_eq!(refs(&service, token, "p-b"), 404, "{way}");
        for (path, body) in [
            ("/v1/p/p-b/tokens", json!({"role": "ci"})),
            (
                "/v1/p/p-b/invitations",
                json!({"principal": CAROL, "role": "owner"}),
            ),
            ("/v1/auth/web-links", json!({"project": "p-b"})),
        ] {
            service
                .post(path, Some(token), body)
                .refused(404, "project-absent");
        }
        put_member(&service, token, "p-b", CAROL, "owner").refused(404, "project-absent");
        let cookie = web_cookie(&service, token);
        let home = page(&service, "/app", Some(&cookie)).expect(200);
        assert!(home.text.contains("p-a") && !home.text.contains("p-b"));
        page(&service, "/app/p/p-a", Some(&cookie)).expect(200);
        for hidden in ["/app/p/p-b", "/app/p/p-b/spec"] {
            page(&service, hidden, Some(&cookie)).expect(404);
        }
    }

    let grant = service
        .post(
            "/v1/p/p-a/tokens",
            Some(&held[0].1),
            json!({"role": "owner"}),
        )
        .expect(200)
        .json();
    let grant = text(&grant, "token");
    assert_eq!(projects(&service, &grant), ["p-a"]);
    assert_eq!(refs(&service, &grant, "p-b"), 404);

    let real = service.token(LEAD);
    assert_eq!(projects(&service, &real), ["p-a", "p-b", "p-c"]);
}

/// The ways that are worth the whole server go on being worth it.
#[test]
fn a_sign_in_the_operator_vouched_for_reaches_every_project() {
    let (service, alice, dave) = two_orgs();
    let link = operators_link(&service, "org-1", "p-a", LEAD);
    let opened = joined(&service, &link);
    let theirs = access(&opened);
    put_member(&service, &dave, "p-b", LEAD, "contributor").expect(200);
    let next = access(&refresh(&service, &opened).expect(200).json());
    let cookie = web_cookie(&service, &next);
    let (device, user) = service.device_code();
    let form = format!("code={user}");
    browse(&service, "/app/approve", &[], Some(&cookie), Some(&form)).expect(200);
    let terminal = access(&service.poll(&device).expect(200).json());
    for token in [&theirs, &next, &terminal, &service.token(LEAD)] {
        assert_eq!(projects(&service, token), ["p-a", "p-b"]);
        assert_eq!(refs(&service, token, "p-b"), 200);
    }
    page(&service, "/app/p/p-b", Some(&cookie)).expect(200);

    let invited = owners_link(&service, &alice, "p-c", LEAD, "reviewer");
    accept(&service, &invited, "", Some(&cookie)).expect(200);
    assert_eq!(projects(&service, &theirs), ["p-a", "p-b", "p-c"]);

    let into_theirs = owners_link(&service, &dave, "p-b", ALICE, "reviewer");
    let own = web_cookie(&service, &alice);
    let (device, user) = service.device_code();
    accept(&service, &into_theirs, &user, Some(&own)).expect(200);
    assert_eq!(projects(&service, &alice), ["p-a", "p-b", "p-c"]);
    let through_the_link = access(&service.poll(&device).expect(200).json());
    assert_eq!(projects(&service, &through_the_link), ["p-b"]);
}

/// A2.
#[test]
fn an_owners_link_signs_in_new_people_only_and_tells_nothing_of_other_orgs() {
    let (service, alice, dave) = two_orgs();
    put_member(&service, &alice, "p-c", BOB, "contributor").expect(200);
    let theirs = service.token(BOB);
    let cookie = web_cookie(&service, &theirs);
    let url = owners_link(&service, &alice, "p-a", BOB, "reviewer");
    let refused = || {
        let (device, user) = service.device_code();
        let opened = page(&service, &path_of(&service, &url), None).expect(200);
        assert!(!opened.text.contains("name=\"code\""), "{}", opened.text);
        accept(&service, &url, &user, None).expect(403);
        service.poll(&device).refused(400, "authorization-pending");
    };
    refused();
    accept(&service, &url, "", Some(&cookie)).expect(200);
    service
        .post("/v1/auth/revoke", Some(&theirs), json!({}))
        .expect(204);
    let url = owners_link(&service, &alice, "p-a", BOB, "reviewer");
    let (device, user) = service.device_code();
    accept(&service, &url, &user, None).expect(403);
    service.poll(&device).refused(400, "authorization-pending");
    let back = web_cookie(&service, &service.token(BOB));
    accept(&service, &url, "", Some(&back)).expect(200);

    let active = "active@example.org";
    let nobody = "nobody@example.org";
    put_member(&service, &dave, "p-b", active, "owner").expect(200);
    service.token(active);
    let shown = |name: &str| {
        let url = owners_link(&service, &alice, "p-a", name, "reviewer");
        let token = url.split_once("invitation=").expect("a token").1;
        let opened = page(&service, &path_of(&service, &url), None).expect(200);
        let said = opened.text.replace(name, "NAME").replace(token, "TOKEN");
        (url, said)
    };
    let (known_elsewhere, said) = shown(active);
    assert_eq!(said, shown(nobody).1);
    assert!(said.contains("name=\"code\""), "{said}");
    let newcomer = joined(&service, &known_elsewhere);
    assert_eq!(projects(&service, &access(&newcomer)), ["p-a"]);

    let elsewhere = web_cookie(&service, &access(&newcomer));
    let url = owners_link(&service, &dave, "p-b", active, "reviewer");
    let (_, user) = service.device_code();
    accept(&service, &url, &user, Some(&elsewhere)).expect(403);

    execute(
        &service,
        &format!("delete from members where project = 'p-a' and principal = '{active}'"),
    );
    let url = owners_link(&service, &alice, "p-a", active, "reviewer");
    accept(&service, &url, &user, None).expect(403);
}

/// F1: a name claimed by a link and then given to the real person.
#[test]
fn a_name_claimed_by_a_link_gains_nothing_when_the_operator_names_its_owner() {
    let (service, alice, dave) = two_orgs();
    let squatter = joined(
        &service,
        &owners_link(&service, &alice, "p-a", LEAD, "owner"),
    );
    let claimed = access(&squatter);
    let in_browser = web_cookie(&service, &claimed);
    let unused = web_token(&service, &claimed);
    let (waiting, user) = service.device_code();
    service
        .post(
            "/v1/auth/device/approve",
            Some(&claimed),
            json!({"userCode": user}),
        )
        .expect(204);

    let elsewhere = operators_link(&service, "org-b", "p-new", LEAD);
    service
        .get("/v1/p/p-new/members", Some(&claimed))
        .refused(404, "project-absent");
    put_member(&service, &claimed, "p-new", CAROL, "owner").refused(404, "project-absent");
    put_member(&service, &dave, "p-b", LEAD, "contributor").expect(200);
    assert_eq!(refs(&service, &claimed, "p-b"), 404);

    let here = operators_link(&service, "org-1", "p-d", LEAD);
    service
        .get("/v1/auth/me", Some(&claimed))
        .refused(401, "unauthenticated");
    refresh(&service, &squatter).refused(401, "unauthenticated");
    page(&service, "/app", Some(&in_browser)).expect(401);
    let form = format!("token={unused}");
    browse(&service, "/app/sign-in", &[], None, Some(&form)).expect(400);
    service.poll(&waiting).refused(400, "expired-token");

    let lead = access(&joined(&service, &elsewhere));
    assert_eq!(projects(&service, &lead), ["p-a", "p-b", "p-d", "p-new"]);
    service.get("/v1/p/p-new/members", Some(&lead)).expect(200);
    let (_, user) = service.device_code();
    accept(&service, &here, &user, None).expect(403);
    accept(&service, &here, "", Some(&web_cookie(&service, &lead))).expect(200);
}

/// A3: limited sign-ins of another org neither block the operator's link nor end
/// with it, and stand in for nobody.
#[test]
fn the_operators_link_works_beside_a_limited_sign_in_and_asks_a_full_one_to_sign_in_first() {
    let (service, alice, _) = two_orgs();
    let limited = access(&joined(
        &service,
        &owners_link(&service, &alice, "p-a", LEAD, "reviewer"),
    ));
    let cookie = web_cookie(&service, &limited);
    let link = operators_link(&service, "org-b", "p-new", LEAD);
    accept(&service, &link, "", Some(&cookie)).expect(400);
    let lead = access(&joined(&service, &link));
    assert_eq!(projects(&service, &lead), ["p-a", "p-new"]);
    assert_eq!(projects(&service, &limited), ["p-a"]);

    let link = operators_link(&service, "org-b", "p-newer", LEAD);
    for held in [None, Some(cookie.as_str())] {
        let (device, user) = service.device_code();
        accept(&service, &link, &user, held).expect(403);
        service.poll(&device).refused(400, "authorization-pending");
    }
    let own = web_cookie(&service, &lead);
    accept(&service, &link, "", Some(&own)).expect(200);
}

/// A3, against a link that is being accepted at that moment.
#[test]
fn a_link_being_accepted_does_not_outlast_the_operators_word() {
    let (service, alice, _) = two_orgs();
    let url = owners_link(&service, &alice, "p-a", LEAD, "reviewer");
    let (device, user) = service.device_code();
    execute(
        &service,
        "create function slow() returns trigger as $$ begin perform pg_sleep(0.6); return new; end; $$ language plpgsql; \
         create trigger slow before insert on audit for each row when (new.action = 'member.join') execute function slow();",
    );
    let accepted = std::thread::scope(|scope| {
        let running = scope.spawn(|| accept(&service, &url, &user, None).status);
        std::thread::sleep(Duration::from_millis(300));
        service.provision("org-1", "p-d", LEAD);
        running.join().expect("accepts")
    });
    assert_eq!(accepted, 200);
    service.poll(&device).refused(400, "expired-token");
}

/// Each round has twenty terminals accept one invitation at once, each with a
/// code of its own. The first to get to its membership is held open there, and
/// the database writes down how many others it then had waiting.
#[test]
fn twenty_redemptions_of_one_invitation_at_once_sign_in_exactly_one() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    execute(
        &service,
        "create table overlap (waiting bigint not null); \
         create function held_open() returns trigger language plpgsql security definer as $$ begin \
         perform pg_sleep(0.1); insert into overlap select count(*) from pg_stat_activity \
         where datname = current_database() and wait_event_type = 'Lock'; return new; end $$; \
         create trigger held_open before insert on audit for each row when (new.action = 'member.join') \
         execute function held_open();",
    );
    let count = |sql: &str| -> i64 { service.admin_rows(sql)[0].get(0) };
    let mut sent_early = Vec::new();
    let mut waiting = Vec::new();
    for round in 0..ROUNDS {
        let name = format!("new{round}@example.org");
        let url = owners_link(&service, &alice, "p-a", &name, "contributor");
        execute(&service, "delete from device_codes");
        let codes: Vec<(String, String)> = (0..RACERS).map(|_| service.device_code()).collect();
        let joins = count("select count(*) from audit where action = 'member.join'");
        let start = Barrier::new(RACERS);
        let answers: Vec<(Instant, Instant, Page)> = std::thread::scope(|scope| {
            let racers: Vec<_> = codes
                .iter()
                .map(|(_, user)| {
                    let (service, url, start) = (&service, &url, &start);
                    scope.spawn(move || {
                        start.wait();
                        let sent = Instant::now();
                        let page = accept(service, url, user, None);
                        (sent, Instant::now(), page)
                    })
                })
                .collect();
            racers
                .into_iter()
                .map(|racer| racer.join().expect("accepts"))
                .collect()
        });
        let used = accept(&service, &url, "", None).expect(400);
        let statuses: Vec<u16> = answers.iter().map(|(_, _, page)| page.status).collect();
        let winners = statuses.iter().filter(|status| **status == 200).count();
        assert_eq!(winners, 1, "round {round}: {statuses:?}");
        for (_, _, page) in answers.iter().filter(|(_, _, page)| page.status != 200) {
            assert_eq!(
                (page.status, &page.text),
                (used.status, &used.text),
                "round {round}: {statuses:?}"
            );
        }
        let polls: Vec<Reply> = codes
            .iter()
            .map(|(device, _)| service.poll(device))
            .collect();
        let mut signed_in = 0;
        for ((_, _, page), reply) in answers.iter().zip(&polls) {
            if page.status == 200 {
                reply.expect(200);
                signed_in += 1;
            } else {
                reply.refused(400, "authorization-pending");
            }
        }
        assert_eq!(signed_in, 1, "round {round}");
        for (rows, what) in [
            (format!("select count(*) from members where principal = '{name}'"), "memberships"),
            (format!("select count(*) from sessions where principal = '{name}'"), "sessions"),
            (format!("select count(*) from refresh_tokens where principal = '{name}'"), "refresh tokens"),
            (
                format!("select count(*) from chains c join standings s on s.id = c.standing where s.principal = '{name}'"),
                "chains",
            ),
        ] {
            assert_eq!(count(&rows), 1, "round {round}: {what}");
        }
        assert_eq!(
            count("select count(*) from audit where action = 'member.join'") - joins,
            1,
            "round {round}"
        );
        let first = answers.iter().map(|(_, answered, _)| *answered).min();
        sent_early.push(
            answers
                .iter()
                .filter(|(sent, _, _)| Some(*sent) < first)
                .count(),
        );
        waiting.push(count("select coalesce(max(waiting), 0) from overlap"));
        execute(&service, "delete from overlap");
    }
    println!(
        "invitation, {ROUNDS} rounds of {RACERS}: sent before the first answer min {:?}; \
         waiting in the database while one was open, per round {waiting:?}",
        sent_early.iter().min()
    );
    assert!(
        sent_early.iter().all(|sent| *sent == RACERS),
        "{sent_early:?}"
    );
    assert!(waiting.iter().all(|held| *held > 0), "{waiting:?}");
}

/// Stops the lanes of a test also when what they run beside panics.
struct Stops<'a>(&'a AtomicBool);

impl Drop for Stops<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn beside<T: Send>(
    service: &Service,
    tokens: &Value,
    gap: Duration,
    ending: impl Fn() -> T + Sync,
) -> (Reply, T) {
    std::thread::scope(|scope| {
        let refreshing = scope.spawn(|| refresh(service, tokens));
        std::thread::sleep(gap);
        let ended = ending();
        (refreshing.join().expect("refresh"), ended)
    })
}

#[track_caller]
fn dead(service: &Service, reply: &Reply) {
    if reply.status == 200 {
        let next = reply.json();
        service
            .get("/v1/auth/me", Some(&access(&next)))
            .refused(401, "unauthenticated");
        refresh(service, &next).refused(401, "unauthenticated");
    }
}

/// A4.
#[test]
fn a_sign_out_or_a_reused_token_ends_a_chain_that_is_refreshing_or_waiting() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let sign_in = || {
        execute(&service, "delete from device_codes");
        service.sign_in(ALICE)
    };
    let sign_out = |tokens: &Value, gap: Duration| {
        let held = access(tokens);
        let (refreshed, revoked) = beside(&service, tokens, gap, || {
            service.post("/v1/auth/revoke", Some(&held), json!({}))
        });
        revoked.expect(204);
        dead(&service, &refreshed);
    };
    for round in 0..30 {
        sign_out(&sign_in(), Duration::from_micros(250 * (round % 16)));
    }
    execute(
        &service,
        "create function slow() returns trigger as $$ begin perform pg_sleep(0.6); return new; end; $$ language plpgsql; \
         create trigger slow before insert on refresh_tokens for each row execute function slow();",
    );
    sign_out(&sign_in(), Duration::from_millis(300));

    let first = sign_in();
    let second = refresh(&service, &first).expect(200).json();
    let (refreshed, reused) = beside(&service, &second, Duration::from_millis(300), || {
        refresh(&service, &first)
    });
    reused.refused(401, "unauthenticated");
    refreshed.expect(200);
    dead(&service, &refreshed);
    dead(&service, &reused);

    let held = access(&sign_in());
    let feed = std::thread::scope(|scope| {
        let waiting = scope.spawn(|| service.get("/v1/p/p-a/events?wait=3", Some(&held)));
        std::thread::sleep(Duration::from_millis(700));
        service
            .post("/v1/auth/revoke", Some(&held), json!({}))
            .expect(204);
        waiting.join().expect("the feed")
    });
    feed.refused(401, "unauthenticated");
}

/// A5.
#[test]
fn removal_ends_the_limited_sign_ins_and_goes_on_while_the_project_is_frozen() {
    let (service, alice, dave) = two_orgs();
    put_member(&service, &dave, "p-b", LEAD, "contributor").expect(200);
    let full = service.token(LEAD);
    let limited = joined(
        &service,
        &owners_link(&service, &alice, "p-a", LEAD, "contributor"),
    );
    put_member(&service, &alice, "p-c", LEAD, "contributor").expect(200);

    remove(&service, &alice, "p-c", LEAD).expect(204);
    assert_eq!(projects(&service, &access(&limited)), ["p-a"]);
    let invited = owners_link(&service, &alice, "p-a", CAROL, "reviewer");
    operate(&service, &["suspend", "--project", "p-a"]);
    remove(&service, &alice, "p-a", LEAD).refused(403, "suspended");
    operate(&service, &["resume", "--project", "p-a"]);
    operate(&service, &["freeze", "--project", "p-a"]);
    remove(&service, &alice, "p-a", LEAD).expect(204);
    remove(&service, &alice, "p-a", CAROL).expect(204);
    page(&service, &path_of(&service, &invited), None).expect(400);
    put_member(&service, &alice, "p-a", LEAD, "contributor").refused(503, "frozen");

    service
        .get("/v1/auth/me", Some(&access(&limited)))
        .refused(401, "unauthenticated");
    refresh(&service, &limited).refused(401, "unauthenticated");
    assert_eq!(projects(&service, &full), ["p-b"]);
}

/// A6.
#[test]
fn wrong_codes_on_links_count_against_the_inviter_across_names() {
    let (service, alice, dave) = two_orgs();
    let mut judged = Vec::new();
    for index in 0..5 {
        let project = if index % 2 == 0 { "p-a" } else { "p-c" };
        let name = format!("guess-{index}@example.org");
        let url = owners_link(&service, &alice, project, &name, "reviewer");
        for _ in 0..5 {
            judged.push(accept(&service, &url, WRONG, None).status);
        }
        remove(&service, &alice, project, &name).expect(204);
    }
    assert_eq!(judged[..20], [400; 20]);
    assert_eq!(judged[20..], [429; 5]);

    let url = owners_link(&service, &alice, "p-a", LEAD, "reviewer");
    let (device, user) = service.device_code();
    accept(&service, &url, &user, None).expect(429);
    service.poll(&device).refused(400, "authorization-pending");
    joined(
        &service,
        &owners_link(&service, &dave, "p-b", CAROL, "reviewer"),
    );
    let (_, own) = service.device_code();
    service
        .post(
            "/v1/auth/device/approve",
            Some(&alice),
            json!({"userCode": own}),
        )
        .expect(204);

    execute(
        &service,
        "update approval_failures set at = now() - interval '11 minutes'",
    );
    accept(&service, &url, &user, None).expect(200);

    put_member(&service, &dave, "p-b", ALICE, "owner").expect(200);
    let left = |name: &str| {
        let sql = format!("select count(*) from approval_failures f where f::text like '%{name}%'");
        service.admin_rows(&sql)[0].get::<_, i64>(0)
    };
    operate(&service, &["erase", "--principal", ALICE]);
    assert_eq!(left(ALICE), 0);
}

/// A7, for a browser that sends no `Sec-Fetch-Site`.
#[test]
fn an_origin_of_null_is_refused_and_the_sites_own_forms_work_without_fetch_metadata() {
    let (service, alice, _) = two_orgs();
    let cookie = web_cookie(&service, &alice);
    let url = owners_link(&service, &alice, "p-a", LEAD, "reviewer");
    let invitation = url.split_once("invitation=").expect("a token").1;
    let (device, user) = service.device_code();
    let (own_device, own) = service.device_code();
    let sign_in = web_token(&service, &alice);
    let posts = [
        (
            "/app/join",
            None,
            format!("invitation={invitation}&code={user}"),
            200,
        ),
        ("/app/approve", Some(&cookie), format!("code={own}"), 200),
        ("/app/sign-in", None, format!("token={sign_in}"), 303),
        ("/app/sign-out", Some(&cookie), String::new(), 200),
    ];
    for origin in ["null", "https://evil.example"] {
        for (path, cookie, form, _) in &posts {
            let cookie = cookie.map(String::as_str);
            browse(&service, path, &[("origin", origin)], cookie, Some(form)).expect(403);
        }
    }
    service.poll(&device).refused(400, "authorization-pending");
    service
        .poll(&own_device)
        .refused(400, "authorization-pending");

    let confirm = format!("/app/sign-in?token={sign_in}");
    for (path, cookie) in [
        (path_of(&service, &url), None),
        (confirm, None),
        ("/app/approve".to_string(), Some(cookie.as_str())),
        ("/app".to_string(), Some(cookie.as_str())),
    ] {
        let opened = page(&service, &path, cookie).expect(200);
        assert!(opened.text.contains("<form"), "{path}");
        assert_eq!(opened.headers["referrer-policy"], "strict-origin", "{path}");
    }
    for (path, cookie, form, status) in &posts {
        let own = [("origin", service.base.as_str())];
        let cookie = cookie.map(String::as_str);
        browse(&service, path, &own, cookie, Some(form)).expect(*status);
    }
}

/// Refused the way a member is: no code field, and a code typed anyway signs
/// nobody in.
#[track_caller]
fn known_here(service: &Service, url: &str) {
    let opened = page(service, &path_of(service, url), None).expect(200);
    assert!(!opened.text.contains("name=\"code\""), "{}", opened.text);
    let (device, user) = service.device_code();
    accept(service, url, &user, None).expect(403);
    service.poll(&device).refused(400, "authorization-pending");
}

/// A8.
#[test]
fn a_former_member_is_not_a_new_person_until_erased() {
    let (service, alice, dave) = two_orgs();
    let (added, invited, named) = ("added@example.org", "invited@example.org", LEAD);
    put_member(&service, &alice, "p-a", added, "contributor").expect(200);
    joined(
        &service,
        &owners_link(&service, &alice, "p-a", invited, "contributor"),
    );
    service.provision("org-1", "p-a", named);
    for name in [added, invited, named] {
        remove(&service, &alice, "p-a", name).expect(204);
        for project in ["p-a", "p-c"] {
            known_here(
                &service,
                &owners_link(&service, &alice, project, name, "owner"),
            );
        }
    }
    let elsewhere = owners_link(&service, &dave, "p-b", added, "reviewer");
    let there = access(&joined(&service, &elsewhere));
    assert_eq!(projects(&service, &there), ["p-b"]);

    let back = service.token(added);
    let url = owners_link(&service, &alice, "p-a", added, "reviewer");
    accept(&service, &url, "", Some(&web_cookie(&service, &back))).expect(200);
    assert_eq!(projects(&service, &back), ["p-a", "p-b"]);

    execute(&service, "delete from device_codes");
    put_member(&service, &alice, "p-a", BOB, "contributor").expect(200);
    for name in [BOB, invited] {
        operate(&service, &["erase", "--principal", name]);
        let url = owners_link(&service, &alice, "p-a", name, "reviewer");
        let anew = joined(&service, &url);
        assert_eq!(projects(&service, &access(&anew)), ["p-a"]);
    }
}

/// A8, for a member that the schema before it already held.
#[test]
fn a_member_from_before_the_upgrade_is_not_a_new_person_after_it() {
    let infra = common::Infra::up().expect("docker compose up --wait");
    let earlier = [
        include_str!("../migrations/0001_schema.sql"),
        include_str!("../migrations/0002_row_level_security.sql"),
        include_str!("../migrations/0003_landings.sql"),
        include_str!("../migrations/0004_records.sql"),
        include_str!("../migrations/0005_web.sql"),
        include_str!("../migrations/0006_hosted_controls.sql"),
    ];
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let (client, connection) =
            tokio_postgres::connect(&infra.admin_url(), tokio_postgres::NoTls)
                .await
                .expect("admin");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        client
            .batch_execute("create table schema_migrations (version integer primary key, applied_at timestamptz not null default now())")
            .await
            .expect("the version table");
        for (version, sql) in (1i32..).zip(earlier) {
            client.batch_execute(sql).await.expect("an earlier migration");
            client
                .execute("insert into schema_migrations (version) values ($1)", &[&version])
                .await
                .expect("recorded");
        }
        client
            .batch_execute(&format!(
                "insert into orgs (org) values ('org-1'); insert into projects (id, org) values ('p-a', 'org-1'); \
                 insert into members (org, project, principal, role) values \
                 ('org-1', 'p-a', '{ALICE}', 'owner'), ('org-1', 'p-a', '{BOB}', 'contributor'), \
                 ('org-1', 'p-a', '{CAROL}', 'contributor'); \
                 insert into grants (hash, org, project, role, created_by) values \
                 ('11111111', 'org-1', 'p-a', 'owner', '{BOB}'), ('22222222', 'org-1', 'p-a', 'owner', 'token:11111111'), \
                 ('33333333', 'org-1', 'p-a', 'ci', 'token:22222222'), ('44444444', 'org-1', 'p-a', 'owner', 'operator')"
            ))
            .await
            .expect("an earlier team");
    });
    let service = Service::on(infra);
    let alice = service.token(ALICE);
    remove(&service, &alice, "p-a", BOB).expect(204);
    operate(&service, &["gc"]);
    let grants = service.admin_rows("select root from grants");
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].get::<_, String>(0), "operator:p-a");
    known_here(
        &service,
        &owners_link(&service, &alice, "p-a", BOB, "reviewer"),
    );
    operate(&service, &["erase", "--principal", CAROL]);
    joined(
        &service,
        &owners_link(&service, &alice, "p-a", CAROL, "reviewer"),
    );
}

/// A9.
#[test]
fn one_org_cannot_use_up_a_names_limits_for_another() {
    let (service, alice, dave) = two_orgs();
    let url = owners_link(&service, &alice, "p-a", LEAD, "reviewer");
    let limited = access(&joined(&service, &url));
    let full = service.token(LEAD);
    let approve = |token: &str, code: &str| {
        service.post(
            "/v1/auth/device/approve",
            Some(token),
            json!({"userCode": code}),
        )
    };
    let web_link = |token: &str| service.post("/v1/auth/web-links", Some(token), json!({}));
    for _ in 0..5 {
        approve(&limited, WRONG).refused(400, "expired-token");
    }
    let (_, user) = service.device_code();
    approve(&limited, &user).refused(429, "slow-down");
    for _ in 0..10 {
        web_link(&limited).expect(200);
    }
    web_link(&limited).refused(429, "slow-down");

    let there = owners_link(&service, &dave, "p-b", LEAD, "reviewer");
    accept(&service, &there, WRONG, None).expect(400);
    let (_, next) = service.device_code();
    accept(&service, &there, &next, None).expect(200);
    for _ in 0..10 {
        web_link(&full).expect(200);
    }
    web_link(&full).refused(429, "slow-down");
    for _ in 0..5 {
        approve(&full, WRONG).refused(400, "expired-token");
    }
    approve(&full, &user).refused(429, "slow-down");

    let newcomer = owners_link(&service, &alice, "p-a", CAROL, "reviewer");
    for _ in 0..5 {
        accept(&service, &newcomer, WRONG, None).expect(400);
    }
    accept(&service, &newcomer, &user, None).expect(429);
    approve(&service.token(CAROL), &user).expect(204);
}

/// A12: what a holder of a name limited to one org types there never blocks the
/// links of that name in another.
#[test]
fn wrong_codes_on_an_inviters_links_in_one_org_leave_their_links_in_another_alone() {
    let (service, alice, dave) = two_orgs();
    let there = owners_link(&service, &dave, "p-b", ALICE, "owner");
    let claimed = access(&joined(&service, &there));
    assert_eq!(projects(&service, &claimed), ["p-b"]);
    let spent: Vec<String> = (0..5)
        .map(|index| {
            let name = format!("guess-{index}@example.org");
            owners_link(&service, &claimed, "p-b", &name, "reviewer")
        })
        .collect();
    for url in &spent[..4] {
        for _ in 0..5 {
            accept(&service, url, WRONG, None).expect(400);
        }
    }
    accept(&service, &spent[4], WRONG, None).expect(429);
    joined(
        &service,
        &owners_link(&service, &alice, "p-a", CAROL, "reviewer"),
    );
}

/// A13.
#[test]
fn a_sign_in_the_operator_approved_outlives_every_removal() {
    let (service, alice, dave) = two_orgs();
    let newcomer = service.token(LEAD);
    for (owner, project) in [(&alice, "p-a"), (&dave, "p-b")] {
        put_member(&service, owner, project, LEAD, "reviewer").expect(200);
        remove(&service, owner, project, LEAD).expect(204);
        assert!(projects(&service, &newcomer).is_empty());
        service
            .get(&format!("/v1/p/{project}/refs"), Some(&newcomer))
            .refused(404, "project-absent");
    }
    put_member(&service, &alice, "p-a", LEAD, "reviewer").expect(200);
    assert_eq!(projects(&service, &newcomer), ["p-a"]);
}

/// A request whose head has arrived and whose body has not.
struct Held {
    what: String,
    stream: TcpStream,
    body: Vec<u8>,
}

fn held(service: &Service, method: &str, path: &str, headers: &str, body: Vec<u8>) -> Held {
    let address = service.base.strip_prefix("http://").expect("an address");
    let mut stream = TcpStream::connect(address).expect("connects");
    let head = format!(
        "{method} {path} HTTP/1.1\r\nhost: {address}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).expect("a head");
    Held {
        what: format!("{method} {path}"),
        stream,
        body,
    }
}

fn finished(mut held: Held) -> (String, u16, String) {
    held.stream.write_all(&held.body).expect("a body");
    let mut answer = String::new();
    held.stream.read_to_string(&mut answer).expect("an answer");
    let status = answer
        .split(' ')
        .nth(1)
        .and_then(|status| status.parse().ok());
    (held.what, status.unwrap_or(0), answer)
}

fn as_bearer(token: &str) -> String {
    format!("authorization: Bearer {token}\r\n")
}

/// Every write that carries a body, held back, by one owner of `p-a`.
fn writes(service: &Service, token: &str, label: &str, branch: &str, next: &str) -> Vec<Held> {
    let send = |method: &str, path: &str, body: Vec<u8>| {
        held(
            service,
            method,
            &format!("/v1/p/p-a/{path}"),
            &as_bearer(token),
            body,
        )
    };
    let text = |body: Value| body.to_string().into_bytes();
    let fresh = blob(&format!("fresh {label}"));
    let stored = blob("stored already");
    let named = decision(&"a".repeat(64), "approved", label);
    let draft = frame(
        ObjectKind::Proposal,
        &json!({"v": 1, "base": next, "module": "m", "ops": [], "attribution": [], "disposition": "amended", "promptRefs": [], "rationale": label}),
    );
    vec![
        send(
            "PUT",
            &format!("members/{label}@example.org"),
            text(json!({"role": "owner"})),
        ),
        send(
            "PUT",
            &format!("members/{CAROL}"),
            text(json!({"role": "owner"})),
        ),
        send("POST", "tokens", text(json!({"role": "owner"}))),
        send(
            "PUT",
            "policy",
            text(json!({"policy": {"v": 1}, "retentionDays": 7})),
        ),
        send(
            "POST",
            &format!("refs/branches/{label}:cas"),
            text(json!({"expected": null, "next": next, "closure": [next]})),
        ),
        send(
            "POST",
            &format!("refs/{branch}:cas"),
            text(
                json!({"expected": next, "next": next, "closure": [next], "records": {"policy": ["absent"]}}),
            ),
        ),
        send("PUT", &format!("objects/{}", fresh.0), fresh.1),
        send("PUT", &format!("objects/{}", stored.0), stored.1),
        send("PUT", &format!("objects/{}", named.0), named.1),
        send("PUT", &format!("objects/{}", draft.0), draft.1),
    ]
}

/// Everything a write to a project can change.
fn content(service: &Service) -> String {
    let tables = [
        "members",
        "grants",
        "invitations",
        "policies",
        "refs",
        "events",
        "objects",
        "decisions",
        "decision_uploads",
        "audit",
        "device_codes",
    ];
    let sums: Vec<String> = tables
        .iter()
        .map(|table| {
            format!("select '{table}' as name, coalesce(string_agg(t::text, ';' order by t::text), '') as rows from {table} t")
        })
        .collect();
    let sql = format!(
        "select string_agg(name || ':' || rows, chr(10) order by name) from ({}) s",
        sums.join(" union all ")
    );
    service.admin_rows(&sql)[0].get(0)
}

#[track_caller]
fn all_refused(service: &Service, before: &str, requests: Vec<Held>) {
    let answered: Vec<_> = requests.into_iter().map(finished).collect();
    let let_in: Vec<_> = answered
        .iter()
        .filter(|(_, status, answer)| *status != 401 || !answer.contains("unauthenticated"))
        .map(|(what, status, _)| format!("{status} {what}"))
        .collect();
    assert!(let_in.is_empty(), "{let_in:#?}");
    assert_eq!(content(service), before);
}

/// A11, for a sign-in and a project token that end while the body is out.
#[test]
fn a_write_whose_body_comes_after_the_end_of_its_sign_in_writes_nothing() {
    let (service, alice, _) = two_orgs();
    put_member(&service, &alice, "p-a", CAROL, "reviewer").expect(200);
    let (objects, snapshot) = gen_snapshot("main", &[]);
    service.upload("p-a", &alice, &objects);
    service.upload("p-a", &alice, &[snapshot.clone(), blob("stored already")]);
    service
        .cas(
            "p-a",
            &alice,
            "branches/main",
            json!({"expected": null, "next": snapshot.0, "closure": [snapshot.0]}),
        )
        .expect(200);
    let mint = |role: &str| {
        let body = json!({ "role": role });
        let minted = service.post("/v1/p/p-a/tokens", Some(&alice), body);
        text(&minted.expect(200).json(), "token")
    };
    let usual = service.token(ALICE);
    let mut worked = Vec::new();
    for request in writes(&service, &usual, "usual", "branches/main", &snapshot.0) {
        let (what, status, answer) = finished(request);
        worked.push(status);
        assert_ne!(status, 401, "{what}: {answer}");
    }
    assert_eq!(worked, [200, 200, 200, 200, 200, 200, 201, 200, 201, 422]);
    put_member(&service, &alice, "p-a", CAROL, "reviewer").expect(200);

    let (signed_in, grant) = (service.token(ALICE), mint("owner"));
    let mut requests = writes(&service, &signed_in, "one", "branches/main", &snapshot.0);
    requests.extend(writes(
        &service,
        &grant,
        "two",
        "branches/main",
        &snapshot.0,
    ));
    for token in [&signed_in, &grant] {
        requests.push(held(
            &service,
            "POST",
            "/v1/p/p-a/objects:missing",
            &as_bearer(token),
            json!({"names": [snapshot.0]}).to_string().into_bytes(),
        ));
    }
    let (_, user) = service.device_code();
    for (path, body) in [
        (
            "/v1/p/p-a/invitations",
            json!({"principal": LEAD, "role": "owner"}),
        ),
        ("/v1/auth/device/approve", json!({ "userCode": user })),
        ("/v1/auth/web-links", json!({})),
    ] {
        requests.push(held(
            &service,
            "POST",
            path,
            &as_bearer(&signed_in),
            body.to_string().into_bytes(),
        ));
    }
    std::thread::sleep(Duration::from_millis(1500));
    for token in [&signed_in, &grant] {
        service
            .post("/v1/auth/revoke", Some(token), json!({}))
            .expect(204);
    }
    all_refused(&service, &content(&service), requests);
}

/// A11, for a membership that ends or loses the role, and a browser that signs
/// out, while the body is out.
#[test]
fn a_write_whose_body_comes_after_the_membership_ended_writes_nothing() {
    let (service, alice, dave) = two_orgs();
    let grant = |token: &str, role: &str| {
        let body = json!({ "role": role });
        let minted = service.post("/v1/p/p-a/tokens", Some(token), body);
        text(&minted.expect(200).json(), "token")
    };
    put_member(&service, &alice, "p-a", BOB, "owner").expect(200);
    put_member(&service, &alice, "p-a", LEAD, "owner").expect(200);
    let (bob, lead) = (service.token(BOB), service.token(LEAD));
    let (bobs, leads) = (grant(&bob, "ci"), grant(&lead, "owner"));
    let upload = |token: &str, label: &str| {
        let object = blob(label);
        let path = format!("/v1/p/p-a/objects/{}", object.0);
        held(&service, "PUT", &path, &as_bearer(token), object.1)
    };
    let add = |token: &str, name: &str| {
        let path = format!("/v1/p/p-a/members/{name}@example.org");
        let body = json!({"role": "owner"}).to_string().into_bytes();
        held(&service, "PUT", &path, &as_bearer(token), body)
    };
    put_member(&service, &dave, "p-b", CAROL, "reviewer").expect(200);
    let browser = web_cookie(&service, &service.token(CAROL));
    let url = owners_link(&service, &dave, "p-b", CAROL, "owner");
    let invitation = url.split_once("invitation=").expect("a link").1;
    let form_headers =
        format!("cookie: {browser}\r\ncontent-type: application/x-www-form-urlencoded\r\n");
    let (_, user) = service.device_code();
    let join = held(
        &service,
        "POST",
        "/app/join",
        &form_headers,
        format!("invitation={invitation}&code=").into_bytes(),
    );
    let approve = held(
        &service,
        "POST",
        "/app/approve",
        &form_headers,
        format!("code={user}").into_bytes(),
    );
    let requests = vec![
        upload(&bob, "bob, removed"),
        upload(&bobs, "a token of bob's, removed"),
        add(&bob, "by-bob"),
        add(&lead, "by-lead"),
        add(&leads, "by-a-token-of-leads"),
    ];
    std::thread::sleep(Duration::from_millis(1500));
    remove(&service, &alice, "p-a", BOB).expect(204);
    put_member(&service, &alice, "p-a", LEAD, "reviewer").expect(200);
    browse(&service, "/app/sign-out", &[], Some(&browser), Some("")).expect(200);
    let before = content(&service);
    all_refused(&service, &before, requests);
    assert_ne!(finished(join).1, 200);
    assert_eq!(finished(approve).1, 401);
    assert_eq!(content(&service), before);
}

/// Holds the row of `p-a` until it is told to let go.
struct HeldProject {
    client: tokio_postgres::Client,
}

impl HeldProject {
    fn hold(service: &Service) -> HeldProject {
        service.runtime.block_on(async {
            let (client, connection) =
                tokio_postgres::connect(&service.infra.admin_url(), tokio_postgres::NoTls)
                    .await
                    .expect("admin");
            tokio::spawn(async move {
                let _ = connection.await;
            });
            client
                .batch_execute("begin; select 1 from projects where id = 'p-a' for update")
                .await
                .expect("held");
            HeldProject { client }
        })
    }

    /// Returns once so many requests wait for the row, as the database shows.
    fn awaited_by(&self, service: &Service, requests: i64) {
        let sql = "select count(*) from pg_stat_activity where wait_event_type = 'Lock' \
             and (query like '%from projects%for update%' or query like '%pg_advisory_xact_lock%')";
        let until = Instant::now() + Duration::from_secs(2);
        while service.admin_rows(sql)[0].get::<_, i64>(0) < requests {
            assert!(Instant::now() < until, "nobody waited for the project");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn let_go(self, service: &Service) {
        service
            .runtime
            .block_on(self.client.batch_execute("commit"))
            .expect("let go");
    }
}

/// A11, inside the transaction: a removal that waits for the project while its
/// caller signs out removes nobody.
#[test]
fn a_write_that_waits_for_the_project_asks_again_when_it_gets_it() {
    let (service, alice, _) = two_orgs();
    put_member(&service, &alice, "p-a", BOB, "reviewer").expect(200);
    let grant = grant_of(&service, &alice, "p-a", "owner");
    for token in [&service.token(ALICE), &grant] {
        let removed = std::thread::scope(|scope| {
            let project = HeldProject::hold(&service);
            let waiting = scope.spawn(|| remove(&service, token, "p-a", BOB));
            project.awaited_by(&service, 1);
            assert_eq!(sign_out(&service, token), 204);
            project.let_go(&service);
            waiting.join().expect("the removal")
        });
        removed.refused(401, "unauthenticated");
    }
    let left = service.admin_rows(
        "select 1 from members where project = 'p-a' and principal = 'bob@example.org'",
    );
    assert_eq!(left.len(), 1);
}

/// A10.
#[test]
fn a_claimed_name_plants_no_owner_while_the_operator_names_its_own() {
    let (service, alice, _) = two_orgs();
    for (senders, round) in [1, 4, 20]
        .into_iter()
        .flat_map(|senders| (0..20).map(move |round| (senders, round)))
    {
        execute(&service, "delete from device_codes");
        let name = format!("lead-{senders}-{round}@example.org");
        let project = format!("p-new-{senders}-{round}");
        let url = owners_link(&service, &alice, "p-a", &name, "reviewer");
        let claimed = access(&joined(&service, &url));
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..senders {
                scope.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        put_member(&service, &claimed, &project, CAROL, "owner");
                    }
                });
            }
            let _stops = Stops(&stop);
            std::thread::sleep(Duration::from_millis(300));
            service.provision("org-1", &project, &name);
            std::thread::sleep(Duration::from_millis(200));
        });
        let sql = format!("select principal from members where project = '{project}'");
        let owners: Vec<String> = service
            .admin_rows(&sql)
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(owners, [name], "{senders} senders, round {round}");
        put_member(&service, &claimed, &project, CAROL, "owner").refused(401, "unauthenticated");
    }
}

/// A sign-in while others end every sign-in of the name.
fn contested(service: &Service, name: &str) -> Option<Value> {
    let (device, user) = service.device_code();
    operator(&service.infra, &["approve", &user, "--principal", name]);
    let polled = service.poll(&device);
    (polled.status == 200).then(|| polled.json())
}

fn deadlocks(service: &Service) -> i64 {
    std::thread::sleep(Duration::from_secs(2));
    let sql = "select deadlocks from pg_stat_database where datname = current_database()";
    service.admin_rows(sql)[0].get(0)
}

/// A11, the order of locks: an owner loses the role, with the grants and the
/// invitations they made, while the operator erases them.
#[test]
fn a_demotion_and_an_erasure_of_one_name_wait_for_each_other() {
    let (service, alice, _) = two_orgs();
    put_member(&service, &alice, "p-a", BOB, "owner").expect(200);
    let bob = service.token(BOB);
    service
        .post("/v1/p/p-a/tokens", Some(&bob), json!({"role": "ci"}))
        .expect(200);
    owners_link(&service, &bob, "p-a", CAROL, "reviewer");
    execute(
        &service,
        "create function slow() returns trigger as $$ begin perform pg_sleep(0.5); return null; end; $$ language plpgsql; \
         create trigger slow after delete on grants for each statement execute function slow();",
    );
    let (demoted, (erased, said)) = std::thread::scope(|scope| {
        let demoting = scope.spawn(|| put_member(&service, &alice, "p-a", BOB, "contributor"));
        std::thread::sleep(Duration::from_millis(300));
        let erased = operator(&service.infra, &["erase", "--principal", BOB]);
        (demoting.join().expect("the demotion"), erased)
    });
    assert_eq!(deadlocks(&service), 0, "{} {said}", demoted.text());
    demoted.expect(200);
    assert!(erased, "{said}");
}

/// A11, the order of locks: everything that ends, makes or uses one name's
/// sign-ins, side by side, and two owners who remove each other.
#[test]
fn ending_and_using_one_name_side_by_side_never_deadlocks() {
    let (service, _, _) = two_orgs();
    let [first, second] = ["p-a", "p-c"].map(|project| service.provision("org-1", project, ALICE));
    execute(
        &service,
        "create function apart() returns trigger as $$ begin new.source := new.device_hash; return new; end; $$ language plpgsql; \
         create trigger apart before insert on device_codes for each row execute function apart(); \
         create function late() returns trigger as $$ begin perform pg_sleep(random() * 0.01); return null; end; $$ language plpgsql; \
         create trigger late after insert or update or delete on grants for each statement execute function late(); \
         create trigger late after insert or update or delete on invitations for each statement execute function late(); \
         create trigger late after insert or update or delete on members for each statement execute function late(); \
         create trigger late after insert or update on policies for each statement execute function late();",
    );
    let (objects, snapshot) = gen_snapshot("main", &[]);
    for (grant, project) in [(&first, "p-a"), (&second, "p-c")] {
        service.upload(project, grant, &objects);
        service.upload(project, grant, std::slice::from_ref(&snapshot));
    }
    let head = snapshot.0.as_str();
    let failed = Mutex::new(Vec::new());
    let until = Instant::now() + Duration::from_secs(25);
    let running = || Instant::now() < until;
    let done = |actions: &[(&str, u16)]| {
        let worked = actions.iter().any(|(_, status)| *status < 300);
        assert!(worked, "{actions:?}");
    };
    std::thread::scope(|scope| {
        for (grant, project) in [(&first, "p-a"), (&second, "p-c")] {
            let service = &service;
            scope.spawn(move || {
                let mut seen = Vec::new();
                while running() {
                    for name in [ALICE, BOB] {
                        let added = put_member(service, grant, project, name, "owner");
                        seen.push(("add", added.status));
                    }
                    let lost = put_member(service, grant, project, BOB, "contributor");
                    seen.push(("demote", lost.status));
                    seen.push(("remove", remove(service, grant, project, BOB).status));
                }
                done(&seen);
            });
        }
        for (name, other, project) in [(ALICE, BOB, "p-a"), (BOB, ALICE, "p-c")] {
            let service = &service;
            scope.spawn(move || {
                while running() {
                    let Some(tokens) = contested(service, name) else {
                        continue;
                    };
                    let held = access(&tokens);
                    remove(service, &held, project, other);
                    let body = json!({"principal": CAROL, "role": "reviewer"});
                    service.post(&format!("/v1/p/{project}/invitations"), Some(&held), body);
                    refresh(service, &tokens);
                    service.post("/v1/auth/revoke", Some(&held), json!({}));
                }
            });
        }
        scope.spawn(|| {
            while running() {
                for project in ["p-a", "p-c"] {
                    let named = ["--org", "org-1", "--project", project, "--owner", BOB];
                    let args = [&["provision"], named.as_slice()].concat();
                    let (ok, said) = operator(&service.infra, &args);
                    if !ok {
                        failed.lock().expect("the failures").push(said);
                    }
                }
            }
        });
        scope.spawn(|| {
            while running() {
                let (ok, said) = operator(&service.infra, &["erase", "--principal", BOB]);
                if !ok {
                    failed.lock().expect("the failures").push(said);
                }
            }
        });
        for lane in 0..2 {
            let service = &service;
            scope.spawn(move || {
                let mut round = 0;
                while running() {
                    round += 1;
                    let Some(tokens) = contested(service, BOB) else {
                        continue;
                    };
                    let held = access(&tokens);
                    for project in ["p-a", "p-c"] {
                        let minted = service.post(
                            &format!("/v1/p/{project}/tokens"),
                            Some(&held),
                            json!({"role": "owner"}),
                        );
                        let grant = minted.json()["token"].as_str().map(str::to_string);
                        for token in [Some(&held), grant.as_ref()].into_iter().flatten() {
                            service.put_json(
                                &format!("/v1/p/{project}/policy"),
                                token,
                                json!({"policy": {"v": 1}, "retentionDays": 1 + round % 9}),
                            );
                            let shared = blob(&format!("shared {}", round % 3));
                            service.put_object(project, token, &shared);
                            service.put_object(project, token, &blob(&format!("{lane} {round}")));
                            service.cas(
                                project,
                                token,
                                &format!("branches/{lane}-{round}-{}", &token[..8]),
                                json!({"expected": null, "next": head, "closure": [head]}),
                            );
                            put_member(service, token, project, BOB, "contributor");
                        }
                    }
                }
            });
        }
    });
    let mut failed: Vec<String> = failed.into_inner().expect("the failures");
    failed.retain(|said| !said.contains("the erasure of bob@example.org is not finished"));
    assert_eq!(deadlocks(&service), 0, "{failed:?}");
    assert!(failed.is_empty(), "{failed:?}");
}

const MOST_EDGES: usize = 1_000;

/// The server refuses a caller before it reads the body, and may close the
/// connection while a long one is still being sent. So such uploads go over
/// connections of their own, which nothing else uses.
const HUNG_UP: u16 = 0;

/// An event that names `edges` other objects.
fn wide(label: &str, edges: usize) -> Obj {
    let parents: Vec<String> = (1..edges).map(|i| format!("{i:064x}")).collect();
    frame(
        ObjectKind::Event,
        &json!({"content": sha256_hex(label.as_bytes()), "parents": parents}),
    )
}

/// A proposal nobody approved, whose refusal is an audit row and nothing else.
fn draft(label: &str) -> Obj {
    frame(
        ObjectKind::Proposal,
        &json!({"v": 1, "base": "a".repeat(64), "module": "m", "ops": [], "attribution": [], "disposition": "amended", "promptRefs": [], "rationale": label}),
    )
}

/// Runs what ends somebody's access while others keep sending, each lane one
/// request after the other without a pause, and answers both.
fn ending_beside_senders(
    lanes: &[&(dyn Fn(usize) -> u16 + Sync)],
    ending: impl FnOnce() -> Vec<(&'static str, u16)>,
) -> (Vec<(&'static str, u16)>, Vec<u16>) {
    let stop = AtomicBool::new(false);
    let sent = Mutex::new(Vec::new());
    let ended = std::thread::scope(|scope| {
        for (lane, send) in lanes.iter().enumerate() {
            let (stop, sent) = (&stop, &sent);
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(lane as u64 * 60));
                let mut turn = lane;
                while !stop.load(Ordering::Relaxed) {
                    turn += 100;
                    let status = send(turn);
                    sent.lock().expect("what was sent").push(status);
                }
            });
        }
        let started = Instant::now();
        let answered = || sent.lock().expect("what was sent").len();
        while answered() < 2 * lanes.len() && started.elapsed() < Duration::from_secs(15) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _stops = Stops(&stop);
        ending()
    });
    (ended, sent.into_inner().expect("what was sent"))
}

fn grant_of(service: &Service, owner: &str, project: &str, role: &str) -> String {
    let path = format!("/v1/p/{project}/tokens");
    let minted = service.post(&path, Some(owner), json!({"role": role}));
    text(&minted.expect(200).json(), "token")
}

fn sign_out(service: &Service, token: &str) -> u16 {
    service
        .post("/v1/auth/revoke", Some(token), json!({}))
        .status
}

/// A14, on the largest objects there are: every ending works on its first try.
#[test]
fn a_sender_of_the_largest_uploads_is_cut_off_at_once() {
    let (service, alice, dave) = two_orgs();
    put_member(&service, &alice, "p-a", BOB, "contributor").expect(200);
    put_member(&service, &dave, "p-b", BOB, "contributor").expect(200);
    let (bob, other) = (service.token(BOB), service.token(BOB));
    let ci = grant_of(&service, &alice, "p-a", "ci");
    let own = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .expect("a client");
    let send = |project: &str, token: &str, turn: usize| {
        let (name, bytes) = wide(&format!("{project} {token} {turn}"), MOST_EDGES);
        let url = format!("{}/v1/p/{project}/objects/{name}", service.base);
        let request = own.put(url).bearer_auth(token).body(bytes);
        let reply = service.runtime.block_on(request.send());
        reply.map_or(HUNG_UP, |reply| reply.status().as_u16())
    };
    let to_a = |turn: usize| send("p-a", &bob, turn);
    let to_b = |turn: usize| send("p-b", &bob, turn);
    let with_token = |turn: usize| send("p-a", &ci, turn);
    let (ended, sent) = ending_beside_senders(
        &[&to_a, &to_b, &with_token, &to_a, &to_b, &with_token],
        || {
            vec![
                ("token", sign_out(&service, &ci)),
                ("other terminal", sign_out(&service, &other)),
                ("removal", remove(&service, &alice, "p-a", BOB).status),
                (
                    "demotion",
                    put_member(&service, &dave, "p-b", BOB, "reviewer").status,
                ),
                ("sign-out", sign_out(&service, &bob)),
            ]
        },
    );
    let wanted = [
        ("token", 204),
        ("other terminal", 204),
        ("removal", 204),
        ("demotion", 200),
        ("sign-out", 204),
    ];
    assert_eq!(ended, wanted, "{sent:?}");
    assert!(sent.contains(&201), "{sent:?}");
}

/// A14: writes that overlap without a gap, each short, do not make an ending
/// wait for one after the other.
#[test]
fn overlapping_writes_of_one_name_do_not_hold_off_an_ending() {
    let (service, alice, _) = two_orgs();
    put_member(&service, &alice, "p-a", BOB, "contributor").expect(200);
    let bob = service.token(BOB);
    let ci = grant_of(&service, &alice, "p-a", "ci");
    execute(
        &service,
        "create function slow() returns trigger as $$ begin perform pg_sleep(0.6); return new; end; $$ language plpgsql; \
         create trigger slow before insert on audit for each row when (new.action = 'ingress.refused') execute function slow();",
    );
    let send = |token: &str, turn: usize| {
        service
            .put_object("p-a", token, &draft(&turn.to_string()))
            .status
    };
    let person = |turn: usize| send(&bob, turn);
    let token = |turn: usize| send(&ci, turn);
    let (ended, sent) = ending_beside_senders(
        &[
            &person, &token, &person, &token, &person, &token, &person, &token, &person, &token,
            &person, &token,
        ],
        || {
            vec![
                ("token", sign_out(&service, &ci)),
                ("removal", remove(&service, &alice, "p-a", BOB).status),
                ("sign-out", sign_out(&service, &bob)),
            ]
        },
    );
    let wanted = [("token", 204), ("removal", 204), ("sign-out", 204)];
    assert_eq!(ended, wanted, "{sent:?}");
    assert!(sent.contains(&422), "{sent:?}");
}

/// A14, for the row of a project, which a removal needs too: moves whose
/// judging takes longer than they may hold it.
#[test]
fn moves_without_a_pause_do_not_hold_off_a_removal() {
    let (service, alice, _) = two_orgs();
    put_member(&service, &alice, "p-a", BOB, "contributor").expect(200);
    let bob = service.token(BOB);
    let root = "e".repeat(64);
    execute(
        &service,
        &format!(
            "alter table objects disable trigger objects_stored_bytes; \
             insert into objects (org, project, hash, kind, size, uploaded_by) \
             select 'org-1', 'p-a', case n when 0 then '{root}' else lpad(to_hex(n), 64, '0') end, 'event', 0, 'b' from generate_series(0, 400000) n; \
             insert into edges (org, project, src, dst, role, promisable) \
             select 'org-1', 'p-a', '{root}', lpad(to_hex(n), 64, '0'), 'event-parent', false from generate_series(1, 400000) n; \
             alter table objects enable trigger objects_stored_bytes; analyze objects; analyze edges;"
        ),
    );
    let moves: &(dyn Fn(usize) -> u16 + Sync) = &|turn| {
        let body = json!({"expected": null, "next": root, "closure": [root]});
        service
            .cas("p-a", &bob, &format!("branches/{turn}"), body)
            .status
    };
    let (ended, sent) = ending_beside_senders(&[moves; 8], || {
        vec![
            ("removal", remove(&service, &alice, "p-a", BOB).status),
            ("sign-out", sign_out(&service, &bob)),
        ]
    });
    assert_eq!(ended, [("removal", 204), ("sign-out", 204)], "{sent:?}");
}

/// A14: what somebody made before does not delay their end either.
#[test]
fn a_long_chain_of_tokens_does_not_keep_its_maker_in() {
    let (service, alice, _) = two_orgs();
    for role in ["contributor", "nothing"] {
        put_member(&service, &alice, "p-a", BOB, "owner").expect(200);
        execute(
            &service,
            &format!(
                "insert into grant_standings (org, project, root) values ('org-1', 'p-a', '{BOB}'); \
                 insert into grants (hash, org, project, role, root, standing, created_by) \
                 select left(md5(s.id || ' ' || n), 8) || repeat('c', 56), 'org-1', 'p-a', 'owner', '{BOB}', s.id, \
                 case n when 1 then '{BOB}' else 'token:' || left(md5(s.id || ' ' || (n - 1)), 8) end \
                 from generate_series(1, 3000) n, grant_standings s where s.root = '{BOB}'; analyze grants"
            ),
        );
        if role == "contributor" {
            put_member(&service, &alice, "p-a", BOB, role).expect(200);
        } else {
            remove(&service, &alice, "p-a", BOB).expect(204);
        }
        let left = "select 1 from grants join grant_standings s on s.id = standing where created_by <> 'operator'";
        assert_eq!(service.admin_rows(left).len(), 0);
    }
}

/// Holds a row somebody else needs, for as long as `seconds`.
fn held_row<'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    service: &'scope Service,
    row: &str,
    seconds: u32,
) -> std::thread::ScopedJoinHandle<'scope, ()> {
    let sql = format!("begin; {row} for update; select pg_sleep({seconds}); commit");
    let holding = scope.spawn(move || execute(service, &sql));
    std::thread::sleep(Duration::from_millis(600));
    holding
}

/// A25 (e): the row of the name is held, which nothing needs that names an owner
/// or ends somebody's access.
#[test]
fn the_operator_does_not_wait_for_a_name() {
    let (service, alice, _) = two_orgs();
    put_member(&service, &alice, "p-a", BOB, "contributor").expect(200);
    let bob = service.token(BOB);
    let bobs = format!("select 1 from principals where id = '{BOB}'");
    let provision = [
        "provision",
        "--org",
        "org-1",
        "--project",
        "p-a",
        "--owner",
        BOB,
    ];
    std::thread::scope(|scope| {
        let holding = held_row(scope, &service, &bobs, 8);
        operate(&service, &provision);
        assert_eq!(refs(&service, &bob, "p-a"), 200);
        let erasing = scope.spawn(|| operator(&service.infra, &["erase", "--principal", BOB]));
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(refs(&service, &bob, "p-a"), 401);
        assert!(!holding.is_finished(), "they waited for the name");
        let (ok, said) = erasing.join().expect("the command");
        assert!(ok, "{said}");
    });
}

/// A16. This name has the 32-bit `hashtext` of `erasures:`, the key an erasure
/// took first and every other transaction would take after a project's row.
#[test]
fn a_name_made_to_equal_a_fixed_key_deadlocks_nobody() {
    let (service, alice, _) = two_orgs();
    let url = owners_link(&service, &alice, "p-a", "q1y14kjq", "reviewer");
    let open: &(dyn Fn(usize) -> u16 + Sync) = &|_| accept(&service, &url, "", None).status;
    let (erased, _) = ending_beside_senders(&[open; 12], || {
        (0..8)
            .map(|turn| {
                let name = format!("leaver-{turn}@example.org");
                put_member(&service, &alice, "p-a", &name, "reviewer").expect(200);
                let (ok, _) = operator(&service.infra, &["erase", "--principal", &name]);
                ("erased", u16::from(ok))
            })
            .collect()
    });
    assert_eq!(deadlocks(&service), 0, "{erased:?}");
    assert_eq!(erased, [("erased", 1); 8]);
}

/// Two names whose locks have one number, found by trying.
fn twins() -> (String, String) {
    let mut seen = HashMap::new();
    (0..)
        .find_map(|turn: u32| {
            let name = format!("n{turn}@example.org");
            let number = sha256_hex(name.as_bytes())[..8].to_string();
            seen.insert(number, name.clone()).map(|twin| (twin, name))
        })
        .expect("two of them")
}

/// A16, the other half: names that share a number wait for each other.
#[test]
fn two_names_that_share_a_number_never_deadlock() {
    let (service, alice, _) = two_orgs();
    let (first, second) = twins();
    for (project, name) in [
        ("p-a", &first),
        ("p-a", &second),
        ("p-c", &first),
        ("p-c", &second),
    ] {
        put_member(&service, &alice, project, name, "owner").expect(200);
    }
    let until = Instant::now() + Duration::from_secs(8);
    std::thread::scope(|scope| {
        for (mine, theirs, project) in [(&first, &second, "p-a"), (&second, &first, "p-c")] {
            let service = &service;
            scope.spawn(move || {
                let held = service.token(mine);
                let grant = grant_of(service, &held, project, "owner");
                while Instant::now() < until {
                    for token in [&held, &grant] {
                        put_member(service, token, project, theirs, "owner").expect(200);
                    }
                }
            });
        }
    });
    assert_eq!(deadlocks(&service), 0);
}

/// Copies one row of a table so many times, under keys of their own and without
/// the checks of its triggers, which would take minutes.
fn copies(service: &Service, table: &str, keys: &[&str], which: &str, rows: usize) {
    let columns: Vec<String> = service
        .admin_rows(&format!(
            "select column_name::text from information_schema.columns where table_name = '{table}' and is_generated = 'NEVER'"
        ))
        .iter()
        .map(|row| row.get(0))
        .collect();
    let values: Vec<String> = columns
        .iter()
        .map(|column| match keys.contains(&column.as_str()) {
            true => format!("left(one.{column}, 8) || lpad(n::text, 56, '0')"),
            false => format!("one.{column}"),
        })
        .collect();
    execute(
        service,
        &format!(
            "alter table {table} set unlogged; set session_replication_role = replica; insert into {table} ({}) select {} from (select * from {table} where {which} limit 1) one, generate_series(1, {rows}) n; analyze {table}",
            columns.join(", "),
            values.join(", ")
        ),
    );
}

/// What one person holds in `p-a`, by every way there is to act.
struct Holder {
    name: String,
    tokens: Value,
    used: Value,
    cookie: String,
    link: String,
    device: String,
    grant: String,
}

impl Holder {
    fn of(service: &Service, alice: &str, name: &str) -> Holder {
        let used = joined(service, &owners_link(service, alice, "p-a", name, "owner"));
        let tokens = refresh(service, &used).expect(200).json();
        let token = access(&tokens);
        let (device, user) = service.device_code();
        service
            .post(
                "/v1/auth/device/approve",
                Some(&token),
                json!({"userCode": user}),
            )
            .expect(204);
        Holder {
            name: name.to_string(),
            cookie: web_cookie(service, &token),
            link: web_token(service, &token),
            grant: grant_of(service, &token, "p-a", "owner"),
            used,
            tokens,
            device,
        }
    }

    /// Makes as many rows of these kinds as nobody makes in good faith.
    fn made_much(&self, service: &Service, tables: &[&str]) {
        let theirs = format!("principal = '{}'", self.name);
        let one_chain =
            format!("{theirs} and chain = (select chain from web_sessions where {theirs} limit 1)");
        let kinds = [
            (
                "refresh_tokens",
                vec!["hash"],
                format!("{one_chain} and used"),
            ),
            ("sessions", vec!["hash"], one_chain),
            ("web_links", vec!["hash"], theirs.clone()),
            ("web_sessions", vec!["hash"], theirs.clone()),
            (
                "device_codes",
                vec!["device_hash", "user_hash"],
                format!("{theirs} and not consumed"),
            ),
            ("grants", vec!["hash"], format!("root = '{}'", self.name)),
        ];
        std::thread::scope(|scope| {
            for (table, keys, which) in kinds.iter().filter(|kind| tables.contains(&kind.0)) {
                scope.spawn(move || copies(service, table, keys, which, 600_000));
            }
        });
    }

    /// Tries one way to act and says whether it still does something.
    fn acts(&self, service: &Service, way: &str) -> bool {
        match way {
            "session" => refs(service, &access(&self.tokens), "p-a") == 200,
            "me" => {
                service
                    .get("/v1/auth/me", Some(&access(&self.tokens)))
                    .status
                    == 200
            }
            "write" => {
                let token = access(&self.tokens);
                put_member(service, &token, "p-a", CAROL, "reviewer").status == 200
            }
            "refresh" => refresh(service, &self.tokens).status == 200,
            "web session" => page(service, "/app", Some(&self.cookie)).status == 200,
            "web link" => {
                let form = format!("token={}", self.link);
                browse(service, "/app/sign-in", &[], None, Some(&form)).status == 303
            }
            "device code" => service.poll(&self.device).status == 200,
            "grant" => refs(service, &self.grant, "p-a") == 200,
            "grant write" => {
                put_member(service, &self.grant, "p-a", CAROL, "reviewer").status == 200
            }
            other => panic!("no such way: {other}"),
        }
    }
}

const SIGN_INS: [&str; 5] = [
    "refresh_tokens",
    "sessions",
    "web_links",
    "web_sessions",
    "device_codes",
];

const WAYS: [&str; 9] = [
    "session",
    "me",
    "write",
    "web session",
    "grant",
    "grant write",
    "web link",
    "device code",
    "refresh",
];

/// Does an ending and asks that its first try was enough, by its time.
#[track_caller]
fn at_once(what: &str, status: u16, ending: impl FnOnce() -> u16) {
    let started = Instant::now();
    let answered = ending();
    let took = started.elapsed();
    println!("{what}: {answered} after {took:?}");
    assert_eq!(answered, status, "{what} after {took:?}");
    assert!(took < Duration::from_millis(900), "{what} took {took:?}");
}

#[track_caller]
fn all_over(service: &Service, holder: &Holder, ways: &[&str]) {
    for way in ways {
        assert!(!holder.acts(service, way), "{way} still acts");
    }
}

/// A18, for what ends in a project.
#[test]
fn a_member_who_made_much_is_revoked_demoted_and_removed_at_once() {
    let (service, alice, _) = two_orgs();
    let bob = Holder::of(&service, &alice, BOB);
    let other = grant_of(&service, &access(&bob.tokens), "p-a", "owner");
    bob.made_much(&service, &[&SIGN_INS[..], &["grants"]].concat());
    at_once("revocation", 204, || sign_out(&service, &other));
    assert_eq!(refs(&service, &other, "p-a"), 401);
    assert!(bob.acts(&service, "grant") && bob.acts(&service, "session"));
    at_once("demotion", 200, || {
        put_member(&service, &alice, "p-a", BOB, "reviewer").status
    });
    all_over(&service, &bob, &["grant", "grant write", "write"]);
    assert!(bob.acts(&service, "session"));
    at_once("removal", 204, || {
        remove(&service, &alice, "p-a", BOB).status
    });
    all_over(&service, &bob, &WAYS);
    put_member(&service, &alice, "p-a", BOB, "owner").expect(200);
    all_over(&service, &bob, &WAYS);
}

/// A18, for the chain itself.
#[test]
fn a_chain_with_many_tokens_ends_at_once() {
    let (service, alice, _) = two_orgs();
    for (name, ending, made) in [
        (BOB, "sign-out", &SIGN_INS[..4]),
        (LEAD, "reuse", &SIGN_INS[..2]),
    ] {
        let holder = Holder::of(&service, &alice, name);
        holder.made_much(&service, made);
        if ending == "sign-out" {
            at_once("the end of a web session", 200, || {
                browse(
                    &service,
                    "/app/sign-out",
                    &[],
                    Some(&holder.cookie),
                    Some(""),
                )
                .status
            });
            assert!(!holder.acts(&service, "web session") && holder.acts(&service, "session"));
            at_once(ending, 204, || sign_out(&service, &access(&holder.tokens)));
        } else {
            at_once(ending, 401, || refresh(&service, &holder.used).status);
        }
        all_over(
            &service,
            &holder,
            &[
                "session",
                "me",
                "write",
                "web session",
                "web link",
                "refresh",
            ],
        );
    }
}

/// A18, for the operator.
#[test]
fn the_operator_names_an_owner_at_once_whatever_a_claimant_made() {
    let (service, alice, _) = two_orgs();
    let claimant = Holder::of(&service, &alice, LEAD);
    claimant.made_much(&service, &SIGN_INS);
    let timed = |project: &str, owner: &str| {
        let started = Instant::now();
        service.provision("org-1", project, owner);
        started.elapsed()
    };
    let (plain, laden) = (timed("p-e", CAROL), timed("p-d", LEAD));
    println!("provision: {plain:?} for nobody known, {laden:?} for the claimant");
    assert!(laden < plain + Duration::from_millis(900), "a second try");
    all_over(
        &service,
        &claimant,
        &[
            "session",
            "me",
            "write",
            "web session",
            "web link",
            "device code",
            "refresh",
        ],
    );
}

/// A18 and A13: every ending against every way to act, before and after a `gc`
/// and after the person is a member again.
#[test]
fn every_ending_ends_what_it_ends_for_good_and_nothing_else() {
    let (service, alice, _) = two_orgs();
    let chain = [
        "session",
        "me",
        "write",
        "web session",
        "web link",
        "refresh",
    ];
    let sign_ins = [&chain[..], &["device code"]].concat();
    let everything = WAYS.to_vec();
    let owning = vec!["write", "grant", "grant write"];
    for (turn, (ending, ended)) in [
        ("sign-out", chain.to_vec()),
        ("reuse", chain.to_vec()),
        ("browser sign-out", vec!["web session"]),
        ("revocation", vec!["grant", "grant write"]),
        ("demotion", owning),
        ("removal", everything.clone()),
        ("provision", sign_ins),
        ("erase", everything),
    ]
    .into_iter()
    .enumerate()
    {
        execute(&service, "delete from device_codes");
        let name = format!("person-{turn}@example.org");
        let theirs = Holder::of(&service, &alice, &name);
        let approved = service.sign_in(&name);
        let vouched = web_cookie(&service, &access(&approved));
        let end = || match ending {
            "sign-out" => sign_out(&service, &access(&theirs.tokens)),
            "reuse" => refresh(&service, &theirs.used).status,
            "browser sign-out" => {
                browse(
                    &service,
                    "/app/sign-out",
                    &[],
                    Some(&theirs.cookie),
                    Some(""),
                )
                .status
            }
            "revocation" => sign_out(&service, &theirs.grant),
            "demotion" => put_member(&service, &alice, "p-a", &name, "reviewer").status,
            "removal" => remove(&service, &alice, "p-a", &name).status,
            "provision" => u16::from(service.provision("org-1", "p-a", &name).is_empty()),
            _ => u16::from(!operator(&service.infra, &["erase", "--principal", &name]).0),
        };
        let write = |token: &str| {
            let path = format!("late-{turn}@example.org");
            put_member(&service, token, "p-a", &path, "reviewer").status
        };
        let (session, grant) = (access(&theirs.tokens), theirs.grant.clone());
        let late = match ending {
            "sign-out" | "reuse" => Some((true, vec![&session])),
            "revocation" => Some((true, vec![&grant])),
            "demotion" | "removal" => Some((false, vec![&session, &grant])),
            _ => None,
        };
        let answered = match late {
            None => end(),
            Some((write_first, tokens)) => std::thread::scope(|scope| {
                let project = HeldProject::hold(&service);
                let start = || {
                    tokens
                        .iter()
                        .map(|token| scope.spawn(|| write(token)))
                        .collect::<Vec<_>>()
                };
                let waiting = tokens.len() as i64;
                let (writes, answered) = if write_first {
                    let writes = start();
                    project.awaited_by(&service, waiting);
                    let answered = end();
                    project.let_go(&service);
                    (writes, answered)
                } else {
                    let going = scope.spawn(end);
                    project.awaited_by(&service, 1);
                    let writes = start();
                    project.awaited_by(&service, 1 + waiting);
                    project.let_go(&service);
                    (writes, going.join().expect("the ending"))
                };
                for write in writes {
                    assert_eq!(write.join().expect("a write"), 401, "{ending}");
                }
                answered
            }),
        };
        assert!(
            [0, 200, 204, 303, 401].contains(&answered),
            "{ending}: {answered}"
        );
        for way in WAYS {
            assert_eq!(
                theirs.acts(&service, way),
                !ended.contains(&way),
                "{ending}: {way}"
            );
        }
        let lives = ending != "erase";
        let stays = |when: &str| {
            let me = service.get("/v1/auth/me", Some(&access(&approved))).status;
            assert_eq!(
                me == 200,
                lives,
                "{ending}, {when}: what the operator approved"
            );
            let home = page(&service, "/app", Some(&vouched)).status;
            assert_eq!(home == 200, lives, "{ending}, {when}: its browser");
        };
        stays("at once");
        for again in [false, true] {
            if again {
                put_member(&service, &alice, "p-a", &name, "owner").expect(200);
            } else {
                operate(&service, &["gc"]);
            }
            for way in &ended {
                if !(again && ending == "demotion" && *way == "write") {
                    assert!(
                        !theirs.acts(&service, way),
                        "{ending}, again {again}: {way}"
                    );
                }
            }
            for way in ["session", "web session", "grant"] {
                if !ended.contains(&way) {
                    assert!(
                        theirs.acts(&service, way),
                        "{ending}, again {again}: {way} is gone"
                    );
                }
            }
            stays("later");
        }
        if lives {
            assert_eq!(refresh(&service, &approved).status, 200, "{ending}");
            let anew = service.token(&name);
            assert_eq!(projects(&service, &anew), ["p-a"], "{ending}");
        }
    }
    operate(&service, &["gc"]);
    let kept = service.admin_rows(
        "select (select count(*) from sessions t where not exists (select 1 from chains c where c.chain = t.chain)) \
         + (select count(*) from chains t where not exists (select 1 from standings s where s.id = t.standing)) \
         + (select count(*) from grants t where not exists (select 1 from grant_standings s where s.id = t.standing))",
    );
    assert_eq!(kept[0].get::<_, i64>(0), 0);
}

/// A19, for refresh tokens.
#[test]
fn a_chain_knows_its_last_hundred_used_tokens() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let mut all = vec![service.sign_in(ALICE)];
    for _ in 0..101 {
        let next = refresh(&service, all.last().expect("one"))
            .expect(200)
            .json();
        all.push(next);
    }
    let used = service.admin_rows("select count(*) from refresh_tokens where used");
    assert_eq!(used[0].get::<_, i64>(0), 100);
    let newest = all.last().expect("the newest");
    refresh(&service, &all[0]).refused(401, "unauthenticated");
    assert_eq!(refs(&service, &access(newest), "p-a"), 200);
    refresh(&service, &all[1]).refused(401, "unauthenticated");
    assert_eq!(refs(&service, &access(newest), "p-a"), 401);
    refresh(&service, newest).refused(401, "unauthenticated");
}

/// A19, for project tokens.
#[test]
fn a_project_holds_a_thousand_live_tokens() {
    let (service, alice, _) = two_orgs();
    let mint = |project: &str| {
        let path = format!("/v1/p/{project}/tokens");
        service.post(&path, Some(&alice), json!({"role": "ci"}))
    };
    let first = grant_of(&service, &alice, "p-a", "ci");
    let which = format!("hash = '{}'", sha256_hex(first.as_bytes()));
    copies(&service, "grants", &["hash"], &which, 1500);
    execute(
        &service,
        &format!(
            "update grants set expires_at = now() - interval '1 minute' where ctid = any (array( \
             select ctid from grants where project = 'p-a' and created_by <> 'operator' and not ({which}) limit 503))"
        ),
    );
    mint("p-a").expect(200);
    let refused = mint("p-a").refused(413, "resource-limit");
    assert!(refused["detail"]
        .as_str()
        .expect("detail")
        .contains("1000 live tokens"));
    mint("p-c").expect(200);
    service.provision("org-1", "p-a", BOB);
    assert_eq!(sign_out(&service, &first), 204);
    mint("p-a").refused(413, "resource-limit");
    execute(
        &service,
        "update grants set expires_at = now() where project = 'p-a' and created_by <> 'operator'",
    );
    mint("p-a").expect(200);
}

/// A20: what does not spend a link does not take the name it carries.
#[test]
fn opening_a_link_does_not_wait_for_the_name_it_carries() {
    let (service, alice, dave) = two_orgs();
    let new = owners_link(&service, &dave, "p-b", ALICE, "reviewer");
    put_member(&service, &alice, "p-c", BOB, "reviewer").expect(200);
    let known = owners_link(&service, &alice, "p-a", BOB, "reviewer");
    let mut names = String::from("begin; ");
    for name in [ALICE, BOB] {
        let number = u32::from_str_radix(&sha256_hex(name.as_bytes())[..8], 16).expect("a number");
        names += &format!("select pg_advisory_xact_lock(3, {}); ", number as i32);
    }
    let (device, user) = service.device_code();
    std::thread::scope(|scope| {
        let holding =
            scope.spawn(|| execute(&service, &format!("{names} select pg_sleep(6); commit")));
        std::thread::sleep(Duration::from_millis(600));
        accept(&service, &new, "", None).expect(400);
        accept(&service, &known, &user, None).expect(403);
        for _ in 0..5 {
            accept(&service, &new, WRONG, None).expect(400);
        }
        accept(&service, &new, WRONG, None).expect(429);
        assert!(!holding.is_finished(), "they waited for the name");
    });
    service.poll(&device).refused(400, "authorization-pending");
}

/// As the verifier's T1 has it: the member keeps their own name busy, and a
/// friend elsewhere opens links that carry the name of the owner. Once with the
/// owner's name before the member's and once after it.
#[test]
fn two_busy_names_do_not_hold_off_an_ending() {
    for (owner, member) in [(ALICE, BOB), (BOB, ALICE)] {
        an_ending_beside_two_busy_names(owner, member);
    }
}

fn an_ending_beside_two_busy_names(owner: &str, member: &str) {
    let service = &Service::start();
    service.provision("org-1", "p-a", owner);
    service.provision("org-2", "p-b", DAVE);
    let (alice, dave) = (service.token(owner), service.token(DAVE));
    let links: Vec<String> = (0..6)
        .map(|turn| {
            let project = format!("p-x{turn}");
            service.provision("org-2", &project, DAVE);
            owners_link(service, &dave, &project, owner, "reviewer")
        })
        .collect();
    put_member(service, &alice, "p-a", member, "contributor").expect(200);
    let bob = service.token(member);
    let known: Vec<Obj> = (0..6).map(|turn| blob(&format!("known {turn}"))).collect();
    service.upload("p-a", &bob, &known);
    let stop = AtomicBool::new(false);
    let answers = std::thread::scope(|scope| {
        for lane in 0..8 {
            let (bob, known, stop) = (&bob, &known, &stop);
            scope.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    service.put_object("p-a", bob, &known[lane % 6]);
                }
            });
        }
        for lane in 0..14 {
            let (links, stop) = (&links, &stop);
            scope.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    accept(service, &links[lane % 6], "", None);
                }
            });
        }
        let _stops = Stops(&stop);
        std::thread::sleep(Duration::from_secs(2));
        let mut answers: Vec<u16> = (0..20)
            .map(|turn| {
                let role = ["reviewer", "contributor"][turn % 2];
                put_member(service, &alice, "p-a", member, role).status
            })
            .collect();
        answers.push(remove(service, &alice, "p-a", member).status);
        answers
    });
    assert_eq!(answers, [vec![200; 20], vec![204]].concat());
    assert_eq!(deadlocks(service), 0);
}

/// A21.
#[test]
fn provision_tries_again_when_its_own_time_runs_out() {
    let (service, _, _) = two_orgs();
    let slow = |times: &str| {
        execute(
            &service,
            &format!(
                "drop trigger if exists slow on audit; drop sequence if exists slowed; create sequence slowed; \
                 create or replace function slow() returns trigger as $$ begin \
                 if nextval('slowed') <= {times} then perform pg_sleep(1.3); end if; return new; end; $$ language plpgsql; \
                 create trigger slow before insert on audit for each row execute function slow();"
            ),
        );
    };
    let command = [
        "provision",
        "--org",
        "org-1",
        "--project",
        "p-d",
        "--owner",
        BOB,
    ];
    let made = "select concat_ws(' ', (select count(*) from projects where id = 'p-d'), \
        (select count(*) from members where project = 'p-d'), (select count(*) from grants where project = 'p-d'), \
        (select count(*) from audit where project = 'p-d'))";
    let made = || -> String { service.admin_rows(made)[0].get(0) };
    slow("1000");
    let (ok, said) = operator(&service.infra, &command);
    assert!(
        !ok && said.contains("gave up after 10 tries") && said.contains("900 milliseconds"),
        "{said}"
    );
    assert_eq!(made(), "0 0 0 0");
    slow("2");
    operate(&service, &command);
    assert_eq!(made(), "1 1 1 1");
}
