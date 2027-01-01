#![cfg(feature = "it")]

mod common;

use common::service::*;
use napl_sync_api::hold::Access;
use napl_sync_api::server::route_table;
use serde_json::{json, Value};
use std::time::Duration;

const NEWCOMER: &str = "newcomer@example.org";

/// One request for a route, and what it answers while nothing holds the project.
struct Probe {
    path: String,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
    usual: u16,
}

fn bearer(token: &str) -> (&'static str, String) {
    ("authorization", format!("Bearer {token}"))
}

fn form() -> (&'static str, String) {
    (
        "content-type",
        "application/x-www-form-urlencoded".to_string(),
    )
}

struct World {
    token: String,
    cookie: String,
    head: String,
    invitation: String,
    code: String,
}

fn probe(world: &World, method: &str, template: &str) -> Probe {
    let api = |path: &str, body: Value, usual: u16| Probe {
        path: path.to_string(),
        headers: vec![bearer(&world.token)],
        body: if body.is_null() {
            Vec::new()
        } else {
            body.to_string().into_bytes()
        },
        usual,
    };
    let page = |path: &str, usual: u16| Probe {
        path: path.to_string(),
        headers: vec![("cookie", world.cookie.clone())],
        body: Vec::new(),
        usual,
    };
    let posted = |path: &str, cookie: bool, body: String, usual: u16| {
        let mut headers = vec![form()];
        if cookie {
            headers.push(("cookie", world.cookie.clone()));
        }
        Probe {
            path: path.to_string(),
            headers,
            body: body.into_bytes(),
            usual,
        }
    };
    let head = &world.head;
    let object = blob("a probe");
    let nothing = "0".repeat(64);
    match (method, template) {
        ("GET", "/healthz") => api("/healthz", Value::Null, 200),
        ("GET", "/readyz") => api("/readyz", Value::Null, 200),
        ("GET", "/openapi.json") => api("/openapi.json", Value::Null, 200),
        ("POST", "/v1/auth/device") => api("/v1/auth/device", json!({"client": "napl-sync"}), 200),
        ("POST", "/v1/auth/token") => api("/v1/auth/token", json!({"deviceCode": nothing}), 400),
        ("POST", "/v1/auth/refresh") => {
            api("/v1/auth/refresh", json!({"refreshToken": nothing}), 401)
        }
        ("POST", "/v1/auth/revoke") => Probe {
            headers: vec![bearer(&nothing)],
            ..api("/v1/auth/revoke", Value::Null, 401)
        },
        ("POST", "/v1/auth/device/approve") => api(
            "/v1/auth/device/approve",
            json!({"userCode": "BBBB-BBBB"}),
            400,
        ),
        ("GET", "/v1/auth/me") => api("/v1/auth/me", Value::Null, 200),
        ("POST", "/v1/auth/web-links") => api("/v1/auth/web-links", json!({}), 200),
        ("POST", "/v1/p/{project}/objects:missing") => {
            api("/v1/p/p-a/objects:missing", json!({"names": [head]}), 200)
        }
        ("POST", "/v1/p/{project}/objects") => {
            let part = format!("{} {}\n", object.0, object.1.len()).into_bytes();
            Probe {
                body: [part, object.1.clone()].concat(),
                ..api("/v1/p/p-a/objects", Value::Null, 200)
            }
        }
        ("PUT", "/v1/p/{project}/objects/{sha256}") => Probe {
            body: object.1.clone(),
            ..api(&format!("/v1/p/p-a/objects/{}", object.0), Value::Null, 201)
        },
        ("GET", "/v1/p/{project}/objects/{sha256}") => {
            api(&format!("/v1/p/p-a/objects/{head}"), Value::Null, 200)
        }
        ("GET", "/v1/p/{project}/refs") => api("/v1/p/p-a/refs", Value::Null, 200),
        ("POST", "/v1/p/{project}/refs/{ref}:cas") => api(
            "/v1/p/p-a/refs/branches/other:cas",
            json!({"expected": null, "next": head, "closure": [head]}),
            200,
        ),
        ("GET", "/v1/p/{project}/refs/{ref}") => {
            api("/v1/p/p-a/refs/branches/main", Value::Null, 200)
        }
        ("GET", "/v1/p/{project}/events") => api("/v1/p/p-a/events?wait=0", Value::Null, 200),
        ("POST", "/v1/p/{project}/tokens") => api("/v1/p/p-a/tokens", json!({"role": "ci"}), 200),
        ("GET", "/v1/p/{project}/members") => api("/v1/p/p-a/members", Value::Null, 200),
        ("PUT", "/v1/p/{project}/members/{principal}") => api(
            &format!("/v1/p/p-a/members/{CAROL}"),
            json!({"role": "reviewer"}),
            200,
        ),
        ("DELETE", "/v1/p/{project}/members/{principal}") => {
            api(&format!("/v1/p/p-a/members/{CAROL}"), Value::Null, 204)
        }
        ("POST", "/v1/p/{project}/invitations") => api(
            "/v1/p/p-a/invitations",
            json!({"principal": CAROL, "role": "reviewer"}),
            200,
        ),
        ("GET", "/v1/p/{project}/policy") => api("/v1/p/p-a/policy", Value::Null, 200),
        ("PUT", "/v1/p/{project}/policy") => {
            api("/v1/p/p-a/policy", json!({"policy": {"v": 1}}), 200)
        }
        ("GET", "/v1/p/{project}/q") => api("/v1/p/p-a/q?expr=.", Value::Null, 200),
        ("GET", "/app") => page("/app", 200),
        ("GET", "/app/style.css") => page("/app/style.css", 200),
        ("GET", "/app/sign-in") => page("/app/sign-in?token=none", 400),
        ("POST", "/app/sign-in") => posted("/app/sign-in", false, "token=none".to_string(), 400),
        ("POST", "/app/sign-out") => posted("/app/sign-out", false, String::new(), 200),
        ("GET", "/app/approve") => page(
            &format!("/app/approve?invitation={}", world.invitation),
            200,
        ),
        ("POST", "/app/approve") => posted("/app/approve", true, "code=BBBB-BBBB".to_string(), 400),
        ("POST", "/app/join") => posted(
            "/app/join",
            false,
            format!("invitation={}&code={}", world.invitation, world.code),
            200,
        ),
        ("GET", project) if project.starts_with("/app/p/{project}") => {
            page(&project.replace("{project}", "p-a"), 200)
        }
        _ => panic!("no decision is recorded for {method} {template}: add its probe"),
    }
}

