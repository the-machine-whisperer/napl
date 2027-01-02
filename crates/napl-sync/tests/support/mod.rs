#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use napl_store::store_hash::{canonical_json, ObjectKind};
use napl_store::store_io::publish_object;
use napl_sync::app::{run, Env};
use napl_sync::config::data_dir;
use napl_sync::contract::CONTRACT;
use napl_sync::outcome::Reply;
use napl_sync::Filter;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const MARKER: &str = "SECRET-MARKER";

pub fn filter() -> Box<Filter> {
    Box::new(|text: &str| {
        if text.contains(MARKER) {
            vec!["test-rule".to_string()]
        } else {
            Vec::new()
        }
    })
}

pub fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn kind_and_body(envelope: &[u8]) -> (String, Value) {
    let newline = envelope.iter().position(|b| *b == b'\n').expect("header");
    let header = std::str::from_utf8(&envelope[..newline]).expect("utf8");
    let kind = header.split(' ').nth(1).expect("kind").to_string();
    let body = serde_json::from_slice(&envelope[newline + 1..]).unwrap_or(Value::Null);
    (kind, body)
}

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub head: Vec<String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct Fault {
    pub method: &'static str,
    pub path: &'static str,
    pub times: usize,
    pub status: u16,
    pub outcome: &'static str,
    pub seconds: Option<u64>,
    pub in_header: bool,
    pub carried_out: bool,
    pub moves: Option<(String, String)>,
}

pub const FAULT_BODY: &str = "text-of-the-faulty-answer";

#[derive(Default)]
pub struct State {
    pub objects: BTreeMap<String, Vec<u8>>,
    pub refs: BTreeMap<String, String>,
    pub records: BTreeMap<String, Value>,
    pub version: u64,
    pub log: Vec<Request>,
    pub approved: BTreeSet<String>,
    pub access: String,
    pub refresh: String,
    pub serial: u64,
    pub polls: u64,
    pub race: Option<(String, String)>,
    pub grants: BTreeSet<String>,
    pub invitations: Vec<Value>,
    pub minted: Vec<Value>,
    pub not_owner: bool,
    pub frozen: bool,
    pub suspended: bool,
    pub over_quota: bool,
    pub faults: Vec<Fault>,
    pub claims_missing: Vec<String>,
    pub answer_headers: Vec<String>,
    pub invited: VecDeque<(&'static str, Vec<&'static str>)>,
    pub chains: Vec<Chain>,
    pub hosted: BTreeMap<String, Hosted>,
    pub batch: Option<(usize, usize)>,
}

#[derive(Debug, Clone, Default)]
pub struct Chain {
    pub principal: String,
    pub projects: Vec<String>,
    pub access: String,
    pub refresh: String,
    pub ended: bool,
}

#[derive(Debug, Default)]
pub struct Hosted {
    pub objects: BTreeMap<String, Vec<u8>>,
    pub refs: BTreeMap<String, String>,
    pub records: BTreeMap<String, Value>,
    pub version: u64,
}

impl State {
    fn limited(&self) -> bool {
        !self.invited.is_empty() || !self.chains.is_empty()
    }

    fn live(&self, access: &str) -> Option<Chain> {
        self.chains
            .iter()
            .find(|chain| !chain.ended && chain.access == access)
            .cloned()
    }

    fn swap(&mut self, project: &str) {
        let hosted = self.hosted.entry(project.to_string()).or_default();
        std::mem::swap(&mut self.objects, &mut hosted.objects);
        std::mem::swap(&mut self.refs, &mut hosted.refs);
        std::mem::swap(&mut self.records, &mut hosted.records);
        std::mem::swap(&mut self.version, &mut hosted.version);
    }
}

fn tokens_of(state: &mut State, at: usize) -> (u16, Vec<u8>) {
    state.serial += 1;
    let serial = state.serial;
    let chain = &mut state.chains[at];
    chain.access = format!("access-{serial}");
    chain.refresh = format!("refresh-{serial}");
    ok(
        json!({"accessToken": chain.access, "refreshToken": chain.refresh, "expiresIn": 3600, "principal": chain.principal}),
    )
}

