use std::cell::{Cell, RefCell};
use std::time::Duration;

use hyper::Method;
use serde_json::{json, Value};

use crate::credentials::{Credential, CredentialStore};
use crate::http::{json_payload, Answer, Http, Payload, Tried, REQUEST_TIMEOUT};
use crate::objects::sha256_hex;
use crate::outcome::{
    unauthenticated, unavailable, Failure, Result, EXIT_REFUSED, EXIT_UNAUTHENTICATED,
};

const DEFAULT_INTERVAL: u64 = 5;
const DEFAULT_EXPIRES: u64 = 600;
const SLOW_DOWN_STEP: u64 = 5;

enum Source<'a> {
    Login(&'a dyn CredentialStore, String),
    ProjectToken,
}

pub struct Session<'a> {
    pub http: &'a Http,
    pub server: String,
    source: Source<'a>,
    credential: RefCell<Credential>,
    ended: Cell<bool>,
}

pub struct LoggedIn {
    pub id: String,
    pub older: Vec<String>,
    pub credential: Credential,
}

pub fn not_logged_in(server: &str) -> Failure {
    unauthenticated(format!(
        "not logged in to {server}; run napl-sync login --server {server}"
    ))
}

pub fn open_session<'a>(
    http: &'a Http,
    store: &'a dyn CredentialStore,
    server: &str,
    id: &str,
) -> Result<Session<'a>> {
    let credential = store
        .load(server, id)?
        .ok_or_else(|| not_logged_in(server))?;
    Ok(Session {
        http,
        server: server.to_string(),
        source: Source::Login(store, id.to_string()),
        credential: RefCell::new(credential),
        ended: Cell::new(false),
    })
}

pub fn token_session<'a>(http: &'a Http, server: &str, token: &str) -> Session<'a> {
    Session {
        http,
        server: server.to_string(),
        source: Source::ProjectToken,
        credential: RefCell::new(Credential {
            access: token.to_string(),
            refresh: String::new(),
            principal: Value::Null,
        }),
        ended: Cell::new(false),
    }
}

fn parsed(answer: &Answer) -> Result<Value> {
    serde_json::from_slice(&answer.body)
        .map_err(|_| unavailable("the server answered something that is not JSON"))
}

fn outcome_of(answer: &Answer) -> String {
    parsed(answer)
        .ok()
        .and_then(|body| body["outcome"].as_str().map(str::to_string))
        .unwrap_or_default()
}

fn text(body: &Value, key: &str) -> Result<String> {
    body[key]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| unavailable(format!("the answer has no `{key}`")))
}

fn credential_from(body: &Value) -> Result<Credential> {
    Ok(Credential {
        access: text(body, "accessToken")?,
        refresh: text(body, "refreshToken")?,
        principal: body["principal"].clone(),
    })
}

fn post_once(http: &Http, server: &str, path: &str, body: &Value) -> Result<Tried<Answer>> {
    let payload = json_payload(body.to_string().into_bytes());
    http.send_once(
        Method::POST,
        &format!("{server}{path}"),
        None,
        Some(&payload),
    )
}

fn post(http: &Http, server: &str, path: &str, body: &Value) -> Result<Answer> {
    http.retrying(|_| post_once(http, server, path, body))
}

fn denied(outcome: &str) -> Failure {
    Failure::new(
        "unauthenticated",
        EXIT_UNAUTHENTICATED,
        format!("login failed: {outcome}"),
    )
    .with("reason", json!(outcome))
}

fn sign_in_id(refresh: &str) -> String {
    sha256_hex(format!("napl-sync sign-in\n{refresh}").as_bytes())[..16].to_string()
}

