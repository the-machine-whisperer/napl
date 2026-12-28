#![cfg(feature = "it")]

mod common;

use common::service::*;
use reqwest::header::HeaderMap;
use serde_json::{json, Value};
use std::time::Duration;

const LEAD: &str = "lead@example.org";
const WRONG: &str = "BBBB-BBBB";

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
        "create function slow() returns trigger as $$ begin perform pg_sleep(1.2); return new; end; $$ language plpgsql; \
         create trigger slow before insert on audit for each row when (new.action = 'member.join') execute function slow();",
    );
    let accepted = std::thread::scope(|scope| {
        let running = scope.spawn(|| accept(&service, &url, &user, None).status);
        std::thread::sleep(Duration::from_millis(500));
        service.provision("org-1", "p-d", LEAD);
        running.join().expect("accepts")
    });
    assert_eq!(accepted, 200);
    service.poll(&device).refused(400, "expired-token");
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
        "create function slow() returns trigger as $$ begin perform pg_sleep(0.8); return new; end; $$ language plpgsql; \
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
                 ('org-1', 'p-a', '{CAROL}', 'contributor')"
            ))
            .await
            .expect("an earlier team");
    });
    let service = Service::on(infra);
    let alice = service.token(ALICE);
    remove(&service, &alice, "p-a", BOB).expect(204);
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