fn chain_route(
    state: &mut State,
    base: &str,
    path: &str,
    bearer: &str,
    body: &[u8],
) -> (u16, Vec<u8>) {
    let given: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    match path {
        "/v1/auth/token" => {
            state.polls += 1;
            if state.polls < 2 {
                return error(400, "authorization-pending");
            }
            let Some((principal, projects)) = state.invited.pop_front() else {
                return error(400, "expired-token");
            };
            state.chains.push(Chain {
                principal: principal.to_string(),
                projects: projects.iter().map(|project| project.to_string()).collect(),
                ..Chain::default()
            });
            tokens_of(state, state.chains.len() - 1)
        }
        "/v1/auth/refresh" => {
            let found = state
                .chains
                .iter()
                .position(|chain| !chain.ended && given["refreshToken"] == chain.refresh.as_str());
            match found {
                Some(at) => tokens_of(state, at),
                None => error(401, "unauthenticated"),
            }
        }
        _ => {
            let Some(chain) = state.live(bearer) else {
                return error(401, "unauthenticated");
            };
            match path {
                "/v1/auth/revoke" => {
                    for held in &mut state.chains {
                        held.ended |= held.access == bearer;
                    }
                    (204, Vec::new())
                }
                "/v1/auth/me" => {
                    let projects: Vec<Value> = chain
                        .projects
                        .iter()
                        .map(|project| json!({"project": project, "role": "owner"}))
                        .collect();
                    ok(json!({"principal": chain.principal, "projects": projects}))
                }
                "/v1/auth/web-links" => {
                    let named = given["project"].as_str();
                    if named.is_some_and(|named| !chain.projects.iter().any(|one| one == named)) {
                        return error(404, "project-absent");
                    }
                    ok(json!({"v": 1, "url": format!("{base}/app/sign-in"), "expiresIn": 300}))
                }
                _ => error(404, "usage"),
            }
        }
    }
}

pub struct Fake {
    pub url: String,
    state: Arc<Mutex<State>>,
}

impl Fake {
    pub fn start() -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        let base = url.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = shared.clone();
                let base = base.clone();
                std::thread::spawn(move || serve(stream, &shared, &base));
            }
        });
        Fake { url, state }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("state")
    }

    pub fn mark(&self) -> usize {
        self.state().log.len()
    }

    pub fn since(&self, mark: usize) -> Vec<Request> {
        self.state().log[mark..].to_vec()
    }

    pub fn sent_bytes(&self, needle: &str) -> bool {
        self.state()
            .log
            .iter()
            .any(|request| String::from_utf8_lossy(&request.body).contains(needle))
    }
}

pub fn writes(requests: &[Request]) -> Vec<String> {
    requests
        .iter()
        .filter(|request| request.method != "GET")
        .map(|request| format!("{} {}", request.method, request.path))
        .collect()
}

fn serve(mut stream: TcpStream, state: &Arc<Mutex<State>>, base: &str) {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let (head_end, length) = loop {
        let read = stream.read(&mut chunk).unwrap_or(0);
        if read == 0 {
            return;
        }
        raw.extend_from_slice(&chunk[..read]);
        if let Some(at) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..at]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            break (at + 4, length);
        }
    };
    while raw.len() < head_end + length {
        let read = stream.read(&mut chunk).unwrap_or(0);
        if read == 0 {
            return;
        }
        raw.extend_from_slice(&chunk[..read]);
    }
    let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
    let mut words = head.split_whitespace();
    let method = words.next().unwrap_or_default().to_string();
    let path = words.next().unwrap_or_default().to_string();
    let bearer = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("authorization")
                .then(|| value.trim().trim_start_matches("Bearer ").to_string())
        })
        .unwrap_or_default();
    let body = raw[head_end..head_end + length].to_vec();
    let (status, answer, retry_after, added) = {
        let mut state = state.lock().expect("state");
        state.log.push(Request {
            method: method.clone(),
            path: path.clone(),
            head: head
                .lines()
                .skip(1)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect(),
            body: body.clone(),
        });
        let added: String = state
            .answer_headers
            .iter()
            .map(|line| format!("{line}\r\n"))
            .collect();
        let (status, answer, retry_after) = match take_fault(&mut state, &method, &path) {
            Some(fault) => {
                if fault.carried_out {
                    route(&mut state, base, &method, &path, &bearer, &body);
                }
                if let Some((reference, value)) = fault.moves.clone() {
                    state.version += 1;
                    state.refs.insert(reference, value);
                }
                faulty(&fault)
            }
            None => {
                let (status, answer) = route(&mut state, base, &method, &path, &bearer, &body);
                (status, answer, None)
            }
        };
        (status, answer, retry_after, added)
    };
    if status == 0 {
        return;
    }
    let named = retry_after.map_or(String::new(), |seconds| {
        format!("retry-after: {seconds}\r\n")
    });
    let header = format!(
        "HTTP/1.1 {status} X\r\n{named}{added}content-length: {}\r\nconnection: close\r\n\r\n",
        answer.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(&answer);
}

fn take_fault(state: &mut State, method: &str, path: &str) -> Option<Fault> {
    let fault = state.faults.iter_mut().find(|fault| {
        fault.times > 0
            && fault.method == method
            && (path.ends_with(fault.path)
                || (fault.path.ends_with('/') && path.contains(fault.path)))
    })?;
    fault.times -= 1;
    Some(fault.clone())
}

fn faulty(fault: &Fault) -> (u16, Vec<u8>, Option<u64>) {
    let mut body = json!({
        "v": 1, "contractVersion": CONTRACT, "status": fault.status,
        "outcome": fault.outcome, "detail": FAULT_BODY,
    });
    if let Some(seconds) = fault.seconds.filter(|_| !fault.in_header) {
        body["retryAfterSeconds"] = json!(seconds);
    }
    let header = fault.seconds.filter(|_| fault.in_header);
    (fault.status, body.to_string().into_bytes(), header)
}

