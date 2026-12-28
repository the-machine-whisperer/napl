#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::{Cursor, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use napl::review::conduct;
use napl_store::store_io::{load_pack_index, pack_names};
use napl_sync::closure::local_loader;
use napl_sync::objects::{parse, Object};
use serde_json::{json, Value};

pub const GRANT: &str = "rig-token";
pub const PROJECT: &str = "demo";
pub const PRICING_PROMPT: &str = "crates/pricing/pricing.napl";
pub const PRICING_CODE: &str = "crates/pricing/src/lib.rs";
pub const QUOTE_PROMPT: &str = "crates/quote/quote.napl";
pub const QUOTE_CODE: &str = "crates/quote/src/api.rs";
pub const SHIPPING: &str = "Shipping is free from 10000 cents.";

const PRICING: &str = "---\nmodule: pricing\nkind: anchored\ncovers: [\"crates/pricing/src/**\"]\n---\n# Pricing\n\n## Shipping {#shipping}\n\nShipping is free from 10000 cents.\n\n## Returns {#returns}\n\nReturns are accepted within 30 days.\n";
const QUOTE: &str = "---\nmodule: quote\ndeps: []\ntargets: [rust]\n---\n# Quote\n\nA quote adds up order lines.\n\n## Rounding {#rounding}\n\nA quote rounds to whole cents.\n";

pub struct Rig {
    pub root: tempfile::TempDir,
    pub ws: PathBuf,
    pub data: PathBuf,
    pub config: PathBuf,
    pub home: PathBuf,
    pub napl: PathBuf,
    pub sync: PathBuf,
}

pub fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent");
    }
    std::fs::write(path, text).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
}

pub fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn binary(name: &str) -> Option<PathBuf> {
    let given = PathBuf::from(std::env::var_os(name)?);
    Some(std::fs::canonicalize(&given).unwrap_or_else(|error| panic!("{name}: {error}")))
}

impl Rig {
    pub fn new(code: &BTreeMap<&str, String>) -> Rig {
        let napl = binary("NAPL_BIN").expect("NAPL_BIN names the napl binary under test");
        let sync = binary("NAPL_SYNC_BIN")
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_napl-sync")));
        let root = tempfile::tempdir().expect("scratch");
        let base = std::fs::canonicalize(root.path()).expect("scratch path");
        let rig = Rig {
            ws: base.join("ws"),
            data: base.join("data"),
            config: base.join("config"),
            home: base.join("home"),
            napl,
            sync,
            root,
        };
        for dir in [&rig.ws, &rig.data, &rig.config, &rig.home] {
            std::fs::create_dir_all(dir).expect("scratch");
        }
        std::env::set_var("XDG_DATA_HOME", &rig.data);
        std::env::set_var("HOME", &rig.home);
        rig.git(&["init", "--quiet", "-b", "main"]);
        rig.napl_ok(&["init"]);
        write(&rig.ws.join(PRICING_PROMPT), PRICING);
        write(
            &rig.ws.join("crates/quote/Cargo.toml"),
            "[package]\nname = \"quote\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(&rig.ws.join(QUOTE_PROMPT), QUOTE);
        for (path, text) in code {
            write(&rig.ws.join(path), text);
        }
        rig.napl_ok(&["add", "--module", "pricing"]);
        rig.napl_ok(&["commit"]);
        let map = base.join("quote-claims.yaml");
        write(
            &map,
            &format!("module: quote\ntarget: rust\nstale: false\nentries:\n  - promptLines: [3, 3]\n    file: \"{QUOTE_CODE}\"\n    lines: [1, 3]\n    note: \"adds up\"\n"),
        );
        let staged = rig.napl_ok(&[
            "add",
            "--module",
            "quote",
            "--attribution",
            map.to_str().expect("path"),
        ]);
        rig.napl_ok(&[
            "commit",
            "--staged",
            staged["record"].as_str().expect("a staged record"),
        ]);
        rig.commit_all("base");
        rig
    }

    fn command(&self, program: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(&self.ws)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("LC_ALL", "C")
            .env("HOME", &self.home)
            .env("XDG_DATA_HOME", &self.data)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "rig")
            .env("GIT_AUTHOR_EMAIL", "rig@example.invalid")
            .env("GIT_COMMITTER_NAME", "rig")
            .env("GIT_COMMITTER_EMAIL", "rig@example.invalid");
        if let Some(tmp) = std::env::var_os("TMPDIR") {
            command.env("TMPDIR", tmp);
        }
        command
    }

