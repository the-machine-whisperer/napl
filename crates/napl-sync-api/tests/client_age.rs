use axum::http::{HeaderMap, HeaderValue};
use napl_sync_api::client_age::announce;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DAY: u64 = 86_400;
const RELEASED: &str = "napl-sync/0.1.0; released=2026-01-01";
const RELEASED_DAY: u64 = 20_454;
const ENDED: &str = "@1782777600";

fn answered(client: Option<&str>, days_later: u64, seconds: u64) -> HeaderMap {
    let mut request = HeaderMap::new();
    if let Some(client) = client {
        request.insert(
            "napl-client",
            HeaderValue::from_str(client).expect("a value"),
        );
    }
    let now: SystemTime =
        UNIX_EPOCH + Duration::from_secs((RELEASED_DAY + days_later) * DAY + seconds);
    let mut answer = HeaderMap::new();
    announce(&request, now, &mut answer);
    answer
}

#[test]
fn support_ends_after_the_hundred_and_eightieth_day() {
    assert!(answered(Some(RELEASED), 180, DAY - 1).is_empty());
    let old = answered(Some(RELEASED), 181, 0);
    assert_eq!(old["deprecation"], ENDED);
    assert_eq!(
        old["link"],
        "<https://napl-lang.conciv.dev/docs/sync#client-versions>; rel=\"deprecation\""
    );
    assert_eq!(old.len(), 2);
}

#[test]
fn no_header_no_date_and_an_unreadable_date_say_nothing() {
    for client in [
        None,
        Some("napl-sync/0.1.0"),
        Some("napl-sync/0.1.0; released="),
        Some("napl-sync/0.1.0; released=2026-02-30"),
        Some("napl-sync/0.1.0; released=2026-1-1"),
        Some("napl-sync/0.1.0; released=+026-01-01"),
        Some("napl-sync/0.1.0; released=2026-01-01; os=linux"),
        Some("other/0.1.0; released=2026-01-01"),
    ] {
        assert!(answered(client, 1_000, 0).is_empty(), "{client:?}");
    }
    assert!(
        answered(Some("napl-sync/0.1.0; released=2027-01-01"), 0, 0).is_empty(),
        "a release still to come"
    );
}

#[cfg(feature = "it")]
mod common;

#[cfg(feature = "it")]
mod served {
    use super::common::service::{Service, ALICE};
    use napl::event_store::clock::{now_millis, rfc3339};
    use serde_json::Value;

    const DAY_MILLIS: u64 = 86_400_000;

    fn asked(service: &Service, path: &str, token: &str, client: &str) -> (u16, String, String) {
        service.runtime.block_on(async {
            let response = service
                .http
                .get(format!("{}{path}", service.base))
                .header("authorization", format!("Bearer {token}"))
                .header("napl-client", client)
                .send()
                .await
                .expect("the server answers");
            let header = |name: &str| {
                response
                    .headers()
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_string()
            };
            let (deprecation, link) = (header("deprecation"), header("link"));
            (response.status().as_u16(), deprecation, link)
        })
    }

    fn released(days_ago: u64) -> String {
        let date = &rfc3339(now_millis() - days_ago * DAY_MILLIS)[..10];
        format!("napl-sync/0.1.0; released={date}")
    }

    #[test]
    fn the_running_server_tells_an_old_client_and_answers_it_as_any_other() {
        let service = Service::start();
        let token = service.provision("acme", "rig", ALICE);
        let refs = "/v1/p/rig/refs";
        let (recent, old, undated) = loop {
            let today = now_millis() / DAY_MILLIS;
            let answers = (
                asked(&service, refs, &token, &released(180)),
                asked(&service, refs, &token, &released(181)),
                asked(&service, refs, &token, "napl-sync/0.1.0"),
            );
            if now_millis() / DAY_MILLIS == today {
                break answers;
            }
        };
        let none = (200, String::new(), String::new());
        assert_eq!(recent, none);
        assert_eq!(undated, none);
        assert_eq!(old.0, 200);
        let ended: u64 = old.1.strip_prefix('@').expect("a date").parse().expect("s");
        assert_eq!(
            ended * 1000,
            (now_millis() / DAY_MILLIS - 1) * DAY_MILLIS,
            "{old:?}"
        );
        assert!(old.2.ends_with("; rel=\"deprecation\""), "{old:?}");
        let refused = asked(&service, refs, "not-a-token", &released(400));
        assert_eq!(refused.0, 401);
        assert!(!refused.1.is_empty(), "{refused:?}");
        let logged = service.logs();
        assert!(!logged.contains("released"), "{logged}");
        assert!(logged.lines().any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|entry| entry["status"] == 200)
        }));
    }
}