fn error(status: u16, outcome: &str) -> (u16, Vec<u8>) {
    (
        status,
        json!({"v": 1, "contractVersion": CONTRACT, "status": status, "outcome": outcome, "detail": outcome})
            .to_string()
            .into_bytes(),
    )
}

fn closure_missing(missing: &[String]) -> (u16, Vec<u8>) {
    let body = json!({
        "v": 1, "contractVersion": CONTRACT, "status": 422, "outcome": "closure-missing",
        "detail": "objects of the closure are not stored", "missing": missing,
    });
    (422, body.to_string().into_bytes())
}

fn ok(body: Value) -> (u16, Vec<u8>) {
    (200, body.to_string().into_bytes())
}

fn issue(state: &mut State) -> (u16, Vec<u8>) {
    state.serial += 1;
    state.access = format!("access-{}", state.serial);
    state.refresh = format!("refresh-{}", state.serial);
    ok(
        json!({"accessToken": state.access, "refreshToken": state.refresh, "expiresIn": 3600, "principal": "p-1"}),
    )
}

fn auth_route(
    state: &mut State,
    base: &str,
    path: &str,
    bearer: &str,
    body: &[u8],
) -> (u16, Vec<u8>) {
    let given: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if state.limited() && path != "/v1/auth/device" && !state.grants.contains(bearer) {
        return chain_route(state, base, path, bearer, body);
    }
    match path {
        "/v1/auth/device" => ok(json!({
            "deviceCode": "dc-1", "userCode": "BCDF-GHJK",
            "verificationUri": format!("{base}/device"), "interval": 1, "expiresIn": 30,
        })),
        "/v1/auth/token" => {
            state.polls += 1;
            if state.polls < 2 {
                error(400, "authorization-pending")
            } else {
                issue(state)
            }
        }
        "/v1/auth/refresh" if given["refreshToken"] == state.refresh.as_str() => issue(state),
        "/v1/auth/refresh" => error(401, "unauthenticated"),
        "/v1/auth/revoke" if bearer == state.access => (204, Vec::new()),
        "/v1/auth/me" if state.grants.contains(bearer) => {
            ok(json!({"principal": "grant", "projects": [{"project": "demo", "role": "ci"}]}))
        }
        "/v1/auth/me" if bearer == state.access => {
            ok(json!({"principal": "p-1", "projects": [{"project": "demo", "role": "owner"}]}))
        }
        _ => error(401, "unauthenticated"),
    }
}