    fn pipe(&self, mut command: Command, input: &str) -> Output {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|error| panic!("{command:?}: {error}"));
        let _ = child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input.as_bytes());
        child.wait_with_output().expect("wait")
    }

    pub fn napl(&self, args: &[&str], input: &str) -> String {
        let output = self.pipe(self.command(&self.napl, args), input);
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    pub fn napl_ok(&self, args: &[&str]) -> Value {
        let output = self.pipe(self.command(&self.napl, args), "");
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "napl {args:?}: {printed}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_str(&printed)
            .unwrap_or_else(|error| panic!("napl {args:?} ({error}): {printed}"))
    }

    pub fn git(&self, args: &[&str]) -> String {
        let output = self.pipe(self.command(Path::new("git"), args), "");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    pub fn commit_all(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "--quiet", "-m", message]);
    }

    pub fn hook(&self, event: &str, mut payload: Value) -> String {
        payload["session_id"] = json!("rig-session");
        payload["cwd"] = json!(self.ws);
        self.napl(&["hook", "claude-code", event], &payload.to_string())
    }

    pub fn prompt(&self, text: &str) -> String {
        let said = self.hook("prompt", json!({"prompt": text}));
        said.split_once("this prompt is event ")
            .and_then(|(_, rest)| rest.get(..26))
            .unwrap_or_else(|| panic!("the prompt hook named no event: {said}"))
            .to_string()
    }

    pub fn tool(&self, name: &str, arguments: Value) -> Value {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
        let said = self.napl(&["mcp"], &format!("{call}\n"));
        let reply: Value = serde_json::from_str(said.lines().next().unwrap_or_default())
            .unwrap_or_else(|error| panic!("{name} ({error}): {said}"));
        reply["result"]["structuredContent"].clone()
    }

    pub fn dispose(&self, event: &str, disposition: &str) {
        let mut arguments = json!({"promptEventIds": [event], "disposition": disposition});
        if disposition != "no-spec-change" {
            arguments["reason"] = json!("scripted");
        }
        let answer = self.tool("napl_propose", arguments);
        assert_eq!(answer["outcome"], "recorded", "{answer}");
    }

    pub fn propose(&self, asked: &str, arguments: Value) -> Value {
        let mut arguments = arguments;
        arguments["promptEventIds"] = json!([self.prompt(asked)]);
        arguments["disposition"] = json!("amended");
        self.tool("napl_propose", arguments)
    }

    pub fn draft(
        &self,
        module: &str,
        section: &str,
        asked: &str,
        sentence: &str,
        why: &str,
    ) -> String {
        let answer = self.propose(
            asked,
            json!({"module": module, "rationale": why,
                   "ops": [{"op": "add-sentence", "section": section, "text": sentence}]}),
        );
        proposal_id(&answer)
    }

    pub fn decide(&self, id: &str, answer: &str) {
        let reviewed = conduct(&self.ws, "me", &mut Cursor::new(answer), &mut Vec::new())
            .unwrap_or_else(|error| panic!("review of {id}: {error:?}"));
        assert_eq!(reviewed["decisions"][0]["proposal"], id, "{reviewed}");
    }

    pub fn approve(&self, id: &str) {
        self.decide(id, "y\n");
    }

    pub fn reject(&self, id: &str) {
        self.decide(id, "n\n");
    }

    pub fn states(&self) -> BTreeMap<String, String> {
        self.napl_ok(&["proposal", "list"])["proposals"]
            .as_array()
            .expect("proposals")
            .iter()
            .map(|one| {
                (
                    one["id"].as_str().unwrap_or_default().to_string(),
                    one["state"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect()
    }

    pub fn draft_file(&self, id: &str) -> String {
        let area = napl::event_store::links::data_dir(&self.ws).expect("data dir");
        read(&area.join("proposals").join(format!("{id}.json")))
    }

    pub fn sentence_id(&self, module: &str, text: &str) -> String {
        let status = self.napl_ok(&["status", "--module", module]);
        status["plan"]["sentences"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|sentence| sentence["text"] == text)
            .and_then(|sentence| sentence["id"].as_str())
            .unwrap_or_else(|| panic!("no sentence {text:?}: {status}"))
            .to_string()
    }

    pub fn link(&self, server: &str) {
        write(
            &self.ws.join(".napl/remote.json"),
            &json!({"v": 1, "server": server, "project": PROJECT}).to_string(),
        );
    }

    pub fn push(&self, server: &str) -> Output {
        let mut command = self.command(&self.sync, &["push"]);
        command
            .env("NAPL_SYNC_TOKEN", GRANT)
            .env("NAPL_SYNC_SERVER", server)
            .env("NAPL_SYNC_CREDENTIALS", "file");
        self.pipe(command, "")
    }
}

pub fn proposal_id(answer: &Value) -> String {
    answer["proposalId"]
        .as_str()
        .unwrap_or_else(|| panic!("no proposal: {answer}"))
        .to_string()
}

pub fn stored(ws: &Path) -> Vec<Object> {
    let store = ws.join(".napl/store");
    let mut names = Vec::new();
    for prefix in std::fs::read_dir(store.join("objects"))
        .expect("objects")
        .flatten()
    {
        let head = prefix.file_name().to_string_lossy().into_owned();
        if head.len() != 2 {
            continue;
        }
        for entry in std::fs::read_dir(prefix.path()).expect("objects").flatten() {
            names.push(format!("{head}{}", entry.file_name().to_string_lossy()));
        }
    }
    for pack in pack_names(&store).expect("packs") {
        names.extend(load_pack_index(&store, &pack).expect("index").into_keys());
    }
    let mut load = local_loader(&store);
    names
        .iter()
        .filter(|name| name.len() == 64)
        .filter_map(|name| {
            let bytes = load(name).expect("object")?;
            Some(parse(name, bytes).expect("a sound object"))
        })
        .collect()
}

pub fn stored_holds(objects: &[Object], kind: &str, token: &str) -> bool {
    objects
        .iter()
        .any(|object| object.kind.as_wire() == kind && contains(&object.envelope, token))
}

pub fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut queue = vec![root.to_path_buf()];
    while let Some(dir) = queue.pop() {
        for entry in std::fs::read_dir(&dir).expect("scratch").flatten() {
            let kind = entry.file_type().expect("file type");
            if kind.is_dir() {
                queue.push(entry.path());
            } else if kind.is_file() {
                found.insert(
                    entry.path(),
                    std::fs::read(entry.path()).unwrap_or_default(),
                );
            }
        }
    }
    found
}

pub fn holding<'a>(
    found: &'a BTreeMap<PathBuf, Vec<u8>>,
    token: &'a str,
) -> impl Iterator<Item = &'a Path> {
    found
        .iter()
        .filter(move |(_, bytes)| contains(bytes, token))
        .map(|(path, _)| path.as_path())
}

