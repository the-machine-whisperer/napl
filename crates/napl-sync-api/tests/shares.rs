#![cfg(feature = "it")]

mod common;

use common::service::{advance, greeting_workspace, Scratch, Service, ALICE, BOB, DAVE};
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};

const AT_ONCE: Duration = Duration::from_secs(3);
/// A question that is still being worked on when the server ends it.
const SLOW: &str = "reduce range(100000000000) as $i (0; . + 1)";

struct Answer {
    status: u16,
    retry_after: Option<String>,
    body: String,
    after: Duration,
}

fn encode(text: &str) -> String {
    text.bytes().map(|byte| format!("%{byte:02X}")).collect()
}

async fn ask(request: reqwest::RequestBuilder) -> Answer {
    let since = Instant::now();
    let response = request.send().await.expect("the server answers");
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let body = response.text().await.expect("a body");
    Answer {
        status,
        retry_after,
        body,
        after: since.elapsed(),
    }
}

fn q(service: &Service, project: &str, token: &str, expr: &str) -> reqwest::RequestBuilder {
    let path = format!("{}/v1/p/{project}/q?expr={}", service.base, encode(expr));
    service.http.get(path).bearer_auth(token)
}

/// The cookie of a browser that signed in as the holder of a token.
fn browser(service: &Service, token: &str) -> String {
    let made = service
        .post("/v1/auth/web-links", Some(token), json!({}))
        .expect(200)
        .json();
    let url = made["url"].as_str().expect("a link");
    let (_, code) = url.split_once("token=").expect("a token");
    service.runtime.block_on(async {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("a client");
        let response = http
            .post(format!("{}/app/sign-in", service.base))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("token={code}"))
            .send()
            .await
            .expect("the server answers");
        assert_eq!(response.status().as_u16(), 303);
        let cookie = response.headers()["set-cookie"].to_str().expect("text");
        cookie.split(';').next().expect("a cookie").to_string()
    })
}

fn page(service: &Service, project: &str, cookie: &str) -> reqwest::RequestBuilder {
    let path = format!("{}/app/p/{project}/spec", service.base);
    service.http.get(path).header("cookie", cookie)
}

fn holds_a_branch(service: &Service, project: &str, token: &str, workspace: &Path) {
    advance(service, project, token, "branches/main", workspace, None).expect(200);
}

/// M19. Two people of one org with slow questions on every place they can have
/// leave places for another org, and who of them finds none is told to come back.
#[test]
fn the_slow_questions_of_one_org_leave_places_for_another() {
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
    let (bob, dave) = (service.token(BOB), service.token(DAVE));
    let scratch = Scratch::new("shares");
    let workspace = greeting_workspace(&scratch);
    holds_a_branch(&service, "p-a", &alice, &workspace);
    holds_a_branch(&service, "p-b", &dave, &workspace);
    let (browsing_a, browsing_b) = (browser(&service, &alice), browser(&service, &dave));

    let slow: Vec<_> = [&alice, &bob]
        .iter()
        .flat_map(|token| std::iter::repeat_n(token, 4))
        .map(|token| service.runtime.spawn(ask(q(&service, "p-a", token, SLOW))))
        .collect();
    std::thread::sleep(Duration::from_secs(1));
    let (question, shown, own) = service.runtime.block_on(async {
        tokio::join!(
            ask(q(&service, "p-b", &dave, ".head")),
            ask(page(&service, "p-b", &browsing_b)),
            ask(page(&service, "p-a", &browsing_a)),
        )
    });
    println!(
        "another org: q after {:?}, page after {:?}; a page of the asking org {} after {:?}",
        question.after, shown.after, own.status, own.after
    );
    assert_eq!(question.status, 200, "{}", question.body);
    assert_eq!(shown.status, 200, "{}", shown.body);
    assert!(question.after < AT_ONCE && shown.after < AT_ONCE);
    assert!(shown.body.contains("Say hello."), "{}", shown.body);

    assert_eq!(own.status, 503, "{}", own.body);
    assert_eq!(own.retry_after.as_deref(), Some("1"));
    assert!(own.after >= Duration::from_secs(5), "{:?}", own.after);

    let (refused, ended): (Vec<Answer>, Vec<Answer>) = slow
        .into_iter()
        .map(|asked| service.runtime.block_on(asked).expect("a question"))
        .partition(|answer| answer.status == 503);
    assert_eq!((refused.len(), ended.len()), (6, 2));
    for answer in refused {
        let body: Value = serde_json::from_str(&answer.body).expect("JSON");
        assert_eq!(body["outcome"], "unavailable", "{body}");
        assert_eq!(answer.retry_after.as_deref(), Some("1"));
    }
    for answer in ended {
        assert_eq!(answer.status, 413, "{}", answer.body);
    }
}
