use std::cell::Cell;
use std::hash::{BuildHasher as _, RandomState};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::{Method, Request};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use tokio::runtime::Runtime;

use crate::notice::{client_value, notice_in, Notices, CLIENT_HEADER};
use crate::outcome::{unavailable, Result};
use crate::workspace::Workspace;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
pub const TRIES: u32 = 5;
const FIRST_WAIT: Duration = Duration::from_millis(500);
const MAX_NAMED_WAIT: Duration = Duration::from_secs(10);
const WAIT_BUDGET: Duration = Duration::from_secs(60);

pub struct Http {
    pub runtime: Runtime,
    client: Client<HttpsConnector<HttpConnector>, Full<Bytes>>,
    waited: Cell<Duration>,
    told: Cell<bool>,
    notices: Notices,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub status: u16,
    pub body: Vec<u8>,
}

pub enum Tried<T> {
    Done(T),
    Busy(Option<u64>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payload {
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
}

pub fn json_payload(bytes: Vec<u8>) -> Payload {
    Payload {
        content_type: "application/json",
        bytes,
    }
}

pub(crate) fn says_frozen(answer: &Answer) -> bool {
    answer.status == 503
        && serde_json::from_slice::<serde_json::Value>(&answer.body)
            .is_ok_and(|body| body["outcome"] == "frozen")
}

pub(crate) fn named_wait(body: &[u8], header: Option<u64>) -> Option<u64> {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|body| body["retryAfterSeconds"].as_u64())
        .or(header)
}

fn wait_before(tries: u32, named: Option<u64>, waited: Duration, random: u64) -> Option<Duration> {
    if tries >= TRIES {
        return None;
    }
    let wait = match named {
        Some(seconds) => Duration::from_secs(seconds).min(MAX_NAMED_WAIT),
        None => {
            let base = FIRST_WAIT * (1 << (tries - 1));
            base + Duration::from_millis(random % (base.as_millis() as u64 / 2))
        }
    };
    (waited + wait < WAIT_BUDGET).then_some(wait)
}

pub fn new_http() -> Result<Http> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| unavailable(format!("cannot start the runtime: {error}")))?;
    let mut plain = HttpConnector::new();
    plain.set_connect_timeout(Some(CONNECT_TIMEOUT));
    plain.enforce_http(false);
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .wrap_connector(plain);
    let client = Client::builder(TokioExecutor::new()).build(connector);
    Ok(Http {
        runtime,
        client,
        waited: Cell::default(),
        told: Cell::default(),
        notices: Notices::default(),
    })
}

impl Http {
    pub fn keep_notices_in(&mut self, workspace: Workspace) {
        self.notices.keep_in(workspace);
    }

    pub fn new_round(&self) {
        self.waited.set(Duration::ZERO);
    }

    pub fn retrying<T>(&self, mut attempt: impl FnMut(u32) -> Result<Tried<T>>) -> Result<T> {
        let mut tries = 0;
        loop {
            tries += 1;
            match attempt(tries)? {
                Tried::Done(done) => return Ok(done),
                Tried::Busy(named) => self.wait(tries, named)?,
            }
        }
    }

    pub(crate) fn wait(&self, tries: u32, named: Option<u64>) -> Result<()> {
        let random = RandomState::new().hash_one(tries);
        let wait = wait_before(tries, named, self.waited.get(), random).ok_or_else(|| {
            unavailable(format!(
                "the server answered 503 and was given up on after {tries} tries"
            ))
        })?;
        if !self.told.replace(true) {
            eprintln!(
                "napl-sync: the server answered 503; waiting {:.1} s and trying again",
                wait.as_secs_f64()
            );
        }
        self.runtime
            .block_on(async { tokio::time::sleep(wait).await });
        self.waited.set(self.waited.get() + wait);
        Ok(())
    }

    pub fn send(
        &self,
        method: Method,
        url: &str,
        bearer: Option<&str>,
        payload: Option<&Payload>,
    ) -> Result<Answer> {
        self.retrying(|_| self.send_once(method.clone(), url, bearer, payload))
    }

    pub fn send_once(
        &self,
        method: Method,
        url: &str,
        bearer: Option<&str>,
        payload: Option<&Payload>,
    ) -> Result<Tried<Answer>> {
        self.send_once_within(method, url, bearer, payload, REQUEST_TIMEOUT)
    }

    pub fn send_once_within(
        &self,
        method: Method,
        url: &str,
        bearer: Option<&str>,
        payload: Option<&Payload>,
        limit: Duration,
    ) -> Result<Tried<Answer>> {
        let mut request = Request::builder()
            .method(method)
            .uri(url)
            .header(CLIENT_HEADER, client_value());
        if let Some(token) = bearer {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let body = match payload {
            Some(payload) => {
                request = request.header("content-type", payload.content_type);
                Bytes::from(payload.bytes.clone())
            }
            None => Bytes::new(),
        };
        let request = request
            .body(Full::new(body))
            .map_err(|error| unavailable(format!("cannot build the request: {error}")))?;
        let exchange = async {
            let response = self
                .client
                .request(request)
                .await
                .map_err(|error| unavailable(format!("the server is unreachable: {error}")))?;
            let status = response.status().as_u16();
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok()?.trim().parse::<u64>().ok());
            let notice = notice_in(response.headers(), bearer);
            let body = Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
                .collect()
                .await
                .map_err(|error| unavailable(format!("the answer was cut short: {error}")))?
                .to_bytes()
                .to_vec();
            Ok::<_, crate::outcome::Failure>((Answer { status, body }, retry_after, notice))
        };
        let (answer, retry_after, notice) = self
            .runtime
            .block_on(async { tokio::time::timeout(limit, exchange).await })
            .map_err(|_| unavailable("the server did not answer in time"))??;
        let failed = answer.status >= 500 && !says_frozen(&answer);
        self.notices.take(notice, !failed);
        if failed {
            if answer.status == 503 {
                return Ok(Tried::Busy(named_wait(&answer.body, retry_after)));
            }
            return Err(unavailable(format!(
                "the server answered {}",
                answer.status
            )));
        }
        Ok(Tried::Done(answer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_grows_is_capped_and_stays_within_the_budget() {
        let none = Duration::ZERO;
        let seconds = Duration::from_secs;
        for (tries, shortest) in [(1, 500), (2, 1_000), (3, 2_000), (4, 4_000)] {
            let shortest = Duration::from_millis(shortest);
            for random in [0, 1_234, u64::MAX] {
                let wait = wait_before(tries, None, none, random).expect("a wait");
                assert!(
                    (shortest..shortest * 3 / 2).contains(&wait),
                    "{tries} {wait:?}"
                );
            }
        }
        assert_eq!(wait_before(1, Some(3), none, 7), Some(seconds(3)));
        assert_eq!(wait_before(1, Some(3_600), none, 7), Some(seconds(10)));
        assert_eq!(wait_before(5, Some(0), none, 7), None);
        assert_eq!(wait_before(1, Some(10), seconds(49), 7), Some(seconds(10)));
        assert_eq!(wait_before(1, Some(10), seconds(50), 7), None);
    }
}
