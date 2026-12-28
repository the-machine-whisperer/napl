#![cfg(feature = "it")]

mod common;

use common::service::*;
use napl_sync_api::s3::ObjectStore;
use reqwest::header::HeaderMap;
use serde_json::{json, Value};
use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const GIB: i64 = 1024 * 1024 * 1024;

/// A second server over the same database and bucket.
struct Instance {
    child: Child,
    base: String,
}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn instance(service: &Service, extra: &[&str]) -> Instance {
    let port = free_port();
    let mut command = Command::new(env!("CARGO_BIN_EXE_napl-sync-api"));
    command
        .args([
            "serve",
            "--listen",
            &format!("127.0.0.1:{port}"),
            "--public-url",
            &service.base,
            "--no-migrate",
        ])
        .args(extra)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    environment(&service.infra, &mut command);
    command.env_remove("SYNC_CAS_ADMIN_DATABASE_URL");
    let child = command.spawn().expect("the second server starts");
    let instance = Instance {
        child,
        base: format!("http://127.0.0.1:{port}"),
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while call(service, &instance.base, "GET", "/healthz", None, None).status != 200 {
        assert!(
            Instant::now() < deadline,
            "the second server never answered"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    instance
}

fn call(
    service: &Service,
    base: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Vec<u8>>,
) -> Reply {
    service.runtime.block_on(async {
        let method = reqwest::Method::from_bytes(method.as_bytes()).expect("a method");
        let mut request = service.http.request(method, format!("{base}{path}"));
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        if let Some(body) = body {
            request = request.body(body);
        }
        match request.send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                let bytes = response.bytes().await.unwrap_or_default().to_vec();
                Reply { status, bytes }
            }
            Err(_) => Reply {
                status: 0,
                bytes: Vec::new(),
            },
        }
    })
}

/// An operator command that must end: one a build does not know would otherwise
/// start a server and never return.
fn run_operator(service: &Service, args: &[&str]) -> (bool, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_napl-sync-api"));
    command
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    environment(&service.infra, &mut command);
    let mut child = command.spawn().expect("the binary runs");
    let deadline = Instant::now() + Duration::from_secs(20);
    while child.try_wait().expect("a status").is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return (false, format!("{args:?} did not end"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output().expect("the output");
    let stream = if output.status.success() {
        output.stdout
    } else {
        output.stderr
    };
    (
        output.status.success(),
        String::from_utf8_lossy(&stream).trim().to_string(),
    )
}

#[track_caller]
fn operate(service: &Service, args: &[&str]) -> String {
    let (ok, said) = run_operator(service, args);
    assert!(ok, "{args:?}: {said}");
    said
}

#[track_caller]
fn count(service: &Service, sql: &str) -> i64 {
    service.admin_rows(sql)[0].get(0)
}

fn audited(service: &Service, action: &str) -> Vec<String> {
    service
        .admin_rows(&format!(
            "select project from audit where action = '{action}' order by project"
        ))
        .iter()
        .map(|row| row.get(0))
        .collect()
}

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

    fn cookie(&self) -> String {
        self.headers
            .get("set-cookie")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string()
    }
}

fn browse(
    service: &Service,
    base: &str,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    site: Option<&str>,
    form: Option<String>,
) -> Page {
    service.runtime.block_on(async {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .build()
            .expect("a client");
        let method = reqwest::Method::from_bytes(method.as_bytes()).expect("a method");
        let mut request = http.request(method, format!("{base}{path}"));
        if let Some(cookie) = cookie {
            request = request.header("cookie", cookie);
        }
        if let Some(site) = site {
            request = request.header("sec-fetch-site", site);
        }
        if let Some(form) = form {
            request = request
                .header("content-type", "application/x-www-form-urlencoded")
                .body(form);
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

fn get_page(service: &Service, path: &str, cookie: Option<&str>) -> Page {
    browse(service, &service.base, "GET", path, cookie, None, None)
}

fn post_form(service: &Service, path: &str, cookie: Option<&str>, form: String) -> Page {
    browse(
        service,
        &service.base,
        "POST",
        path,
        cookie,
        None,
        Some(form),
    )
}

fn web_cookie(service: &Service, token: &str) -> String {
    let url = service
        .post("/v1/auth/web-links", Some(token), json!({}))
        .expect(200)
        .json()["url"]
        .as_str()
        .expect("url")
        .to_string();
    let link = url.split_once("token=").expect("a token").1;
    let signed = post_form(service, "/app/sign-in", None, format!("token={link}")).expect(303);
    signed
        .cookie()
        .split(';')
        .next()
        .expect("a cookie")
        .to_string()
}

fn link_token(url: &str) -> String {
    url.split_once("invitation=")
        .unwrap_or_else(|| panic!("{url} is no invitation"))
        .1
        .to_string()
}

fn link_path(service: &Service, url: &str) -> String {
    url.strip_prefix(&service.base)
        .unwrap_or_else(|| panic!("{url} is not on {}", service.base))
        .to_string()
}

fn invite(service: &Service, token: &str, project: &str, principal: &str, role: &str) -> Reply {
    service.post(
        &format!("/v1/p/{project}/invitations"),
        Some(token),
        json!({"principal": principal, "role": role}),
    )
}

#[track_caller]
fn invitation(
    service: &Service,
    token: &str,
    project: &str,
    principal: &str,
    role: &str,
) -> String {
    let reply = invite(service, token, project, principal, role)
        .expect(200)
        .json();
    assert_eq!(reply["expiresIn"], 604_800, "{reply}");
    reply["url"].as_str().expect("url").to_string()
}

fn accept(service: &Service, url: &str, code: &str, cookie: Option<&str>) -> Page {
    post_form(
        service,
        "/app/join",
        cookie,
        format!("invitation={}&code={code}", link_token(url)),
    )
}

/// What a person does: run the login, open the link, type the code.
#[track_caller]
fn join(service: &Service, url: &str) -> Value {
    let (device, user) = service.device_code();
    accept(service, url, &user, None).expect(200);
    service.poll(&device).expect(200).json()
}

fn access(tokens: &Value) -> String {
    tokens["accessToken"].as_str().expect("access").to_string()
}

fn members(service: &Service, token: &str, project: &str) -> Vec<(String, String)> {
    service
        .get(&format!("/v1/p/{project}/members"), Some(token))
        .expect(200)
        .json()["members"]
        .as_array()
        .expect("members")
        .iter()
        .map(|member| {
            (
                member["principal"].as_str().expect("principal").to_string(),
                member["role"].as_str().expect("role").to_string(),
            )
        })
        .collect()
}

fn has_member(service: &Service, project: &str, principal: &str) -> bool {
    count(
        service,
        &format!("select count(*) from members where project = '{project}' and principal = '{principal}'"),
    ) == 1
}

/// Every route that writes the data of `p-a`, each with a body that would be
/// taken if the project took writes.
fn writes(snapshot: &str, object: &Obj) -> Vec<(&'static str, String, Vec<u8>)> {
    let json = |value: Value| value.to_string().into_bytes();
    vec![
        (
            "PUT",
            format!("/v1/p/p-a/objects/{}", object.0),
            object.1.clone(),
        ),
        (
            "POST",
            "/v1/p/p-a/refs/branches/other:cas".to_string(),
            json(json!({"expected": null, "next": snapshot, "closure": [snapshot]})),
        ),
        (
            "POST",
            "/v1/p/p-a/tokens".to_string(),
            json(json!({"role": "ci"})),
        ),
        (
            "POST",
            "/v1/p/p-a/invitations".to_string(),
            json(json!({"principal": CAROL, "role": "reviewer"})),
        ),
        (
            "PUT",
            format!("/v1/p/p-a/members/{CAROL}"),
            json(json!({"role": "reviewer"})),
        ),
        (
            "PUT",
            "/v1/p/p-a/policy".to_string(),
            json(json!({"policy": {"v": 1}})),
        ),
    ]
}

fn reads(snapshot: &str) -> Vec<(&'static str, String, Vec<u8>)> {
    vec![
        ("GET", "/v1/p/p-a/refs".to_string(), Vec::new()),
        (
            "GET",
            "/v1/p/p-a/refs/branches/main".to_string(),
            Vec::new(),
        ),
        ("GET", format!("/v1/p/p-a/objects/{snapshot}"), Vec::new()),
        (
            "POST",
            "/v1/p/p-a/objects:missing".to_string(),
            json!({"names": [snapshot]}).to_string().into_bytes(),
        ),
        ("GET", "/v1/p/p-a/events?wait=0".to_string(), Vec::new()),
        ("GET", "/v1/p/p-a/members".to_string(), Vec::new()),
        ("GET", "/v1/p/p-a/policy".to_string(), Vec::new()),
    ]
}

/// A project `p-a` with an owner, a contributor and one branch.
fn seeded(service: &Service) -> (String, String) {
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    service
        .put_json(
            &format!("/v1/p/p-a/members/{BOB}"),
            &alice,
            json!({"role": "contributor"}),
        )
        .expect(200);
    let (objects, snapshot) = gen_snapshot("main", &[]);
    service.upload("p-a", &alice, &objects);
    service.upload("p-a", &alice, std::slice::from_ref(&snapshot));
    service
        .cas(
            "p-a",
            &alice,
            "branches/main",
            json!({"expected": null, "next": snapshot.0, "closure": [snapshot.0]}),
        )
        .expect(200);
    (alice, snapshot.0)
}

#[test]
fn a_freeze_stops_every_write_on_every_instance_until_the_thaw() {
    let service = Service::start();
    let (alice, snapshot) = seeded(&service);
    service.provision("org-2", "p-b", DAVE);
    let dave = service.token(DAVE);
    let second = instance(&service, &[]);
    let bases = [service.base.clone(), second.base.clone()];
    let grant = service
        .post("/v1/p/p-a/tokens", Some(&alice), json!({"role": "ci"}))
        .expect(200)
        .json();
    let grant = grant["token"].as_str().expect("a grant");
    let fresh = blob("written after the freeze");
    for base in &bases {
        call(&service, base, "GET", "/v1/p/p-a/refs", Some(&alice), None).expect(200);
    }

    operate(&service, &["freeze", "--project", "p-a"]);
    for base in &bases {
        for (method, path, body) in writes(&snapshot, &fresh) {
            let refused = call(&service, base, method, &path, Some(&alice), Some(body))
                .refused(503, "frozen");
            assert!(refused["message"].is_string(), "{method} {path}: {refused}");
        }
        for (method, path, body) in reads(&snapshot) {
            let body = (!body.is_empty()).then_some(body);
            call(&service, base, method, &path, Some(&alice), body).expect(200);
        }
    }
    assert_eq!(members(&service, &alice, "p-a").len(), 2);
    service.put_object("p-b", &dave, &fresh).expect(201);

    let signed_in = service.token(ALICE);
    let cookie = web_cookie(&service, &signed_in);
    get_page(&service, "/app/p/p-a", Some(&cookie)).expect(200);
    post_form(&service, "/app/sign-out", Some(&cookie), String::new()).expect(200);
    service
        .post("/v1/auth/revoke", Some(grant), json!({}))
        .expect(204);
    service
        .post("/v1/auth/revoke", Some(&signed_in), json!({}))
        .expect(204);

    operate(&service, &["freeze", "--project", "p-a"]);
    assert_eq!(audited(&service, "project.freeze"), ["p-a"]);
    operate(&service, &["thaw", "--project", "p-a"]);
    operate(&service, &["thaw", "--project", "p-a"]);
    assert_eq!(audited(&service, "project.thaw"), ["p-a"]);
    for (base, label) in bases.iter().zip(["one", "two"]) {
        let object = blob(label);
        call(
            &service,
            base,
            "PUT",
            &format!("/v1/p/p-a/objects/{}", object.0),
            Some(&alice),
            Some(object.1),
        )
        .expect(201);
    }

    operate(&service, &["freeze", "--all"]);
    assert_eq!(audited(&service, "project.freeze"), ["p-a", "p-a", "p-b"]);
    for base in &bases {
        let object = blob("frozen with all");
        let path = format!("/v1/p/p-b/objects/{}", object.0);
        call(&service, base, "PUT", &path, Some(&dave), Some(object.1)).refused(503, "frozen");
    }
    service.provision("org-3", "p-late", CAROL);
    let carol = service.token(CAROL);
    service
        .put_object("p-late", &carol, &blob("late"))
        .refused(503, "frozen");
    operate(&service, &["thaw", "--all"]);
    for (project, token) in [("p-a", &alice), ("p-b", &dave), ("p-late", &carol)] {
        service
            .put_object(project, token, &blob("thawed"))
            .expect(201);
    }

    for wrong in [
        &["freeze"][..],
        &["freeze", "--project", "p-a", "--all"],
        &["freeze", "--project", "p-nope"],
        &["suspend", "--all"],
    ] {
        let (ok, said) = run_operator(&service, wrong);
        assert!(!ok && !said.ends_with("did not end"), "{wrong:?}: {said}");
    }
}

#[test]
fn a_suspended_project_answers_nothing_but_the_operator_until_it_is_resumed() {
    let service = Service::start();
    let (alice, snapshot) = seeded(&service);
    let second = instance(&service, &[]);
    let bases = [service.base.clone(), second.base.clone()];
    let grant = service
        .post("/v1/p/p-a/tokens", Some(&alice), json!({"role": "ci"}))
        .expect(200)
        .json();
    let grant = grant["token"].as_str().expect("a grant");
    let cookie = web_cookie(&service, &alice);
    let outsider = service.token(DAVE);

    operate(&service, &["suspend", "--project", "p-a"]);
    operate(&service, &["suspend", "--project", "p-a"]);
    assert_eq!(audited(&service, "project.suspend"), ["p-a"]);
    let fresh = blob("written while suspended");
    for base in &bases {
        for (method, path, body) in writes(&snapshot, &fresh)
            .into_iter()
            .chain(reads(&snapshot))
            .chain([("GET", "/v1/p/p-a/q?expr=.".to_string(), Vec::new())])
        {
            let body = (!body.is_empty()).then_some(body);
            let refused =
                call(&service, base, method, &path, Some(&alice), body).refused(403, "suspended");
            assert!(refused["message"].is_string(), "{method} {path}: {refused}");
        }
        call(&service, base, "GET", "/v1/p/p-a/refs", Some(grant), None).refused(403, "suspended");
        call(
            &service,
            base,
            "GET",
            "/v1/p/p-a/refs",
            Some(&outsider),
            None,
        )
        .refused(404, "project-absent");
        for path in ["/app/p/p-a", "/app/p/p-a/spec", "/app/p/p-a/proposals"] {
            let page = browse(&service, base, "GET", path, Some(&cookie), None, None).expect(403);
            assert!(page.text.contains("suspended"), "{}", page.text);
            assert!(!page.text.contains("branches/main"), "{}", page.text);
        }
    }
    service.token(ALICE);
    service
        .post("/v1/auth/revoke", Some(grant), json!({}))
        .expect(204);
    operate(&service, &["gc", "--older-than-days", "0"]);
    operate(&service, &["erase", "--principal", BOB]);

    operate(&service, &["resume", "--project", "p-a"]);
    operate(&service, &["resume", "--project", "p-a"]);
    assert_eq!(audited(&service, "project.resume"), ["p-a"]);
    for base in &bases {
        call(&service, base, "GET", "/v1/p/p-a/refs", Some(&alice), None).expect(200);
    }
    get_page(&service, "/app/p/p-a", Some(&cookie)).expect(200);
}

/// The server has judged the request and waits for the rest of the body when
/// the operator freezes the project.
#[test]
fn an_upload_still_arriving_when_the_project_is_frozen_is_not_stored() {
    let service = Service::start();
    let (alice, _) = seeded(&service);
    let object = blob(&"slow ".repeat(64));
    let address = service.base.strip_prefix("http://").expect("an address");
    let mut stream = TcpStream::connect(address).expect("connects");
    let head = format!(
        "PUT /v1/p/p-a/objects/{} HTTP/1.1\r\nhost: {address}\r\nauthorization: Bearer {alice}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        object.0,
        object.1.len()
    );
    let (first, rest) = object.1.split_at(8);
    stream.write_all(head.as_bytes()).expect("head");
    stream.write_all(first).expect("first");
    std::thread::sleep(Duration::from_millis(700));
    operate(&service, &["freeze", "--project", "p-a"]);
    stream.write_all(rest).expect("rest");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).expect("an answer");
    assert!(answer.starts_with("HTTP/1.1 503"), "{answer}");
    assert!(answer.contains("\"outcome\":\"frozen\""), "{answer}");
    assert_eq!(
        count(
            &service,
            &format!("select count(*) from objects where hash = '{}'", object.0)
        ),
        0
    );
}

fn used(service: &Service, project: &str) -> i64 {
    count(
        service,
        &format!("select used_bytes from project_usage where project = '{project}'"),
    )
}

fn stored_bytes(service: &Service, project: &str) -> i64 {
    count(
        service,
        &format!("select coalesce(sum(size), 0)::bigint from objects where project = '{project}'"),
    )
}

fn in_bucket(service: &Service, project: &str, object: &Obj) -> bool {
    let store = ObjectStore::new(&service.infra.s3_config(), &common::plain()).expect("a store");
    service
        .runtime
        .block_on(store.get(project, &object.0))
        .expect("the bucket answers")
        .is_some()
}

fn put_at(service: &Service, base: &str, project: &str, token: &str, object: &Obj) -> Reply {
    call(
        service,
        base,
        "PUT",
        &format!("/v1/p/{project}/objects/{}", object.0),
        Some(token),
        Some(object.1.clone()),
    )
}

fn size(object: &Obj) -> i64 {
    i64::try_from(object.1.len()).expect("small")
}

#[test]
fn a_project_holds_at_most_its_quota_and_gc_gives_the_room_back() {
    let service = Service::start();
    let (alice, _) = seeded(&service);
    let server_wide = instance(&service, &["--project-quota-bytes", "1"]);
    let over = blob("more than one byte");
    let refused =
        put_at(&service, &server_wide.base, "p-a", &alice, &over).refused(413, "quota-exceeded");
    assert!(refused["message"].is_string(), "{refused}");
    assert!(!in_bucket(&service, "p-a", &over), "refused bytes are kept");
    assert_eq!(used(&service, "p-a"), stored_bytes(&service, "p-a"));
    let held = used(&service, "p-a");

    let edge = blob("fits the default exactly");
    let pretend = |bytes: i64| {
        service.admin_rows(&format!(
            "update project_usage set used_bytes = {bytes} where project = 'p-a'"
        ));
    };
    pretend(5 * GIB - size(&edge) + 1);
    service
        .put_object("p-a", &alice, &edge)
        .refused(413, "quota-exceeded");
    pretend(5 * GIB - size(&edge));
    service.put_object("p-a", &alice, &edge).expect(201);
    pretend(held + size(&edge));

    let room = blob("the room the operator gives");
    let limit = used(&service, "p-a") + size(&room);
    operate(
        &service,
        &["quota", "--project", "p-a", "--bytes", &limit.to_string()],
    );
    assert_eq!(audited(&service, "quota.set"), ["p-a"]);
    let larger = blob("the room the operator gives, and more than that");
    service
        .put_object("p-a", &alice, &larger)
        .refused(413, "quota-exceeded");
    assert!(
        !in_bucket(&service, "p-a", &larger),
        "refused bytes are kept"
    );
    put_at(&service, &server_wide.base, "p-a", &alice, &room).expect(201);
    service.put_object("p-a", &alice, &room).expect(200);
    assert_eq!(used(&service, "p-a"), limit, "one object counts once");
    assert_eq!(used(&service, "p-a"), stored_bytes(&service, "p-a"));
    service
        .put_object("p-a", &alice, &blob("x"))
        .refused(413, "quota-exceeded");

    operate(&service, &["gc", "--older-than-days", "0"]);
    assert_eq!(used(&service, "p-a"), stored_bytes(&service, "p-a"));
    assert!(
        used(&service, "p-a") < limit,
        "gc frees what nothing reaches"
    );
    service.put_object("p-a", &alice, &room).expect(201);
}

/// Both uploads are let past the first look while the test holds the project
/// row, so only the judgement at the insert stands between them and the quota.
#[test]
fn two_uploads_at_once_cannot_both_take_the_last_room() {
    let service = Service::start();
    let (alice, _) = seeded(&service);
    let pair = [
        blob("last room, first taker"),
        blob("last room, other taker"),
    ];
    let limit = stored_bytes(&service, "p-a") + size(&pair[0]) + 4;
    let server = instance(&service, &["--project-quota-bytes", &limit.to_string()]);
    let holder = service.runtime.block_on(async {
        let (client, connection) =
            tokio_postgres::connect(&service.infra.admin_url(), tokio_postgres::NoTls)
                .await
                .expect("admin connection");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        client
            .batch_execute("begin; select 1 from project_usage where project = 'p-a' for update")
            .await
            .expect("holds the row");
        client
    });
    let mut statuses: Vec<u16> = std::thread::scope(|scope| {
        let uploads: Vec<_> = pair
            .iter()
            .map(|object| {
                let (service, alice, base) = (&service, &alice, &server.base);
                scope.spawn(move || put_at(service, base, "p-a", alice, object).status)
            })
            .collect();
        std::thread::sleep(Duration::from_millis(1_000));
        service.runtime.block_on(async {
            holder.batch_execute("commit").await.expect("releases");
        });
        uploads
            .into_iter()
            .map(|upload| upload.join().expect("an upload"))
            .collect()
    });
    statuses.sort_unstable();
    assert_eq!(statuses, [201, 413]);
    assert!(stored_bytes(&service, "p-a") <= limit);
    assert_eq!(used(&service, "p-a"), stored_bytes(&service, "p-a"));
    assert_eq!(
        pair.iter()
            .filter(|object| in_bucket(&service, "p-a", object))
            .count(),
        1,
        "the loser's bytes are kept"
    );

    operate(
        &service,
        &["quota", "--project", "p-a", "--bytes", "1000000"],
    );
    service.runtime.block_on(async {
        holder
            .batch_execute("begin; select version from projects where id = 'p-a' for update")
            .await
            .expect("holds what a compare-and-swap holds");
    });
    service
        .put_object("p-a", &alice, &blob("beside a compare-and-swap"))
        .expect(201);
    service.runtime.block_on(async {
        holder.batch_execute("rollback").await.expect("releases");
    });
}

#[test]
fn an_invitation_takes_a_new_team_to_working_sessions_with_no_operator_command_after_provision() {
    let service = Service::start();
    let provisioned = operate(
        &service,
        &[
            "provision",
            "--org",
            "org-1",
            "--project",
            "p-a",
            "--owner",
            ALICE,
            "--public-url",
            &service.base,
        ],
    );
    let link = provisioned
        .lines()
        .nth(1)
        .expect("provision prints the owner's invitation")
        .to_string();

    let (device, user) = service.device_code();
    let started = service
        .post("/v1/auth/device", None, json!({"client": "napl-sync"}))
        .expect(200)
        .json();
    let verification = started["verificationUri"].as_str().expect("uri");
    let opened = get_page(&service, &link_path(&service, verification), None).expect(200);
    assert!(
        opened.text.starts_with("<!doctype html>"),
        "{}",
        opened.text
    );

    let path = link_path(&service, &link);
    for _ in 0..2 {
        let page = get_page(&service, &path, None).expect(200);
        for said in [ALICE, "p-a", "owner", "the operator of this server"] {
            assert!(page.text.contains(said), "no {said} in {}", page.text);
        }
        assert!(page.text.find(ALICE) < page.text.find("<button"));
        assert!(page.cookie().is_empty());
    }
    service.poll(&device).refused(400, "authorization-pending");
    accept(&service, &link, &user, None).expect(200);
    std::thread::sleep(Duration::from_millis(5_100));
    let tokens = service.poll(&device).expect(200).json();
    assert_eq!(tokens["principal"], ALICE);
    let alice = access(&tokens);

    let url = invitation(&service, &alice, "p-a", BOB, "contributor");
    let page = get_page(&service, &link_path(&service, &url), None).expect(200);
    for said in [BOB, "p-a", "contributor", ALICE] {
        assert!(page.text.contains(said), "no {said} in {}", page.text);
    }
    assert!(!has_member(&service, "p-a", BOB), "a GET joins nobody");
    let (device, user) = service.device_code();
    browse(
        &service,
        &service.base,
        "POST",
        "/app/join",
        None,
        Some("cross-site"),
        Some(format!("invitation={}&code={user}", link_token(&url))),
    )
    .expect(403);
    assert!(!has_member(&service, "p-a", BOB));
    accept(&service, &url, "", None).expect(400);
    accept(&service, &url, &user.to_lowercase().replace('-', "+"), None).expect(200);
    let bob = access(&service.poll(&device).expect(200).json());
    service.get("/v1/p/p-a/refs", Some(&bob)).expect(200);
    service
        .put_object("p-a", &bob, &blob("bob works"))
        .expect(201);
    assert_eq!(
        members(&service, &alice, "p-a"),
        [
            (ALICE.to_string(), "owner".to_string()),
            (BOB.to_string(), "contributor".to_string()),
        ]
    );

    let (_, other) = service.device_code();
    accept(&service, &url, &other, None).expect(400);
    get_page(&service, &link_path(&service, &url), None).expect(400);
    assert_eq!(audited(&service, "member.invite"), ["p-a", "p-a"]);
    assert_eq!(audited(&service, "member.join"), ["p-a", "p-a"]);
    let spare = invitation(&service, &alice, "p-a", CAROL, "reviewer");
    let stored: Vec<String> = service
        .admin_rows("select hash from invitations")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(stored.len(), 1);
    assert_ne!(stored[0], link_token(&spare));
    assert!(!service.logs().contains(&link_token(&spare)));
}

#[test]
fn only_a_signed_in_owner_invites_and_the_invitation_dies_with_its_owner_its_name_or_its_week() {
    let service = Service::start();
    let (alice, _) = seeded(&service);
    let bob = service.token(BOB);
    let grant = service
        .post("/v1/p/p-a/tokens", Some(&alice), json!({"role": "owner"}))
        .expect(200)
        .json();
    invite(
        &service,
        grant["token"].as_str().expect("grant"),
        "p-a",
        CAROL,
        "reviewer",
    )
    .refused(403, "forbidden");
    invite(&service, &bob, "p-a", CAROL, "reviewer").refused(403, "forbidden");
    invite(&service, &alice, "p-a", CAROL, "ci").refused(400, "usage");
    invite(&service, &alice, "p-a", "no spaces", "reviewer").refused(400, "usage");
    let outsider = service.token(DAVE);
    invite(&service, &outsider, "p-a", CAROL, "reviewer").refused(404, "project-absent");

    let dead = |url: &str, principal: &str| {
        let (device, user) = service.device_code();
        accept(&service, url, &user, None).expect(400);
        service.poll(&device).refused(400, "authorization-pending");
        assert!(
            !has_member(&service, "p-a", principal),
            "{principal} joined"
        );
    };
    let second_owner = |name: &str| {
        service
            .put_json(
                &format!("/v1/p/p-a/members/{name}"),
                &alice,
                json!({"role": "owner"}),
            )
            .expect(200);
        service.token(name)
    };

    let week_old = invitation(&service, &alice, "p-a", "late@example.org", "reviewer");
    service.admin_rows("update invitations set expires_at = now() - interval '1 second'");
    dead(&week_old, "late@example.org");

    let replaced = invitation(&service, &alice, "p-a", "twice@example.org", "reviewer");
    let current = invitation(&service, &alice, "p-a", "twice@example.org", "reviewer");
    dead(&replaced, "twice@example.org");
    join(&service, &current);

    let removed = second_owner("removed@example.org");
    let by_removed = invitation(&service, &removed, "p-a", "one@example.org", "reviewer");
    service
        .send(
            "DELETE",
            "/v1/p/p-a/members/removed@example.org",
            Some(&alice),
            None,
        )
        .expect(204);
    dead(&by_removed, "one@example.org");

    let demoted = second_owner("demoted@example.org");
    let by_demoted = invitation(&service, &demoted, "p-a", "two@example.org", "reviewer");
    service
        .put_json(
            "/v1/p/p-a/members/demoted@example.org",
            &alice,
            json!({"role": "contributor"}),
        )
        .expect(200);
    dead(&by_demoted, "two@example.org");

    let withdrawn = invitation(&service, &alice, "p-a", "three@example.org", "reviewer");
    service
        .send(
            "DELETE",
            "/v1/p/p-a/members/three@example.org",
            Some(&alice),
            None,
        )
        .expect(204);
    dead(&withdrawn, "three@example.org");

    let of_erased = invitation(&service, &alice, "p-a", "four@example.org", "reviewer");
    operate(&service, &["erase", "--principal", "four@example.org"]);
    dead(&of_erased, "four@example.org");
    assert_eq!(
        count(
            &service,
            "select count(*) from audit where coalesce(before, '') || coalesce(after, '') like '%four@example.org%'"
        ),
        0
    );

    let gone = second_owner("gone@example.org");
    let by_erased = invitation(&service, &gone, "p-a", "five@example.org", "reviewer");
    operate(&service, &["erase", "--principal", "gone@example.org"]);
    dead(&by_erased, "five@example.org");
}

#[test]
fn inviting_a_member_keeps_their_role_and_wrong_codes_are_limited() {
    let service = Service::start();
    let (alice, _) = seeded(&service);
    let url = invitation(&service, &alice, "p-a", BOB, "owner");
    let page = get_page(&service, &link_path(&service, &url), None).expect(200);
    assert!(page.text.contains("contributor"), "{}", page.text);
    let (_, user) = service.device_code();
    accept(&service, &url, &user, None).expect(403);
    let bob = service.token(BOB);
    let own = web_cookie(&service, &bob);
    accept(&service, &url, "", Some(&own)).expect(200);
    service
        .get("/v1/p/p-a/members", Some(&bob))
        .refused(403, "forbidden");
    assert!(
        members(&service, &alice, "p-a").contains(&(BOB.to_string(), "contributor".to_string()))
    );

    let url = invitation(&service, &alice, "p-a", CAROL, "reviewer");
    for _ in 0..5 {
        let page = accept(&service, &url, "BBBB-BBBB", None).expect(400);
        assert!(page.text.contains("wrong or has expired"), "{}", page.text);
    }
    let (device, user) = service.device_code();
    accept(&service, &url, &user, None).expect(429);
    service.poll(&device).refused(400, "authorization-pending");
    assert!(!has_member(&service, "p-a", CAROL));
    service.admin_rows("update approval_failures set at = now() - interval '11 minutes'");
    accept(&service, &url, &user, None).expect(200);
    assert!(
        has_member(&service, "p-a", CAROL),
        "wrong codes spent the link"
    );
}

#[test]
fn a_link_alone_never_signs_in_a_name_its_inviters_org_knows() {
    let service = Service::start();
    let (alice, _) = seeded(&service);
    service.provision("org-1", "p-b", DAVE);
    let dave = service.token(DAVE);
    let victim = "victim@example.org";
    service
        .put_json(
            &format!("/v1/p/p-b/members/{victim}"),
            &dave,
            json!({"role": "owner"}),
        )
        .expect(200);

    let url = invitation(&service, &alice, "p-a", victim, "reviewer");
    let page = get_page(&service, &link_path(&service, &url), None).expect(200);
    assert!(!page.text.contains("name=\"code\""), "{}", page.text);
    let (device, user) = service.device_code();
    accept(&service, &url, &user, None).expect(403);
    service.poll(&device).refused(400, "authorization-pending");
    assert!(!has_member(&service, "p-a", victim));
    let inviter = web_cookie(&service, &alice);
    accept(&service, &url, &user, Some(&inviter)).expect(403);

    let theirs = web_cookie(&service, &service.token(victim));
    let page = get_page(&service, &link_path(&service, &url), Some(&theirs)).expect(200);
    assert!(page.text.contains("name=\"code\""), "{}", page.text);
    accept(&service, &url, "", Some(&theirs)).expect(200);
    assert!(has_member(&service, "p-a", victim));

    service
        .send(
            "DELETE",
            &format!("/v1/p/p-a/members/{BOB}"),
            Some(&alice),
            None,
        )
        .expect(204);
    let back = invitation(&service, &alice, "p-a", BOB, "contributor");
    let (_, user) = service.device_code();
    accept(&service, &back, &user, None).expect(403);
    let own = web_cookie(&service, &service.token(BOB));
    accept(&service, &back, "", Some(&own)).expect(200);
    assert!(has_member(&service, "p-a", BOB));
}

#[test]
fn a_person_with_a_web_session_approves_a_code_for_themselves() {
    let service = Service::start();
    let (alice, _) = seeded(&service);
    let cookie = web_cookie(&service, &alice);
    let (device, user) = service.device_code();

    let anonymous = get_page(&service, "/app/approve", None).expect(200);
    assert!(
        anonymous.text.contains("napl-sync web"),
        "{}",
        anonymous.text
    );
    assert!(!anonymous.text.contains("<form"), "{}", anonymous.text);
    post_form(&service, "/app/approve", None, format!("code={user}")).expect(401);
    let page = get_page(&service, "/app/approve", Some(&cookie)).expect(200);
    assert!(page.text.find(ALICE) < page.text.find("name=\"code\""));
    browse(
        &service,
        &service.base,
        "POST",
        "/app/approve",
        Some(&cookie),
        Some("cross-site"),
        Some(format!("code={user}")),
    )
    .expect(403);
    service.poll(&device).refused(400, "authorization-pending");
    post_form(
        &service,
        "/app/approve",
        Some(&cookie),
        format!("code={user}"),
    )
    .expect(200);
    std::thread::sleep(Duration::from_millis(5_100));
    assert_eq!(service.poll(&device).expect(200).json()["principal"], ALICE);

    for _ in 0..5 {
        post_form(
            &service,
            "/app/approve",
            Some(&cookie),
            "code=BBBB-BBBB".to_string(),
        )
        .expect(400);
    }
    let (_, next) = service.device_code();
    post_form(
        &service,
        "/app/approve",
        Some(&cookie),
        format!("code={next}"),
    )
    .expect(429);
}

#[test]
fn a_web_session_lasts_eight_hours() {
    let service = Service::start();
    let (alice, _) = seeded(&service);
    let url = service
        .post("/v1/auth/web-links", Some(&alice), json!({}))
        .expect(200)
        .json()["url"]
        .as_str()
        .expect("url")
        .to_string();
    let token = url.split_once("token=").expect("a token").1;
    let signed = post_form(&service, "/app/sign-in", None, format!("token={token}")).expect(303);
    assert!(
        signed.cookie().contains("Max-Age=28800"),
        "{}",
        signed.cookie()
    );
    let seconds = count(
        &service,
        "select round(extract(epoch from expires_at - now()))::bigint from web_sessions",
    );
    assert!((28_700..=28_800).contains(&seconds), "{seconds}");
}

#[test]
fn raw_sync_is_refused_and_a_stored_one_reads_false_and_skips_no_check() {
    let service = Service::start();
    let (alice, _) = seeded(&service);
    let refused = service
        .put_json(
            "/v1/p/p-a/policy",
            &alice,
            json!({"policy": {"v": 1, "rawSync": true}}),
        )
        .refused(422, "policy-invalid");
    assert_eq!(refused["field"], "rawSync");
    service
        .put_json(
            "/v1/p/p-a/policy",
            &alice,
            json!({"policy": {"v": 1, "rawSync": false}}),
        )
        .expect(200);
    service.admin_rows(r#"update policies set document = '{"v":1,"rawSync":true}'"#);
    let read = service
        .get("/v1/p/p-a/policy", Some(&alice))
        .expect(200)
        .json();
    assert_eq!(read["policy"]["rawSync"], false, "{read}");

    let (objects, snapshot) = gen_snapshot("raw", &[]);
    service.upload("p-a", &alice, &objects);
    service.upload("p-a", &alice, std::slice::from_ref(&snapshot));
    let code = blob("code the push promises to withhold");
    service.upload("p-a", &alice, std::slice::from_ref(&code));
    service
        .cas(
            "p-a",
            &alice,
            "branches/raw",
            json!({"expected": null, "next": snapshot.0, "closure": [snapshot.0], "promised": [code.0]}),
        )
        .refused(422, "promised-uploaded");
}

#[test]
fn via_pr_is_refused_with_the_way_that_works_and_a_stored_one_reads_false() {
    let service = Service::start();
    let (alice, _) = seeded(&service);
    let team =
        |via: bool| json!({"v": 1, "review": {"approvers": ["role:reviewer"], "viaPr": via}});
    let refused = service
        .put_json("/v1/p/p-a/policy", &alice, json!({"policy": team(true)}))
        .refused(422, "policy-invalid");
    assert_eq!(refused["field"], "review.viaPr");
    let said = refused["detail"].as_str().expect("detail");
    assert!(
        said.contains("does not count as an approval yet") && said.contains("approvers"),
        "{said}"
    );
    service
        .put_json("/v1/p/p-a/policy", &alice, json!({"policy": team(false)}))
        .expect(200);
    service.admin_rows(&format!("update policies set document = '{}'", team(true)));
    let read = service
        .get("/v1/p/p-a/policy", Some(&alice))
        .expect(200)
        .json();
    assert_eq!(read["policy"], team(false), "{read}");
}

#[test]
fn row_level_security_hides_the_invitations_and_usage_of_another_org() {
    let service = Service::start();
    let (alice, _) = seeded(&service);
    invitation(&service, &alice, "p-a", CAROL, "reviewer");
    service.provision("org-2", "p-b", DAVE);
    service.runtime.block_on(async {
        let (client, connection) =
            tokio_postgres::connect(&service.infra.service_url(), tokio_postgres::NoTls)
                .await
                .expect("service login");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        for (scope, invitations, usages) in [("", 0, 0), ("org-2", 0, 1), ("org-1", 1, 1)] {
            client.batch_execute("begin").await.expect("begin");
            client
                .query("select set_config('app.org', $1, true)", &[&scope])
                .await
                .expect("scope");
            for (table, expected) in [("invitations", invitations), ("project_usage", usages)] {
                let seen: i64 = client
                    .query_one(&format!("select count(*) from {table}"), &[])
                    .await
                    .expect(table)
                    .get(0);
                assert_eq!(seen, expected, "{table} as {scope:?}");
            }
            client.batch_execute("rollback").await.expect("rollback");
        }
        client.batch_execute("begin").await.expect("begin");
        client
            .query("select set_config('app.org', 'org-2', true)", &[])
            .await
            .expect("scope");
        let raised = client
            .execute(
                "update project_usage set quota_bytes = 0 where project = 'p-a'",
                &[],
            )
            .await
            .expect("an update that reaches no row");
        assert_eq!(raised, 0, "org-2 set a quota of org-1");
        let written = client
            .execute(
                "insert into invitations (hash, org, project, principal, role, expires_at) \
                 values ('h', 'org-1', 'p-a', 'x', 'owner', now() + interval '1 day')",
                &[],
            )
            .await;
        assert!(written.is_err(), "org-2 wrote an invitation of org-1");
        client.batch_execute("rollback").await.expect("rollback");
    });
}

#[test]
fn objects_stored_before_the_upgrade_count_toward_the_quota() {
    let infra = common::Infra::up().expect("docker compose up --wait");
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let admin = runtime.block_on(async {
        let (client, connection) =
            tokio_postgres::connect(&infra.admin_url(), tokio_postgres::NoTls)
                .await
                .expect("admin connection");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        client
    });
    let earlier = [
        include_str!("../migrations/0001_schema.sql"),
        include_str!("../migrations/0002_row_level_security.sql"),
        include_str!("../migrations/0003_landings.sql"),
        include_str!("../migrations/0004_records.sql"),
        include_str!("../migrations/0005_web.sql"),
    ];
    runtime.block_on(async {
        admin
            .batch_execute(
                "create table schema_migrations (version integer primary key, applied_at timestamptz not null default now())",
            )
            .await
            .expect("the version table");
        for (version, sql) in (1i32..).zip(earlier) {
            admin.batch_execute(sql).await.expect("an earlier migration");
            admin
                .execute("insert into schema_migrations (version) values ($1)", &[&version])
                .await
                .expect("recorded");
        }
        admin
            .batch_execute(
                "insert into orgs (org) values ('o'); insert into projects (id, org) values ('p', 'o'), ('empty', 'o'); \
                 insert into objects (org, project, hash, kind, size, uploaded_by) values \
                 ('o', 'p', 'a', 'blob', 40, 'x'), ('o', 'p', 'b', 'blob', 2, 'x')",
            )
            .await
            .expect("an earlier store");
    });
    let (ok, message) = operator(&infra, &["migrate"]);
    assert!(ok, "{message}");
    let counted: Vec<(String, i64, bool, bool)> = runtime
        .block_on(admin.query(
            "select p.id, u.used_bytes, p.frozen, p.suspended from projects p join project_usage u on u.project = p.id order by p.id",
            &[],
        ))
        .expect("projects")
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect();
    assert_eq!(
        counted,
        [
            ("empty".to_string(), 0, false, false),
            ("p".to_string(), 42, false, false)
        ]
    );
}

#[test]
fn a_project_token_reads_who_it_is_until_it_expires_or_is_revoked() {
    let service = Service::start();
    let (alice, _) = seeded(&service);
    let mint = |role: &str| {
        service
            .post("/v1/p/p-a/tokens", Some(&alice), json!({"role": role}))
            .expect(200)
            .json()["token"]
            .as_str()
            .expect("a grant")
            .to_string()
    };
    let (ci, spent) = (mint("ci"), mint("reviewer"));
    let me = |token: &str| service.get("/v1/auth/me", Some(token));
    let actor = |token: &str| format!("token:{}", &napl_sync_api::auth::token_hash(token)[..8]);
    assert_eq!(
        me(&ci).expect(200).json(),
        json!({"principal": actor(&ci), "projects": [{"project": "p-a", "role": "ci"}]})
    );
    assert_eq!(
        me(&alice).expect(200).json(),
        json!({"principal": ALICE, "projects": [{"project": "p-a", "role": "owner"}]})
    );
    service.admin_rows(&format!(
        "update grants set expires_at = now() - interval '1 second' where hash = '{}'",
        napl_sync_api::auth::token_hash(&ci)
    ));
    me(&ci).refused(401, "unauthenticated");
    me(&spent).expect(200);
    service
        .post("/v1/auth/revoke", Some(&spent), json!({}))
        .expect(204);
    me(&spent).refused(401, "unauthenticated");
    me(&"0".repeat(64)).refused(401, "unauthenticated");
}