fn hashes(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn required(state: &State, name: &str) -> Vec<String> {
    let Some(envelope) = state.objects.get(name) else {
        return Vec::new();
    };
    let (kind, body) = kind_and_body(envelope);
    let text = |value: &Value| value.as_str().map(str::to_string);
    match kind.as_str() {
        "snapshot" => hashes(&body["parents"])
            .into_iter()
            .chain(body["root"].as_object().into_iter().flat_map(|root| {
                root.values()
                    .flat_map(|entry| [text(&entry["moduleState"]), text(&entry["eventHead"])])
                    .flatten()
                    .collect::<Vec<String>>()
            }))
            .collect(),
        "module-state" => [text(&body["promptBlob"]), text(&body["blockIndex"])]
            .into_iter()
            .chain(body["targets"].as_object().into_iter().flat_map(|targets| {
                targets
                    .values()
                    .map(|target| text(&target["generatedTree"]))
                    .collect::<Vec<Option<String>>>()
            }))
            .flatten()
            .collect(),
        "tree" => body["entries"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| entry["kind"] == "dir")
            .filter_map(|entry| text(&entry["hash"]))
            .collect(),
        "proposal" => text(&body["base"]).into_iter().collect(),
        _ => Vec::new(),
    }
}

fn descends(state: &State, next: &str, ancestor: &str) -> bool {
    let mut queue = VecDeque::from([next.to_string()]);
    while let Some(name) = queue.pop_front() {
        let Some(envelope) = state.objects.get(&name) else {
            continue;
        };
        let (_, body) = kind_and_body(envelope);
        for parent in hashes(&body["parents"]) {
            if parent == ancestor {
                return true;
            }
            queue.push_back(parent);
        }
    }
    false
}

fn conflict(state: &State, reference: &str, reason: &str) -> (u16, Vec<u8>) {
    let body = json!({
        "v": 1, "contractVersion": CONTRACT, "status": 409, "outcome": "cas-conflict", "detail": reason,
        "current": state.refs.get(reference), "version": state.version, "reason": reason,
    });
    (409, body.to_string().into_bytes())
}

fn cas(state: &mut State, reference: &str, body: &[u8]) -> (u16, Vec<u8>) {
    let request: Value = serde_json::from_slice(body).expect("cas body");
    if let Some((racing, value)) = state.race.take() {
        if racing == reference {
            state.version += 1;
            state.refs.insert(racing, value);
        }
    }
    let expected = request["expected"].as_str().map(str::to_string);
    let next = request["next"].as_str().map(str::to_string);
    let mut wanted: VecDeque<String> = hashes(&request["closure"]).into_iter().collect();
    wanted.extend(hashes(&request["decisions"]));
    wanted.extend(next.clone());
    let mut seen = BTreeSet::new();
    let mut missing = state.claims_missing.clone();
    while let Some(name) = wanted.pop_front() {
        if !seen.insert(name.clone()) {
            continue;
        }
        if !state.objects.contains_key(&name) {
            missing.push(name);
            continue;
        }
        wanted.extend(required(state, &name));
    }
    if !missing.is_empty() {
        return closure_missing(&missing);
    }
    for promised in hashes(&request["promised"]) {
        if state.objects.contains_key(&promised) {
            return error(422, "promised-uploaded");
        }
        if seen.contains(&promised) {
            return error(422, "promised-invalid");
        }
    }
    let current = state.refs.get(reference).cloned();
    if current != expected {
        return conflict(state, reference, "stale-expected");
    }
    if let Some(listed) = request.get("records") {
        let missing: Vec<String> = listed
            .as_object()
            .expect("records")
            .values()
            .flat_map(hashes)
            .filter(|name| !state.objects.contains_key(name))
            .collect();
        if !missing.is_empty() {
            return closure_missing(&missing);
        }
        state.records.insert(reference.to_string(), listed.clone());
        if current == next {
            return ok(json!({"v": 1, "ref": reference, "value": next, "version": state.version}));
        }
    }
    if reference.starts_with("branches/") {
        if let (Some(old), Some(new)) = (&current, &next) {
            if !descends(state, new, old) {
                return conflict(state, reference, "non-fast-forward");
            }
        }
    }
    state.version += 1;
    match &next {
        Some(value) => state.refs.insert(reference.to_string(), value.clone()),
        None => state.refs.remove(reference),
    };
    ok(json!({"v": 1, "ref": reference, "value": next, "version": state.version}))
}

fn put(state: &mut State, name: &str, bytes: &[u8]) -> (u16, Vec<u8>) {
    if hex(bytes) != name {
        return error(422, "envelope-invalid");
    }
    let (kind, body) = kind_and_body(bytes);
    if matches!(
        kind.as_str(),
        "line-map" | "claim-lines" | "verdict-detail" | "surface" | "receipt"
    ) {
        return error(422, "kind-not-syncable");
    }
    if kind == "proposal" && !state.approved.contains(name) {
        return error(422, "draft-not-syncable");
    }
    if kind == "decision" && body["outcome"] == "approved" {
        if body["at"].as_str().is_none() || body["principal"].is_null() {
            return error(422, "decision-invalid");
        }
        if let Some(subject) = body["subject"]["id"].as_str() {
            state.approved.insert(subject.to_string());
        }
    }
    let stored = if state
        .objects
        .insert(name.to_string(), bytes.to_vec())
        .is_some()
    {
        "exists"
    } else {
        "created"
    };
    ok(json!({"v": 1, "name": name, "kind": kind, "stored": stored}))
}

pub const BATCH: (usize, usize) = (256, 16 * 1024 * 1024 + 64 * 1024);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub name: String,
    pub relayed: bool,
    pub bytes: Vec<u8>,
}

pub fn parts_of(body: &[u8]) -> Option<Vec<Part>> {
    let mut parts = Vec::new();
    let mut rest = body;
    while !rest.is_empty() {
        let end = rest.iter().take(100).position(|byte| *byte == b'\n')?;
        let words: Vec<&str> = std::str::from_utf8(&rest[..end]).ok()?.split(' ').collect();
        let (name, length, relayed) = match words[..] {
            [name, length] => (name, length, false),
            [name, length, "relayed"] => (name, length, true),
            _ => return None,
        };
        let hex_name = name.len() == 64
            && name
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        let size: usize = length.parse().ok()?;
        if !hex_name || size.to_string() != length || rest.len() - end - 1 < size {
            return None;
        }
        parts.push(Part {
            name: name.to_string(),
            relayed,
            bytes: rest[end + 1..end + 1 + size].to_vec(),
        });
        rest = &rest[end + 1 + size..];
    }
    (!parts.is_empty()).then_some(parts)
}