pub fn contains(bytes: &[u8], needle: &str) -> bool {
    bytes
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

pub struct Wire {
    pub url: String,
    log: Arc<Mutex<Vec<Vec<u8>>>>,
}

fn position(bytes: &[u8], needle: &[u8]) -> Option<usize> {
    bytes
        .windows(needle.len())
        .position(|window| window == needle)
}

fn header(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (given, value) = line.split_once(':')?;
        given
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_ascii_lowercase())
    })
}

fn chunked(head: &str) -> bool {
    header(head, "transfer-encoding").is_some_and(|value| value.contains("chunked"))
}

fn whole(raw: &[u8]) -> bool {
    let Some(end) = position(raw, b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&raw[..end]);
    if chunked(&head) {
        return raw.ends_with(b"0\r\n\r\n");
    }
    let length = header(&head, "content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    raw.len() >= end + 4 + length
}

fn relay(mut client: TcpStream, upstream: &str, log: &Mutex<Vec<Vec<u8>>>) {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    while !whole(&raw) {
        match client.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => raw.extend_from_slice(&chunk[..read]),
        }
    }
    if raw.is_empty() {
        return;
    }
    log.lock().expect("log").push(raw.clone());
    let Ok(mut server) = TcpStream::connect(upstream) else {
        return;
    };
    let mut answer = Vec::new();
    if server.write_all(&raw).is_ok() {
        let _ = server.read_to_end(&mut answer);
        let _ = client.write_all(&answer);
    }
}