fn send(service: &Service, method: &str, probe: &Probe) -> (u16, String) {
    service.runtime.block_on(async {
        let method = reqwest::Method::from_bytes(method.as_bytes()).expect("a method");
        let mut request = service
            .http
            .request(method, format!("{}{}", service.base, probe.path))
            .timeout(Duration::from_secs(60));
        for (name, value) in &probe.headers {
            request = request.header(*name, value);
        }
        let response = request
            .body(probe.body.clone())
            .send()
            .await
            .expect("the server answers");
        let status = response.status().as_u16();
        (status, response.text().await.expect("a body"))
    })
}

fn invited(service: &Service, world: &mut World, principal: &str) {
    let reply = service
        .post(
            "/v1/p/p-a/invitations",
            Some(&world.token),
            json!({"principal": principal, "role": "reviewer"}),
        )
        .expect(200)
        .json();
    world.invitation = reply["url"]
        .as_str()
        .expect("url")
        .split_once("invitation=")
        .expect("a token")
        .1
        .to_string();
    world.code = service.device_code().1;
}

fn world(service: &Service, scratch: &Scratch) -> World {
    service.provision("org-1", "p-a", ALICE);
    let token = service.token(ALICE);
    let workspace = greeting_workspace(scratch);
    advance(service, "p-a", &token, "branches/main", &workspace, None).expect(200);
    let url = service
        .post("/v1/auth/web-links", Some(&token), json!({}))
        .expect(200)
        .json()["url"]
        .as_str()
        .expect("url")
        .to_string();
    let link = url.split_once("token=").expect("a token").1.to_string();
    let cookie = service.runtime.block_on(async {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("a client");
        let signed = http
            .post(format!("{}/app/sign-in", service.base))
            .body(format!("token={link}"))
            .send()
            .await
            .expect("signed in");
        signed.headers()["set-cookie"]
            .to_str()
            .expect("a cookie")
            .split(';')
            .next()
            .expect("a pair")
            .to_string()
    });
    World {
        token,
        cookie,
        head: head_of(&workspace),
        invitation: String::new(),
        code: String::new(),
    }
}

fn throw(service: &Service, command: &str) {
    let (ok, said) = operator(&service.infra, &[command, "--project", "p-a"]);
    assert!(ok, "{said}");
    service.admin_rows("delete from approval_failures");
}

fn said(status: u16, usual: u16, word: &str) -> String {
    if status == usual {
        format!("as usual ({usual})")
    } else {
        format!("{status} {word}")
    }
}

#[test]
fn every_route_answers_a_frozen_and_a_suspended_project_as_decided() {
    let service = Service::start();
    let scratch = Scratch::new("routes");
    let mut world = world(&service, &scratch);
    let routes = route_table();

    invited(&service, &mut world, NEWCOMER);
    let mut unheld: Vec<_> = routes.iter().rev().collect();
    unheld.sort_by_key(|(_, template, _)| *template == "/app/join");
    for (method, template, _) in unheld {
        let probe = probe(&world, method, template);
        let (status, body) = send(&service, method, &probe);
        assert_eq!(status, probe.usual, "unheld {method} {template}: {body}");
    }
    invited(&service, &mut world, "second@example.org");

    let mut frozen = Vec::new();
    throw(&service, "freeze");
    for (method, template, access) in &routes {
        let probe = probe(&world, method, template);
        let (status, body) = send(&service, method, &probe);
        let expected = if *access == Access::Write {
            503
        } else {
            probe.usual
        };
        assert_eq!(status, expected, "frozen {method} {template}: {body}");
        if *access == Access::Write {
            assert!(body.contains("frozen"), "{method} {template}: {body}");
        }
        frozen.push(said(status, probe.usual, "frozen"));
    }
    throw(&service, "thaw");

    throw(&service, "suspend");
    println!("| Method | Route | Frozen | Suspended |");
    println!("| --- | --- | --- | --- |");
    for ((method, template, access), frozen) in routes.iter().zip(frozen) {
        let probe = probe(&world, method, template);
        let (status, body) = send(&service, method, &probe);
        let expected = if *access == Access::Open {
            probe.usual
        } else {
            403
        };
        assert_eq!(status, expected, "suspended {method} {template}: {body}");
        if *access != Access::Open {
            assert!(body.contains("suspended"), "{method} {template}: {body}");
        }
        println!(
            "| {method} | `{template}` | {frozen} | {} |",
            said(status, probe.usual, "suspended")
        );
    }
}