fn batch(state: &mut State, body: &[u8]) -> (u16, Vec<u8>) {
    let Some(limits) = state.batch else {
        return error(400, "usage");
    };
    let Some(parts) = parts_of(body) else {
        return error(400, "usage");
    };
    if parts.len() > limits.0 || body.len() > limits.1 {
        return error(413, "resource-limit");
    }
    let mut unanswered = false;
    let results: Vec<Value> = parts
        .iter()
        .map_while(|part| {
            let query = if part.relayed { "?relayed=true" } else { "" };
            let path = format!("/v1/p/demo/objects/{}{query}", part.name);
            let (status, answer) = match take_fault(state, "PUT", &path) {
                Some(fault) => {
                    if fault.carried_out {
                        put(state, &part.name, &part.bytes);
                    }
                    if fault.status == 0 {
                        unanswered = true;
                        return None;
                    }
                    let (status, answer, _) = faulty(&fault);
                    (status, answer)
                }
                None if state.over_quota => stopped(413, "quota-exceeded"),
                None => put(state, &part.name, &part.bytes),
            };
            let answer: Value = serde_json::from_slice(&answer).expect("an answer");
            Some(json!({"name": part.name, "status": status, "body": answer}))
        })
        .collect();
    if unanswered {
        return (0, Vec::new());
    }
    ok(json!({"v": 1, "results": results}))
}

fn stopped(status: u16, outcome: &str) -> (u16, Vec<u8>) {
    (
        status,
        json!({"v": 1, "status": status, "outcome": outcome, "message": format!("the project demo is {outcome}")})
            .to_string()
            .into_bytes(),
    )
}

fn owner_route(
    state: &mut State,
    base: &str,
    rest: &str,
    bearer: &str,
    body: &[u8],
) -> (u16, Vec<u8>) {
    if state.not_owner || state.grants.contains(bearer) {
        return error(403, "forbidden");
    }
    let request: Value = serde_json::from_slice(body).expect("owner body");
    if rest == "invitations" {
        state.invitations.push(request);
        return ok(
            json!({"v": 1, "url": format!("{base}/invite/single-use"), "expiresIn": 604800}),
        );
    }
    state.minted.push(request);
    let token = format!("minted-{}-{}", state.minted.len(), "c0ffee".repeat(6));
    state.grants.insert(token.clone());
    ok(json!({"v": 1, "token": token}))
}

fn route(
    state: &mut State,
    base: &str,
    method: &str,
    path: &str,
    bearer: &str,
    body: &[u8],
) -> (u16, Vec<u8>) {
    if path.starts_with("/v1/auth/") {
        return auth_route(state, base, path, bearer, body);
    }
    if state.limited() {
        let chain = state.live(bearer);
        if chain.is_none() && !state.grants.contains(bearer) {
            return error(401, "unauthenticated");
        }
        let Some((project, rest)) = path
            .strip_prefix("/v1/p/")
            .and_then(|rest| rest.split_once('/'))
        else {
            return error(404, "project-absent");
        };
        if chain.is_some_and(|chain| !chain.projects.iter().any(|one| one == project)) {
            return error(404, "project-absent");
        }
        state.swap(project);
        let answer = project_route(state, base, method, rest, bearer, body);
        state.swap(project);
        return answer;
    }
    if bearer != state.access && !state.grants.contains(bearer) {
        return error(401, "unauthenticated");
    }
    let Some(rest) = path.strip_prefix("/v1/p/demo/") else {
        return error(404, "project-absent");
    };
    project_route(state, base, method, rest, bearer, body)
}

fn project_route(
    state: &mut State,
    base: &str,
    method: &str,
    rest: &str,
    bearer: &str,
    body: &[u8],
) -> (u16, Vec<u8>) {
    if state.suspended {
        return stopped(403, "suspended");
    }
    if state.frozen && method != "GET" && rest != "objects:missing" {
        return stopped(503, "frozen");
    }
    if state.over_quota && method == "PUT" {
        return stopped(413, "quota-exceeded");
    }
    if rest == "invitations" || rest == "tokens" {
        return owner_route(state, base, rest, bearer, body);
    }
    if rest == "objects:missing" {
        let request: Value = serde_json::from_slice(body).expect("missing body");
        let missing: Vec<String> = hashes(&request["names"])
            .into_iter()
            .filter(|name| !state.objects.contains_key(name))
            .collect();
        return ok(json!({"v": 1, "missing": missing}));
    }
    if rest == "objects" && method == "POST" {
        return batch(state, body);
    }
    if let Some(name) = rest.strip_prefix("objects/") {
        let name = name.trim_end_matches("?relayed=true");
        return match method {
            "PUT" => put(state, name, body),
            _ => match state.objects.get(name) {
                Some(bytes) => (200, bytes.clone()),
                None => error(404, "object-absent"),
            },
        };
    }
    if rest == "refs" {
        let refs: Vec<Value> = state
            .refs
            .iter()
            .map(|(name, value)| json!({"ref": name, "value": value, "version": state.version}))
            .collect();
        let mut listed = json!({"v": 1, "refs": refs, "version": state.version});
        if let Some((objects, bytes)) = state.batch {
            listed["batch"] = json!({"maxObjects": objects, "maxBytes": bytes});
        }
        return ok(listed);
    }
    let Some(reference) = rest.strip_prefix("refs/") else {
        return error(400, "usage");
    };
    match reference.strip_suffix(":cas") {
        Some(name) => cas(state, name, body),
        None => {
            let mut entry = json!({"v": 1, "ref": reference, "value": state.refs.get(reference), "version": state.version});
            if let Some(listed) = state.records.get(reference) {
                entry["records"] = listed.clone();
            }
            ok(entry)
        }
    }
}