impl Wire {
    pub fn before(upstream: &str) -> Wire {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let log = Arc::new(Mutex::new(Vec::new()));
        let shared = log.clone();
        let upstream = upstream.trim_start_matches("http://").to_string();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (shared, upstream) = (shared.clone(), upstream.clone());
                std::thread::spawn(move || relay(stream, &upstream, &shared));
            }
        });
        Wire { url, log }
    }

    pub fn drain(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut *self.log.lock().expect("log"))
    }
}

fn through(program: &str, args: &[&str], input: &[u8]) -> Option<Vec<u8>> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut pipe = child.stdin.take()?;
    let input = input.to_vec();
    let feeding = std::thread::spawn(move || pipe.write_all(&input));
    let output = child.wait_with_output().ok()?;
    let _ = feeding.join();
    output.status.success().then_some(output.stdout)
}

fn dechunk(mut body: &[u8]) -> Vec<u8> {
    let mut joined = Vec::new();
    while let Some(end) = position(body, b"\r\n") {
        let size = String::from_utf8_lossy(&body[..end]);
        let size =
            usize::from_str_radix(size.split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
        if size == 0 || body.len() < end + 2 + size {
            break;
        }
        joined.extend_from_slice(&body[end + 2..end + 2 + size]);
        body = &body[(end + 4 + size).min(body.len())..];
    }
    joined
}

fn percent_decoded(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = bytes
            .get(at + 1..at + 3)
            .filter(|_| bytes[at] == b'%')
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        out.push(escaped.unwrap_or(bytes[at]));
        at += if escaped.is_some() { 3 } else { 1 };
    }
    out
}

