use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::{Method, Request};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use tokio::runtime::Runtime;

use crate::outcome::{unavailable, Result};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

pub struct Http {
    pub runtime: Runtime,
    client: Client<HttpsConnector<HttpConnector>, Full<Bytes>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub status: u16,
    pub body: Vec<u8>,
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

fn says_frozen(answer: &Answer) -> bool {
    answer.status == 503
        && serde_json::from_slice::<serde_json::Value>(&answer.body)
            .is_ok_and(|body| body["outcome"] == "frozen")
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
    Ok(Http { runtime, client })
}

impl Http {
    pub fn send(
        &self,
        method: Method,
        url: &str,
        bearer: Option<&str>,
        payload: Option<&Payload>,
    ) -> Result<Answer> {
        let mut request = Request::builder().method(method).uri(url);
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
            let body = Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
                .collect()
                .await
                .map_err(|error| unavailable(format!("the answer was cut short: {error}")))?
                .to_bytes()
                .to_vec();
            Ok::<Answer, crate::outcome::Failure>(Answer { status, body })
        };
        let answer = self
            .runtime
            .block_on(async { tokio::time::timeout(REQUEST_TIMEOUT, exchange).await })
            .map_err(|_| unavailable("the server did not answer in time"))??;
        if answer.status >= 500 && !says_frozen(&answer) {
            return Err(unavailable(format!(
                "the server answered {}",
                answer.status
            )));
        }
        Ok(answer)
    }
}