pub struct Repo {
    pub dir: tempfile::TempDir,
    pub config: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Commit {
    pub snapshot: String,
    pub prompt: String,
    pub code: String,
    pub attribution: String,
    pub state: String,
}

impl Repo {
    pub fn new() -> Repo {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("config");
        std::fs::create_dir_all(dir.path().join(".git")).expect("git dir");
        std::fs::create_dir_all(dir.path().join(".napl/store")).expect("store");
        std::fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/main\n").expect("git head");
        let pin = json!({"v": 1, "napl": "*", "contract": CONTRACT});
        std::fs::write(dir.path().join(".napl/requires.json"), pin.to_string()).expect("pin");
        Repo { dir, config }
    }

    pub fn clone_of(other: &Repo) -> Repo {
        let repo = Repo::new();
        copy_tree(
            &other.dir.path().join(".napl"),
            &repo.dir.path().join(".napl"),
        );
        copy_tree(&other.config, &repo.config);
        repo
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn store(&self) -> PathBuf {
        self.path().join(".napl/store")
    }

    pub fn head(&self) -> Option<String> {
        std::fs::read_to_string(self.store().join("HEAD"))
            .ok()
            .map(|text| text.trim().to_string())
    }

    pub fn set_head(&self, snapshot: &str) {
        std::fs::write(self.store().join("HEAD"), format!("{snapshot}\n")).expect("head");
    }

    pub fn object(&self, kind: ObjectKind, payload: &[u8]) -> String {
        publish_object(&self.store(), kind, payload, "test").expect("publish")
    }

    pub fn json(&self, kind: ObjectKind, body: &Value) -> String {
        self.object(kind, &canonical_json(body))
    }

    pub fn commit(&self, prompt: &str, code: &str) -> Commit {
        let parents: Vec<String> = self.head().into_iter().collect();
        let prompt_blob = self.object(ObjectKind::Blob, prompt.as_bytes());
        let code_blob = self.object(ObjectKind::Blob, code.as_bytes());
        let attribution = self.object(
            ObjectKind::Blob,
            format!("{{\"lines\":\"{}\"}}", hex(code.as_bytes())).as_bytes(),
        );
        let index = self.json(ObjectKind::BlockIndex, &json!({"of": prompt_blob}));
        let tree = self.json(
            ObjectKind::Tree,
            &json!({"entries": [{"name": "lib.rs", "kind": "file", "hash": code_blob, "mode": 33188}]}),
        );
        let state = self.json(
            ObjectKind::ModuleState,
            &json!({
                "promptBlob": prompt_blob, "blockIndex": index,
                "targets": {"rust": {"generatedTree": tree, "attribution": attribution}},
            }),
        );
        let event = self.json(
            ObjectKind::Event,
            &json!({
                "parents": [], "module": "greet", "ordinal": 1, "timestamp": "2026-12-26T00:00:00Z",
                "engine": "", "stateAfter": state, "payload": {"kind": "audit", "fields": {"noop": true}},
            }),
        );
        let snapshot = self.json(
            ObjectKind::Snapshot,
            &json!({
                "parents": parents, "seq": 1,
                "root": {"greet": {"moduleState": state, "eventHead": event}},
            }),
        );
        self.set_head(&snapshot);
        Commit {
            snapshot,
            prompt: prompt_blob,
            code: code_blob,
            attribution,
            state,
        }
    }

    pub fn env(&self) -> Env {
        let mut vars = BTreeMap::new();
        vars.insert(
            "XDG_CONFIG_HOME".to_string(),
            self.config.display().to_string(),
        );
        vars.insert(
            "XDG_DATA_HOME".to_string(),
            self.path().join("data").display().to_string(),
        );
        vars.insert("NAPL_SYNC_CREDENTIALS".to_string(), "file".to_string());
        Env {
            cwd: self.path().to_path_buf(),
            vars,
            exe: PathBuf::from("/usr/bin/napl-sync"),
        }
    }

    pub fn run(&self, args: &[&str]) -> Reply {
        let argv: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        run(&argv, &self.env(), Some(filter().as_ref()))
    }

    pub fn decided_here(&self, decision: &str) {
        let data = data_dir(&self.env().vars, self.path()).expect("data dir");
        std::fs::create_dir_all(data.join("decisions")).expect("decisions");
        std::fs::write(data.join(format!("decisions/{decision}.json")), "{}").expect("decision");
    }

    pub fn sync_state(&self) -> Value {
        serde_json::from_slice(
            &std::fs::read(self.path().join(".napl/sync-state.json")).expect("sync state"),
        )
        .expect("json")
    }

    pub fn logged_in(fake: &Fake) -> Repo {
        let repo = Repo::new();
        let login = repo.run(&["login", "--server", &fake.url]);
        assert_eq!(login.exit_code, 0, "{}", login.body);
        let link = repo.run(&["link", "--project", "demo"]);
        assert_eq!(link.exit_code, 0, "{}", link.body);
        repo
    }
}

pub fn decision(repo: &Repo, subject: &str, principal: &str) -> String {
    repo.json(
        ObjectKind::Decision,
        &json!({"v": 1, "subject": {"kind": "proposal", "id": subject}, "outcome": "approved",
                "principal": principal, "surface": "tty", "at": "2026-01-01T00:00:00Z"}),
    )
}

pub fn proposal_object(repo: &Repo, id: &str, base: &str, prompt: &str) -> String {
    repo.json(
        ObjectKind::Proposal,
        &json!({"v": 1, "id": id, "base": base, "basePrompt": prompt, "resultPrompt": prompt,
                "module": "greet", "modulePath": "greet.napl", "ops": [], "rationale": id, "promptRefs": []}),
    )
}

pub fn listed(repo: &Repo, path: &str, names: &[&String]) {
    let file = repo.store().join(path);
    std::fs::create_dir_all(file.parent().expect("a record directory")).expect("records");
    let lines: String = names.iter().map(|name| format!("{name}\n")).collect();
    std::fs::write(file, lines).expect("a record");
}

pub fn pending(repo: &Repo, id: &str, base: &str, prompt: &str) -> String {
    let object = proposal_object(repo, id, base, prompt);
    let approval = decision(repo, &object, "a teammate");
    listed(repo, &format!("proposals/{id}"), &[&object, &approval]);
    object
}

pub struct Landing {
    pub commit: Commit,
    pub mine: String,
    pub theirs: String,
    pub proposal: String,
    pub provenance: String,
}

pub fn land(repo: &Repo, id: &str, sentence: &str) -> Landing {
    let base = repo.head().expect("a head");
    let commit = repo.commit(
        &format!("# Greet\n{sentence}\n"),
        &format!("// {sentence}\n"),
    );
    let prompt = repo.object(ObjectKind::Blob, format!("# Before {id}\n").as_bytes());
    let proposal = proposal_object(repo, id, &base, &prompt);
    let (mine, theirs) = (
        decision(repo, &proposal, "me"),
        decision(repo, &proposal, "them"),
    );
    repo.decided_here(&mine);
    let provenance = repo.json(
        ObjectKind::Provenance,
        &json!({"v": 1, "transition": commit.state, "proposals": [proposal], "decisions": [mine, theirs]}),
    );
    listed(
        repo,
        &format!("provenance/{}", commit.state),
        &[&provenance],
    );
    Landing {
        commit,
        mine,
        theirs,
        proposal,
        provenance,
    }
}

fn copy_tree(from: &Path, to: &Path) {
    let Ok(entries) = std::fs::read_dir(from) else {
        return;
    };
    std::fs::create_dir_all(to).expect("dir");
    for entry in entries.flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("copy");
        }
    }
}

