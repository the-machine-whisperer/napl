#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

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
    pub body: Vec<u8>,
}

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
    let (status, answer) = {
        let mut state = state.lock().expect("state");
        state.log.push(Request {
            method: method.clone(),
            path: path.clone(),
            body: body.clone(),
        });
        route(&mut state, base, &method, &path, &bearer, &body)
    };
    let header = format!(
        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        answer.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(&answer);
}

fn error(status: u16, outcome: &str) -> (u16, Vec<u8>) {
    (
        status,
        json!({"v": 1, "contractVersion": CONTRACT, "status": status, "outcome": outcome, "detail": outcome})
            .to_string()
            .into_bytes(),
    )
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
    while let Some(name) = wanted.pop_front() {
        if !seen.insert(name.clone()) {
            continue;
        }
        if !state.objects.contains_key(&name) {
            return error(422, "closure-missing");
        }
        wanted.extend(required(state, &name));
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
        for names in listed.as_object().expect("records").values() {
            for name in hashes(names) {
                if !state.objects.contains_key(&name) {
                    return error(422, "closure-missing");
                }
            }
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
    if bearer != state.access {
        return error(401, "unauthenticated");
    }
    let Some(rest) = path.strip_prefix("/v1/p/demo/") else {
        return error(404, "project-absent");
    };
    if rest == "objects:missing" {
        let request: Value = serde_json::from_slice(body).expect("missing body");
        let missing: Vec<String> = hashes(&request["names"])
            .into_iter()
            .filter(|name| !state.objects.contains_key(name))
            .collect();
        return ok(json!({"v": 1, "missing": missing}));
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
        return ok(json!({"v": 1, "refs": refs, "version": state.version}));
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