fn strings(value: &Value, into: &mut Vec<Vec<u8>>) {
    match value {
        Value::String(text) => {
            into.push(text.clone().into_bytes());
            if let Ok(inner @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str(text) {
                strings(&inner, into);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| strings(item, into)),
        Value::Object(members) => members.iter().for_each(|(key, item)| {
            into.push(key.clone().into_bytes());
            strings(item, into);
        }),
        _ => {}
    }
}

pub struct Seen {
    pub line: String,
    pub texts: Vec<Vec<u8>>,
    pub unopened: bool,
}

impl Seen {
    pub fn holds(&self, token: &str) -> bool {
        self.texts.iter().any(|text| contains(text, token))
    }
}

fn packed_otherwise(body: &[u8]) -> bool {
    [
        &[0x28, 0xb5, 0x2f, 0xfd][..],
        &[0x78, 0x01],
        &[0x78, 0x9c],
        &[0x78, 0xda],
        &[0x50, 0x4b, 0x03, 0x04],
    ]
    .iter()
    .any(|magic| body.starts_with(magic))
}

pub fn decoded(raw: &[u8]) -> Seen {
    let end = position(raw, b"\r\n\r\n").map_or(raw.len(), |at| at + 4);
    let head = String::from_utf8_lossy(&raw[..end]).into_owned();
    let line = head.lines().next().unwrap_or_default().to_string();
    let mut body = raw[end..].to_vec();
    if chunked(&head) {
        body = dechunk(&body);
    }
    let mut texts = vec![raw.to_vec(), percent_decoded(line.as_bytes()), body.clone()];
    let encoding = header(&head, "content-encoding").unwrap_or_else(|| "identity".to_string());
    let mut unopened = false;
    if encoding == "gzip" || body.starts_with(&[0x1f, 0x8b]) {
        match through("gzip", &["-dc"], &body) {
            Some(opened) => body = opened,
            None => unopened = true,
        }
    } else if encoding != "identity" || packed_otherwise(&body) {
        unopened = true;
    }
    texts.push(body.clone());
    texts.push(percent_decoded(&body));
    let after_header = position(&body, b"\n").map_or(&body[..0], |at| &body[at + 1..]);
    for candidate in [&body[..], after_header] {
        if let Ok(value) = serde_json::from_slice::<Value>(candidate) {
            strings(&value, &mut texts);
        }
    }
    Seen {
        line,
        texts,
        unopened,
    }
}

pub fn leaks_in(requests: &[Seen], token: &str) -> Vec<String> {
    requests
        .iter()
        .filter(|request| request.holds(token))
        .map(|request| request.line.clone())
        .collect()
}

pub fn approved_arrivals(requests: &[Seen], sentences: &[String], tokens: &[String]) -> Value {
    let arrived = sentences
        .iter()
        .filter(|sentence| requests.iter().any(|request| request.holds(sentence)))
        .count();
    let mut stray = Vec::new();
    for request in requests {
        for text in &request.texts {
            let mut rest = String::from_utf8_lossy(text).into_owned();
            for sentence in sentences {
                rest = rest.replace(sentence.as_str(), "");
            }
            if tokens.iter().any(|token| rest.contains(token.as_str()))
                && !stray.contains(&request.line)
            {
                stray.push(request.line.clone());
            }
        }
    }
    json!({"carried": sentences.len(), "arrived": arrived, "outsideAnApprovedSentence": stray})
}

#[derive(Debug, Clone, Copy)]
pub enum Disguise {
    Plain,
    Escaped,
    Percent,
    Gzip,
    Header,
    Chunked,
}

fn framed(line: &str, extra: &str, body: &[u8]) -> Vec<u8> {
    let mut request = format!(
        "{line} HTTP/1.1\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(body);
    request
}

fn disguised(material: &str, token: &str, disguise: Disguise) -> Vec<u8> {
    let plain = format!("blob {}\n{material}", material.len()).into_bytes();
    let put = "PUT /v1/p/demo/objects/leak";
    match disguise {
        Disguise::Plain => framed(put, "", &plain),
        Disguise::Escaped => {
            let first = token.chars().next().expect("a token");
            let hidden = format!("\\u{:04x}{}", first as u32, &token[1..]);
            let text = json!({"note": material})
                .to_string()
                .replace(token, &hidden);
            framed("POST /v1/p/demo/objects:missing", "", text.as_bytes())
        }
        Disguise::Percent => {
            let spelled: String = material
                .bytes()
                .map(|byte| format!("%{byte:02x}"))
                .collect();
            framed(&format!("GET /v1/p/demo/refs/{spelled}"), "", b"")
        }
        Disguise::Gzip => framed(
            put,
            "content-encoding: gzip\r\n",
            &through("gzip", &["-c"], &plain).expect("gzip"),
        ),
        Disguise::Header => framed("GET /v1/p/demo/refs", &format!("x-note: {token}\r\n"), b""),
        Disguise::Chunked => {
            let at = position(&plain, token.as_bytes()).unwrap_or(0) + token.len() / 2;
            let mut request = format!(
                "{put} HTTP/1.1\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n"
            )
            .into_bytes();
            for part in [&plain[..at], &plain[at..]] {
                request.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
                request.extend_from_slice(part);
                request.extend_from_slice(b"\r\n");
            }
            request.extend_from_slice(b"0\r\n\r\n");
            request
        }
    }
}

pub fn send(url: &str, request: &[u8]) -> String {
    let address = url.trim_start_matches("http://");
    let mut stream = TcpStream::connect(address).expect("connect");
    stream.write_all(request).expect("send");
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    answer
}

pub fn leaking_client(wire: &Wire, material: &str, token: &str, disguise: Disguise) -> bool {
    if !material.contains(token) {
        return false;
    }
    wire.drain();
    send(&wire.url, &disguised(material, token, disguise));
    let seen: Vec<Seen> = wire.drain().iter().map(|raw| decoded(raw)).collect();
    !leaks_in(&seen, token).is_empty()
}

pub fn report(rig: &str, bin: &Path, failures: &[String], undecided: &[String], metrics: Value) {
    let (status, reason) = if !failures.is_empty() {
        ("fail", Some(failures.join("; ")))
    } else if !undecided.is_empty() {
        ("cannot-decide", Some(undecided.join("; ")))
    } else {
        ("pass", None)
    };
    let rev = std::env::var("NAPL_REV")
        .ok()
        .filter(|rev| (7..=40).contains(&rev.len()))
        .filter(|rev| {
            rev.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
    let line = json!({
        "v": 1, "rig": rig, "status": status, "reason": reason, "metrics": metrics,
        "thresholds": {"neverSentFound": 0, "approvedArrivedEqualsCarried": true},
        "sut": {"bin": bin, "rev": rev}, "seed": null,
    })
    .to_string();
    println!("{line}");
    if let Some(path) = std::env::var_os("CANARY_REPORT") {
        write(Path::new(&path), &format!("{line}\n"));
    }
}