pub struct Ran {
    pub code: i32,
    pub body: Value,
    pub out: String,
    pub err: String,
}

impl Ran {
    pub fn shows(&self, needle: &str) -> bool {
        self.out.contains(needle) || self.err.contains(needle)
    }
}

pub fn command(repo: &Repo, args: &[&str], vars: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_napl-sync"));
    command
        .args(args)
        .current_dir(repo.path())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", repo.path().join("home"))
        .env("XDG_CONFIG_HOME", &repo.config)
        .env("XDG_DATA_HOME", repo.path().join("data"))
        .env("NAPL_SYNC_CREDENTIALS", "file")
        .envs(vars.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

pub fn ran(mut command: Command) -> Ran {
    let output = command.output().expect("napl-sync runs");
    let out = String::from_utf8_lossy(&output.stdout).into_owned();
    let err = String::from_utf8_lossy(&output.stderr).into_owned();
    let answer = if out.is_empty() { &err } else { &out };
    Ran {
        code: output.status.code().expect("exit code"),
        body: serde_json::from_str(answer).unwrap_or(Value::Null),
        out,
        err,
    }
}

pub fn napl_sync(repo: &Repo, args: &[&str], vars: &[(&str, &str)]) -> Ran {
    ran(command(repo, args, vars))
}

pub fn files_under(dir: &Path) -> String {
    let mut held = String::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.path().is_dir() {
            held.push_str(&files_under(&entry.path()));
        } else {
            let bytes = std::fs::read(entry.path()).unwrap_or_default();
            held.push_str(&String::from_utf8_lossy(&bytes));
        }
    }
    held
}

pub struct Loop {
    child: Child,
    lines: Receiver<String>,
}

impl Loop {
    pub fn start(repo: &Repo, vars: &[(&str, &str)]) -> Loop {
        let mut child = command(repo, &["run", "--interval", "1"], vars)
            .spawn()
            .expect("napl-sync run starts");
        let stderr = BufReader::new(child.stderr.take().expect("stderr"));
        let (send, lines) = channel();
        std::thread::spawn(move || {
            for line in stderr.lines().map_while(std::result::Result::ok) {
                if send.send(line).is_err() {
                    return;
                }
            }
        });
        Loop { child, lines }
    }

    pub fn line(&self) -> Value {
        let text = self
            .lines
            .recv_timeout(Duration::from_secs(60))
            .expect("the loop reports");
        serde_json::from_str(&text).expect("a report is JSON")
    }

    #[cfg(unix)]
    pub fn stop(mut self) -> Ran {
        let pid = i32::try_from(self.child.id()).expect("pid");
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
        let status = self.child.wait().expect("the loop ends");
        let mut out = String::new();
        self.child
            .stdout
            .take()
            .expect("stdout")
            .read_to_string(&mut out)
            .expect("read");
        let err: Vec<String> = self.lines.iter().collect();
        Ran {
            code: status.code().expect("exit code"),
            body: serde_json::from_str(&out).unwrap_or(Value::Null),
            out,
            err: err.join("\n"),
        }
    }

    pub fn ended(mut self) -> Ran {
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("the loop is ours") {
                break status;
            }
            assert!(Instant::now() < deadline, "the loop went on");
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut out = String::new();
        self.child
            .stdout
            .take()
            .expect("stdout")
            .read_to_string(&mut out)
            .expect("read");
        let err: Vec<String> = self.lines.iter().collect();
        let answer = if out.is_empty() {
            err.last().cloned().unwrap_or_default()
        } else {
            out.clone()
        };
        Ran {
            code: status.code().expect("exit code"),
            body: serde_json::from_str(&answer).unwrap_or(Value::Null),
            out,
            err: err.join("\n"),
        }
    }
}

impl Drop for Loop {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn until(what: &str, mut holds: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !holds() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
pub struct Standin {
    pub dir: tempfile::TempDir,
}

#[cfg(unix)]
impl Standin {
    pub fn new() -> Standin {
        let dir = tempfile::tempdir().expect("tempdir");
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/keychain-standin.sh");
        for tool in ["security", "secret-tool"] {
            std::os::unix::fs::symlink(&script, dir.path().join(tool)).expect("link");
        }
        Standin { dir }
    }

    pub fn tool(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn mode(&self, mode: &str) {
        std::fs::write(self.dir.path().join("mode"), mode).expect("mode");
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
    }

    pub fn arguments(&self) -> String {
        self.read("arguments")
    }

    pub fn input(&self) -> String {
        self.read("input")
    }

    pub fn held(&self) -> Vec<Value> {
        std::fs::read_dir(self.dir.path().join("items"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| {
                let text = std::fs::read_to_string(entry.path()).expect("item");
                serde_json::from_slice(&unhex(text.trim())).expect("a stored credential")
            })
            .collect()
    }

    pub fn forget(&self) {
        std::fs::remove_dir_all(self.dir.path().join("items")).expect("forget");
    }
}

pub fn unhex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).expect("ascii"), 16).expect("hex"))
        .collect()
}

pub fn to_hex(text: &str) -> String {
    text.bytes().map(|byte| format!("{byte:02x}")).collect()
}

pub fn compiled(repo: &Repo, contract: u32) -> (String, String) {
    let blob = |text: &str| repo.object(ObjectKind::Blob, text.as_bytes());
    let code = blob("pub fn compiled() {}\n");
    let prompt = blob("# Compiled\n");
    let tree = repo.json(
        ObjectKind::Tree,
        &json!({"entries": [{"name": "lib.rs", "kind": "file", "hash": code, "mode": 33188}]}),
    );
    let surface = repo.json(
        ObjectKind::Surface,
        &json!({"items": ["compiled signature"]}),
    );
    let receipt = repo.json(ObjectKind::Receipt, &json!({"reported": {}}));
    let state = repo.json(
        ObjectKind::ModuleState,
        &json!({"contractVersion": contract, "module": "m", "target": "rust", "outputTree": tree,
                "surfaceHash": surface, "prompt": prompt, "inputKey": null, "sliceHash": null}),
    );
    let transition = repo.json(
        ObjectKind::Transition,
        &json!({"contractVersion": contract, "newState": state, "receipt": receipt, "surface": surface}),
    );
    let first_event = repo.json(
        ObjectKind::Event,
        &json!({"content": transition, "parents": []}),
    );
    let second_event = repo.json(
        ObjectKind::Event,
        &json!({"content": transition, "parents": [first_event]}),
    );
    let states = json!([{"module": "m", "state": state, "target": "rust"}]);
    let snapshot = |event: &str| {
        repo.json(
            ObjectKind::Snapshot,
            &json!({"contractVersion": contract, "event": event, "states": states}),
        )
    };
    let (first, second) = (snapshot(&first_event), snapshot(&second_event));
    repo.set_head(&second);
    (first, second)
}