pub fn login(
    http: &Http,
    store: &dyn CredentialStore,
    server: &str,
    announce: &mut dyn FnMut(&str),
) -> Result<LoggedIn> {
    let answer = post(
        http,
        server,
        "/v1/auth/device",
        &json!({"client": "napl-sync"}),
    )?;
    if answer.status != 200 {
        return Err(Failure::new(
            "refused",
            EXIT_REFUSED,
            format!(
                "{server} does not offer device login (status {})",
                answer.status
            ),
        ));
    }
    let device = parsed(&answer)?;
    let code = text(&device, "deviceCode")?;
    announce(&format!(
        "Open {} and enter the code {}",
        text(&device, "verificationUri")?,
        text(&device, "userCode")?
    ));
    let mut interval = device["interval"]
        .as_u64()
        .unwrap_or(DEFAULT_INTERVAL)
        .max(1);
    let expires = device["expiresIn"].as_u64().unwrap_or(DEFAULT_EXPIRES);
    let mut waited = 0;
    let mut polls = 0;
    let mut busy = false;
    while waited < expires {
        std::thread::sleep(Duration::from_secs(interval));
        waited += interval;
        polls += 1;
        let poll = post_once(http, server, "/v1/auth/token", &json!({"deviceCode": code}))?;
        let Tried::Done(answer) = poll else {
            busy = true;
            continue;
        };
        busy = false;
        if answer.status == 200 {
            let credential = credential_from(&parsed(&answer)?)?;
            let id = sign_in_id(&credential.refresh);
            let _guard = store.lock()?;
            let older = store
                .sign_ins(server)?
                .into_iter()
                .map(|sign_in| sign_in.id)
                .collect();
            store.save(server, &id, &credential)?;
            return Ok(LoggedIn {
                id,
                older,
                credential,
            });
        }
        match outcome_of(&answer).as_str() {
            "authorization-pending" => {}
            "slow-down" => interval += SLOW_DOWN_STEP,
            other => return Err(denied(other)),
        }
    }
    if busy {
        return Err(unavailable(format!(
            "the server answered 503 to the last of {polls} tries to sign in"
        )));
    }
    Err(denied("expired-token"))
}

impl Session<'_> {
    pub fn principal(&self) -> Value {
        self.credential.borrow().principal.clone()
    }

    pub fn ended(&self) -> bool {
        self.ended.get()
    }

    pub(crate) fn token(&self) -> String {
        self.credential.borrow().access.clone()
    }

    pub(crate) fn refused_again(&self) -> Failure {
        self.ended.set(true);
        unauthenticated("the server refused a freshly refreshed token")
    }

    pub(crate) fn refresh(&self, stale: &str) -> Result<()> {
        let Source::Login(store, id) = &self.source else {
            return Err(unauthenticated(
                "the server refused the token in NAPL_SYNC_TOKEN",
            ));
        };
        let _guard = store.lock()?;
        let current = store
            .load(&self.server, id)?
            .ok_or_else(|| unauthenticated("logged out while syncing"))?;
        if current.access != stale {
            *self.credential.borrow_mut() = current;
            return Ok(());
        }
        store.save(&self.server, id, &current)?;
        let answer = post(
            self.http,
            &self.server,
            "/v1/auth/refresh",
            &json!({"refreshToken": current.refresh}),
        )?;
        if answer.status >= 500 {
            return Err(unavailable(format!(
                "the server answered {} to a refresh of the login",
                answer.status
            )));
        }
        if answer.status != 200 {
            self.ended.set(answer.status == 401);
            return Err(unauthenticated(
                "the login has expired; run napl-sync login again",
            ));
        }
        let fresh = credential_from(&parsed(&answer)?)?;
        *self.credential.borrow_mut() = fresh.clone();
        store.save(&self.server, id, &fresh)
    }

    pub fn send(&self, method: Method, path: &str, payload: Option<&Payload>) -> Result<Answer> {
        self.http
            .retrying(|_| self.send_once(method.clone(), path, payload))
    }

    pub fn send_unrepeated(
        &self,
        method: Method,
        path: &str,
        payload: Option<&Payload>,
    ) -> Result<Answer> {
        match self.send_once(method, path, payload)? {
            Tried::Done(answer) => Ok(answer),
            Tried::Busy(_) => Err(unavailable(
                "the server answered 503 and may have made what was asked for, so it was not asked again",
            )),
        }
    }

    pub fn send_once(
        &self,
        method: Method,
        path: &str,
        payload: Option<&Payload>,
    ) -> Result<Tried<Answer>> {
        self.send_once_within(method, path, payload, REQUEST_TIMEOUT)
    }

    pub(crate) fn send_once_within(
        &self,
        method: Method,
        path: &str,
        payload: Option<&Payload>,
        limit: Duration,
    ) -> Result<Tried<Answer>> {
        let url = format!("{}{path}", self.server);
        let send = |method: Method| {
            let token = self.token();
            let tried = self
                .http
                .send_once_within(method, &url, Some(&token), payload, limit);
            tried.map(|tried| (token, tried))
        };
        let (token, tried) = send(method.clone())?;
        if !matches!(&tried, Tried::Done(answer) if answer.status == 401) {
            return Ok(tried);
        }
        self.refresh(&token)?;
        let (_, tried) = send(method)?;
        if matches!(&tried, Tried::Done(answer) if answer.status == 401) {
            return Err(self.refused_again());
        }
        Ok(tried)
    }
}
