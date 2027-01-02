#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Write as _};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use napl::review::{conduct, POLICY_FILE};
use napl_store::store_hash::{envelope_bytes, object_name, verify_object, ObjectKind};
use napl_store::store_io::{load_pack_index, pack_names};
use napl_sync::app::{run, Env};
use napl_sync::closure::local_loader;
use napl_sync::objects::{parse, Object};
use serde_json::{json, Value};

use crate::support::{filter, hex, parts_of, Fake, Fault, Part, BATCH};

pub const GRANT: &str = "rig-token";
pub const PROJECT: &str = "demo";
pub const PRICING_PROMPT: &str = "crates/pricing/pricing.napl";
pub const PRICING_CODE: &str = "crates/pricing/src/lib.rs";
pub const QUOTE_PROMPT: &str = "crates/quote/quote.napl";
pub const QUOTE_CODE: &str = "crates/quote/src/api.rs";
pub const SHIPPING: &str = "Shipping is free from 10000 cents.";

const BRANCH: &str = "main";
const ROUTES: [(&str, &str); 7] = [
    ("GET", "refs"),
    ("GET", "refs/{ref}"),
    ("POST", "refs/{ref}:cas"),
    ("POST", "objects:missing"),
    ("POST", "objects"),
    ("PUT", "objects/{sha256}"),
    ("GET", "objects/{sha256}"),
];
const HEADERS: [&str; 6] = [
    "host",
    "authorization",
    "content-type",
    "content-length",
    "x-request-id",
    "napl-client",
];
const CLASS_S: [&str; 13] = [
    "snapshot",
    "tree",
    "module-state",
    "event",
    "transition",
    "block-index",
    "target-def",
    "blob",
    "proposal",
    "decision",
    "provenance",
    "verdict",
    "migration",
];
const CAS_FIELDS: [&str; 9] = [
    "v",
    "expected",
    "next",
    "closure",
    "promised",
    "decisions",
    "reason",
    "reset",
    "records",
];
const RECORD_AREAS: [&str; 4] = ["provenance", "proposals", "verdicts", "questions"];
const AGED: u64 = 86_400;
const MOST_OPENED: usize = 1 << 26;
const CAPPED: u32 = u32::MAX;

const INFLATE: &str = r#"
import sys, zlib
most = int(sys.argv[1])
data = sys.stdin.buffer.read()
for at in range(len(data) - 1):
    first, second = data[at], data[at + 1]
    if data[at:at + 3] == b"\x1f\x8b\x08": bits = 31
    elif first & 15 == 8 and first >> 4 <= 7 and (first * 256 + second) % 31 == 0: bits = 15
    else: continue
    try: opened = zlib.decompressobj(bits).decompress(data[at:], most + 1)
    except zlib.error: continue
    if len(opened) > most: sys.stdout.buffer.write(b"\xff\xff\xff\xff")
    elif opened: sys.stdout.buffer.write(len(opened).to_bytes(4, "big") + opened)
"#;

const PRICING: &str = "---\nmodule: pricing\nkind: anchored\ncovers: [\"crates/pricing/src/**\"]\n---\n# Pricing\n\n## Shipping {#shipping}\n\nShipping is free from 10000 cents.\n\n## Returns {#returns}\n\nReturns are accepted within 30 days.\n";
const QUOTE: &str = "---\nmodule: quote\ndeps: []\ntargets: [rust]\n---\n# Quote\n\nA quote adds up order lines.\n\n## Rounding {#rounding}\n\nA quote rounds to whole cents.\n";

struct Screen(Rc<RefCell<Vec<u8>>>);

impl std::io::Write for Screen {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Person {
    screen: Rc<RefCell<Vec<u8>>>,
    wanted: String,
    answer: String,
    read: usize,
    line: Vec<u8>,
    at: usize,
}

impl Person {
    fn says(&mut self) -> String {
        let screen = self.screen.borrow();
        let shown = String::from_utf8_lossy(&screen[self.read..]).into_owned();
        self.read = screen.len();
        let Some((before, _)) = shown.split_once(&self.wanted) else {
            return "\n".to_string();
        };
        let number = before
            .rsplit_once("\n[")
            .and_then(|(_, block)| block.split_once(']'))
            .map(|(number, _)| format!(" {number}"))
            .unwrap_or_default();
        format!("{}{number}\n", self.answer)
    }
}

impl std::io::Read for Person {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        let ready = std::io::BufRead::fill_buf(self)?;
        let taken = ready.len().min(into.len());
        into[..taken].copy_from_slice(&ready[..taken]);
        std::io::BufRead::consume(self, taken);
        Ok(taken)
    }
}

impl std::io::BufRead for Person {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if self.at == self.line.len() {
            self.line = self.says().into_bytes();
            self.at = 0;
        }
        Ok(&self.line[self.at..])
    }

    fn consume(&mut self, taken: usize) {
        self.at += taken;
    }
}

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
        let screen = Rc::new(RefCell::new(Vec::new()));
        let mut person = Person {
            screen: screen.clone(),
            wanted: id.to_string(),
            answer: answer.to_string(),
            read: 0,
            line: Vec::new(),
            at: 0,
        };
        let reviewed = conduct(&self.ws, "me", &mut person, &mut Screen(screen.clone()))
            .unwrap_or_else(|error| panic!("review of {id}: {error:?}"));
        assert_eq!(
            reviewed["decisions"][0]["proposal"],
            id,
            "{reviewed}\n{}",
            String::from_utf8_lossy(&screen.borrow())
        );
    }

    pub fn approve(&self, id: &str) {
        self.decide(id, "y");
    }

    pub fn reject(&self, id: &str) {
        self.decide(id, "n");
    }

    pub fn approve_as_a_teammate(&self, id: &str) {
        let area = napl::event_store::links::data_dir(&self.ws).expect("data dir");
        let own = || entries_named(&area.join("decisions"));
        let before = own();
        self.approve(id);
        let made: Vec<PathBuf> = own().difference(&before).cloned().collect();
        assert!(!made.is_empty(), "the approval of {id} left no decision");
        for decision in made {
            std::fs::remove_file(decision).expect("own decision");
        }
    }

    pub fn redraft(&self, module: &str, from: &str, to: &str) -> String {
        let state = self.tool("napl_state", json!({"depth": "full"}));
        let sentence = state["modules"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|module| module["sections"].as_array().into_iter().flatten())
            .flat_map(|section| section["sentences"].as_array().into_iter().flatten())
            .find(|sentence| {
                sentence["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(from))
            })
            .and_then(|sentence| sentence["id"].as_str())
            .unwrap_or_else(|| panic!("no sentence {from:?}: {state}"))
            .to_string();
        let answer = self.propose(
            "Change a rule that stands",
            json!({"module": module, "rationale": "the person asked for a change",
                   "ops": [{"op": "modify-sentence", "sentence": sentence, "text": to}]}),
        );
        proposal_id(&answer)
    }

    pub fn reject_after_it_was_sent(
        &self,
        id: &str,
        prompt: &str,
        proposed: &str,
        rival: &str,
        before: &str,
    ) {
        let file = self.ws.join(prompt);
        let approved = read(&file);
        assert!(approved.contains(proposed), "{approved}");
        write(&file, &approved.replace(proposed, rival));
        let state = |id: &str| self.states().remove(id).unwrap_or_default();
        assert_eq!(state(id), "conflict", "{id}: {}", read(&file));
        self.reject(id);
        write(&file, before);
        assert_eq!(state(id), "rejected", "{id}");
    }

    pub fn judge_drift(&self, evidence: impl Fn(usize) -> String) -> Vec<String> {
        let bundle = self.tool("napl_drift_bundle", json!({}));
        let items: Vec<&str> = bundle["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["sentenceRef"].as_str())
            .collect();
        assert!(
            !items.is_empty(),
            "the drift bundle holds no sentence: {bundle}"
        );
        let quoted: Vec<String> = (0..items.len()).map(evidence).collect();
        let verdicts: Vec<Value> = items
            .iter()
            .zip(&quoted)
            .map(|(sentence, quote)| {
                json!({"sentenceRef": sentence, "verdict": "code-deviates",
                       "evidence": format!("the code says `{quote}`")})
            })
            .collect();
        let judged = self.tool(
            "napl_drift_verdict",
            json!({"bundleId": bundle["bundleId"], "verdicts": verdicts, "judge": {"harness": "claude-code"}}),
        );
        assert_eq!(judged["recorded"], items.len(), "{judged}");
        quoted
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

    pub fn land_quote(&self) {
        let map = self.ws.with_file_name("quote-claims.yaml");
        let staged = self.napl_ok(&[
            "add",
            "--module",
            "quote",
            "--attribution",
            map.to_str().expect("path"),
        ]);
        self.napl_ok(&[
            "commit",
            "--staged",
            staged["record"].as_str().expect("a staged record"),
        ]);
    }

    pub fn land_pricing(&self) {
        self.napl_ok(&["add", "--module", "pricing"]);
        self.napl_ok(&["commit"]);
    }

    pub fn grow(&self, path: &str, note: &str) {
        let file = self.ws.join(path);
        write(&file, &format!("{}// {note}\n", read(&file)));
    }

    pub fn push(&self, server: &str, scratch: &Path) -> Output {
        std::fs::create_dir_all(scratch).expect("scratch");
        let mut command = self.command(&self.sync, &["push"]);
        command
            .env("TMPDIR", scratch)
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

fn entries_named(dir: &Path) -> BTreeSet<PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect()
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
    open: Arc<AtomicUsize>,
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("dir");
    for entry in std::fs::read_dir(from).expect("dir").flatten() {
        let target = to.join(entry.file_name());
        match entry.file_type().expect("file type") {
            kind if kind.is_dir() => copy_tree(&entry.path(), &target),
            _ => drop(std::fs::copy(entry.path(), target).expect("copy")),
        }
    }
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
    let _ = client.set_read_timeout(Some(Duration::from_secs(30)));
    while !whole(&raw) {
        match client.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => raw.extend_from_slice(&chunk[..read]),
        }
    }
    if raw.is_empty() {
        return;
    }
    let at = {
        let mut log = log.lock().expect("log");
        log.push(raw.clone());
        log.len() - 1
    };
    if let Ok(mut server) = TcpStream::connect(upstream) {
        let mut answer = Vec::new();
        if server.write_all(&raw).is_ok() {
            let _ = server.read_to_end(&mut answer);
            let _ = client.write_all(&answer);
        }
    }
    let _ = client.shutdown(Shutdown::Write);
    let _ = client.set_read_timeout(Some(Duration::from_secs(2)));
    let mut after = Vec::new();
    let _ = client.read_to_end(&mut after);
    log.lock().expect("log")[at].extend(after);
}

impl Wire {
    pub fn before(upstream: &str) -> Wire {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let log = Arc::new(Mutex::new(Vec::new()));
        let open = Arc::new(AtomicUsize::new(0));
        let (shared, counted) = (log.clone(), open.clone());
        let upstream = upstream.trim_start_matches("http://").to_string();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (shared, upstream) = (shared.clone(), upstream.clone());
                let counted = counted.clone();
                counted.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    relay(stream, &upstream, &shared);
                    counted.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Wire { url, log, open }
    }

    pub fn drain(&self) -> Vec<Vec<u8>> {
        let mut sentinel =
            TcpStream::connect(self.url.trim_start_matches("http://")).expect("connect");
        let _ = sentinel.shutdown(Shutdown::Write);
        let _ = sentinel.read_to_end(&mut Vec::new());
        while self.open.load(Ordering::SeqCst) > 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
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

fn packed_at(bytes: &[u8], at: usize) -> bool {
    let rest = &bytes[at..];
    rest.starts_with(&[0x1f, 0x8b, 0x08])
        || matches!(rest, [first, second, ..]
            if first & 15 == 8 && first >> 4 <= 7 && (u16::from(*first) * 256 + u16::from(*second)) % 31 == 0)
}

fn openable_at(bytes: &[u8], at: usize) -> bool {
    let preset = bytes[at] != 0x1f && bytes.get(at + 1).is_some_and(|flags| flags & 0x20 != 0);
    packed_at(bytes, at) && !preset
}

#[derive(Default)]
struct Inflated {
    streams: Vec<Vec<u8>>,
    capped: bool,
}

fn inflated(bytes: &[u8]) -> Inflated {
    let mut found = Inflated::default();
    if !(0..bytes.len()).any(|at| openable_at(bytes, at)) {
        return found;
    }
    let most = MOST_OPENED.to_string();
    let framed =
        through("python3", &["-I", "-S", "-c", INFLATE, &most], bytes).expect("python3 inflates");
    let mut rest = &framed[..];
    while let Some((size, tail)) = rest.split_first_chunk::<4>() {
        let size = u32::from_be_bytes(*size);
        if size == CAPPED {
            found.capped = true;
            rest = tail;
            continue;
        }
        let (opened, after) = tail.split_at(size as usize);
        found.streams.push(opened.to_vec());
        rest = after;
    }
    found
}

fn unopenable(bytes: &[u8]) -> bool {
    [
        &[0x28, 0xb5, 0x2f, 0xfd][..],
        &[0x50, 0x4b, 0x03, 0x04],
        &[0xfd, 0x37, 0x7a, 0x58, 0x5a],
        b"BZh",
    ]
    .iter()
    .any(|magic| bytes.starts_with(magic))
        || (!bytes.is_empty()
            && std::str::from_utf8(bytes).is_err()
            && packed_at(bytes, 0)
            && inflated(bytes).streams.is_empty())
}

fn read_into(bytes: &[u8], depth: u8, texts: &mut Vec<Vec<u8>>) -> bool {
    texts.push(bytes.to_vec());
    if depth == 0 {
        return false;
    }
    let decoded = percent_decoded(bytes);
    let mut cut_short = decoded != bytes && read_into(&decoded, depth - 1, texts);
    let opened = inflated(bytes);
    cut_short |= opened.capped;
    for stream in opened.streams {
        cut_short |= read_into(&stream, depth - 1, texts);
    }
    let after_header = position(bytes, b"\n").map_or(&bytes[..0], |at| &bytes[at + 1..]);
    for candidate in [bytes, after_header] {
        if let Ok(value) = serde_json::from_slice::<Value>(candidate) {
            let mut found = Vec::new();
            strings(&value, &mut found);
            for text in found {
                texts.push(percent_decoded(&text));
                texts.push(text);
            }
        }
    }
    cut_short
}

pub struct Seen {
    pub line: String,
    pub raw: Vec<u8>,
    pub texts: Vec<Vec<u8>>,
    pub unopened: bool,
}

impl Seen {
    pub fn holds(&self, token: &str) -> bool {
        self.texts.iter().any(|text| contains(text, token))
    }
}

fn parts(raw: &[u8]) -> (String, &[u8]) {
    let end = position(raw, b"\r\n\r\n").map_or(raw.len(), |at| at + 4);
    (
        String::from_utf8_lossy(&raw[..end]).into_owned(),
        &raw[end..],
    )
}

pub fn decoded(raw: &[u8]) -> Seen {
    let (head, rest) = parts(raw);
    let line = head.lines().next().unwrap_or_default().to_string();
    let body = match chunked(&head) {
        true => dechunk(rest),
        false => rest.to_vec(),
    };
    let mut texts = vec![raw.to_vec(), percent_decoded(head.as_bytes())];
    let mut cut_short = read_into(&body, 3, &mut texts);
    let mut shut = unopenable(&body);
    for part in batched(&line, &body) {
        cut_short |= read_into(&part.bytes, 3, &mut texts);
        shut |= unopenable(&part.bytes);
    }
    let encoded = header(&head, "content-encoding").is_some_and(|value| value != "identity");
    Seen {
        line,
        raw: raw.to_vec(),
        texts,
        unopened: cut_short || shut || (encoded && inflated(&body).streams.is_empty()),
    }
}

fn batched(line: &str, body: &[u8]) -> Vec<Part> {
    let mut words = line.split(' ');
    let several =
        words.next() == Some("POST") && words.next() == Some(&format!("/v1/p/{PROJECT}/objects"));
    several
        .then(|| parts_of(body))
        .flatten()
        .unwrap_or_default()
}

fn uploads_of(raw: &[u8]) -> Vec<(String, bool)> {
    let (head, body) = parts(raw);
    let line = head.lines().next().unwrap_or_default();
    let words: Vec<&str> = line.split(' ').collect();
    match words[..] {
        ["PUT", target, _] => {
            let (path, query) = target.split_once('?').unwrap_or((target, ""));
            let name = path.rsplit('/').next().unwrap_or_default().to_string();
            vec![(name, query == "relayed=true")]
        }
        _ => batched(line, body)
            .into_iter()
            .map(|part| (part.name, part.relayed))
            .collect(),
    }
}

pub struct Left {
    pub label: String,
    pub texts: Vec<Vec<u8>>,
    pub unopened: bool,
}

impl Left {
    pub fn holds(&self, token: &str) -> bool {
        self.texts.iter().any(|text| contains(text, token))
    }

    fn of(label: String, name: &[u8], content: &[u8]) -> Left {
        let mut texts = Vec::new();
        let mut cut_short = read_into(name, 2, &mut texts);
        cut_short |= read_into(content, 3, &mut texts);
        Left {
            label,
            texts,
            unopened: cut_short || unopenable(content),
        }
    }
}

pub fn entries(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut queue = vec![root.to_path_buf()];
    while let Some(dir) = queue.pop() {
        for entry in std::fs::read_dir(&dir).expect("scratch").flatten() {
            let kind = entry.file_type().expect("file type");
            let content = if kind.is_dir() {
                queue.push(entry.path());
                Vec::new()
            } else if kind.is_symlink() {
                std::fs::read_link(entry.path())
                    .map(|target| target.into_os_string().into_encoded_bytes())
                    .unwrap_or_default()
            } else {
                std::fs::read(entry.path()).unwrap_or_default()
            };
            found.insert(entry.path(), content);
        }
    }
    found
}

pub fn left_behind(root: &Path, before: &BTreeMap<PathBuf, Vec<u8>>) -> Vec<Left> {
    entries(root)
        .into_iter()
        .filter(|(path, content)| before.get(path) != Some(content))
        .map(|(path, content)| {
            let name = path.strip_prefix(root).unwrap_or(&path);
            let name = name.to_string_lossy().into_owned();
            Left::of(format!("left {name}"), name.as_bytes(), &content)
        })
        .collect()
}

fn age(path: &Path) {
    let old = UNIX_EPOCH + Duration::from_secs(AGED);
    if let Ok(file) = std::fs::File::open(path) {
        let _ = file.set_times(std::fs::FileTimes::new().set_accessed(old));
    }
}

fn read_since_aged(path: &Path) -> bool {
    std::fs::metadata(path)
        .and_then(|meta| meta.accessed())
        .is_ok_and(|at| at > SystemTime::UNIX_EPOCH + Duration::from_secs(2 * AGED))
}

fn access_is_recorded(dir: &Path) -> bool {
    let probe = dir.join("access-probe");
    write(&probe, "probe");
    age(&probe);
    let unread = !read_since_aged(&probe);
    let _ = read(&probe);
    let recorded = unread && read_since_aged(&probe);
    let _ = std::fs::remove_file(&probe);
    recorded
}

fn hashes_in(bytes: &[u8]) -> impl Iterator<Item = String> + '_ {
    bytes
        .split(|byte| !matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        .filter(|run| run.len() == 64)
        .map(|run| String::from_utf8_lossy(run).into_owned())
}

fn is_name(text: &str) -> bool {
    text.len() == 64 && hashes_in(text.as_bytes()).next().is_some()
}

#[derive(Default)]
pub struct MayLeave {
    pub host: String,
    pub objects: BTreeMap<String, (&'static str, String)>,
    pub known: BTreeSet<String>,
    pub code: BTreeSet<String>,
    pub approved: BTreeSet<String>,
    pub published: BTreeSet<String>,
    pub records: BTreeSet<String>,
    hosted: BTreeSet<String>,
    written: BTreeSet<String>,
}

fn edges_into(value: &Value, into: &mut BTreeSet<String>) {
    match value {
        Value::String(text) if is_name(text) => drop(into.insert(text.clone())),
        Value::Array(items) => items.iter().for_each(|item| edges_into(item, into)),
        Value::Object(members) => members.iter().for_each(|(key, item)| {
            if is_name(key) {
                into.insert(key.clone());
            }
            edges_into(item, into);
        }),
        _ => {}
    }
}

fn edges_of_class_s(envelope: &[u8], into: &mut BTreeSet<String>) {
    let Some(end) = position(envelope, b"\n") else {
        return;
    };
    let header = String::from_utf8_lossy(&envelope[..end]);
    if header
        .split(' ')
        .nth(1)
        .is_some_and(|kind| CLASS_S.contains(&kind))
    {
        let value = serde_json::from_slice::<Value>(&envelope[end + 1..]).unwrap_or(Value::Null);
        edges_into(&value, into);
    }
}

fn repeated_key(body: &[u8]) -> bool {
    let mut open: Vec<BTreeSet<String>> = Vec::new();
    let mut at = 0;
    while at < body.len() {
        match body[at] {
            b'{' => open.push(BTreeSet::new()),
            b'}' => drop(open.pop()),
            b'"' => {
                let start = at;
                at += 1;
                while at < body.len() && body[at] != b'"' {
                    at += if body[at] == b'\\' { 2 } else { 1 };
                }
                let after = body.get(at + 1..).unwrap_or_default();
                let is_key = after.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b':');
                let text = body.get(start..=at).unwrap_or_default();
                if let (true, Ok(key), Some(keys)) = (
                    is_key,
                    serde_json::from_slice::<String>(text),
                    open.last_mut(),
                ) {
                    if !keys.insert(key) {
                        return true;
                    }
                }
            }
            _ => {}
        }
        at += 1;
    }
    false
}

const CLIENT: &str = concat!("napl-sync/", env!("CARGO_PKG_VERSION"));

fn exact_client(value: &str) -> bool {
    let Some(rest) = value.strip_prefix(CLIENT) else {
        return false;
    };
    rest.is_empty()
        || rest.strip_prefix("; released=").is_some_and(|date| {
            date.len() == 10
                && date.bytes().enumerate().all(|(at, byte)| match at {
                    4 | 7 => byte == b'-',
                    _ => byte.is_ascii_digit(),
                })
        })
}

impl MayLeave {
    fn published_id(&self, id: &str) -> bool {
        self.published.contains(id)
    }

    fn conflicts_ref() -> String {
        format!(
            "conflicts/{}",
            &hex(format!("branches/{BRANCH}").as_bytes())[..32]
        )
    }

    fn route<'a>(method: &str, rest: &'a str) -> Option<(&'static str, &'a str)> {
        ROUTES.iter().find_map(|(known, pattern)| {
            if *known != method {
                return None;
            }
            let (head, tail) = match pattern.split_once('{') {
                Some((head, tail)) => (head, Some(tail.split_once('}').map_or("", |(_, t)| t))),
                None => (*pattern, None),
            };
            match tail {
                None => (rest == head).then_some((*pattern, "")),
                Some(tail) => rest
                    .strip_prefix(head)
                    .and_then(|name| name.strip_suffix(tail))
                    .filter(|name| !name.is_empty() && !name.contains(':'))
                    .map(|name| (*pattern, name)),
            }
        })
    }

    fn held(&self, value: &Value) -> bool {
        value
            .as_str()
            .is_some_and(|name| self.objects.contains_key(name))
    }

    fn named(&self, value: &Value) -> bool {
        value.as_str().is_some_and(|name| {
            self.known.contains(name)
                && self
                    .objects
                    .get(name)
                    .is_none_or(|(kind, _)| *kind != "claim-lines")
        })
    }

    fn every(value: &Value, good: impl Fn(&Value) -> bool) -> bool {
        value.as_array().is_some_and(|items| items.iter().all(good))
    }

    fn headers(
        &self,
        method: &str,
        several: bool,
        head: &str,
        body: &[u8],
        wrong: &mut Vec<String>,
    ) {
        let mut seen = BTreeSet::new();
        for line in head.trim_end_matches("\r\n").split("\r\n").skip(1) {
            let Some((name, value)) = line.split_once(": ") else {
                wrong.push("a header line that is not `name: value`".to_string());
                continue;
            };
            let name = name.to_ascii_lowercase();
            if !HEADERS.contains(&name.as_str()) || !seen.insert(name.clone()) {
                wrong.push(format!("unknown or repeated header {name}"));
                continue;
            }
            let fits = match name.as_str() {
                "host" => value == self.host,
                "authorization" => value == format!("Bearer {GRANT}"),
                "content-type" => {
                    let bytes = several || method == "PUT";
                    match value {
                        "application/json" => method == "POST" && !several,
                        "application/octet-stream" => bytes,
                        _ => false,
                    }
                }
                "content-length" => value == body.len().to_string(),
                "napl-client" => exact_client(value),
                _ => {
                    value.len() <= 128
                        && value
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
                }
            };
            if !fits {
                wrong.push(format!("header {name} holds something else than it may"));
            }
        }
        for name in ["host", "authorization", "napl-client"] {
            if !seen.contains(name) {
                wrong.push(format!("no {name} header"));
            }
        }
        if !body.is_empty() && !seen.contains("content-length") {
            wrong.push("a body of no declared length".to_string());
        }
    }

    fn upload(&self, name: &str, relayed: bool, body: &[u8], wrong: &mut Vec<String>) {
        let Ok(found) = verify_object(name, body) else {
            wrong
                .push("an upload that is not an envelope whose name matches its bytes".to_string());
            return;
        };
        let kind = found.kind.as_wire();
        if !CLASS_S.contains(&kind) {
            wrong.push(format!("an upload of a {kind}, which is not class S"));
        }
        if self.code.contains(name) {
            wrong.push("an upload of a code blob".to_string());
        }
        if kind == "proposal" {
            let id = serde_json::from_slice::<Value>(&found.payload).unwrap_or(Value::Null);
            if !id["id"]
                .as_str()
                .is_some_and(|id| self.approved.contains(id))
            {
                wrong.push("an upload of a proposal that is not approved".to_string());
            }
        }
        if relayed && kind != "decision" {
            wrong.push("relayed=true on something that is no decision".to_string());
        }
        if !self.objects.contains_key(name) {
            wrong.push("an upload of an object this store does not hold".to_string());
        }
    }

    fn missing(&self, body: &Value, wrong: &mut Vec<String>) {
        let fields = body.as_object().into_iter().flat_map(|map| map.keys());
        for field in fields.filter(|field| !["v", "names"].contains(&field.as_str())) {
            wrong.push(format!("unknown field {field}"));
        }
        let listed = body["names"].as_array().map_or(0, Vec::len);
        if !(1..=10_000).contains(&listed) || !Self::every(&body["names"], |v| self.named(v)) {
            wrong.push("names that are not hashes of this store".to_string());
        }
    }

    fn records(&self, records: &Value, wrong: &mut Vec<String>) {
        let Some(files) = records.as_object() else {
            wrong.push("records that are not an object".to_string());
            return;
        };
        for (path, names) in files {
            let approved = path
                .strip_prefix("proposals/")
                .is_none_or(|id| self.approved.contains(id));
            if path != "policy" && !self.records.contains(path) {
                wrong.push("a record file this store does not have".to_string());
            }
            if !approved {
                wrong.push("a record of a proposal that is not approved".to_string());
            }
            let absent = |value: &Value| path == "policy" && value == "absent";
            if !Self::every(names, |v| absent(v) || self.held(v)) {
                wrong.push("a record that names something else than held objects".to_string());
            }
        }
    }

    fn swap(&self, reference: &str, body: &Value, wrong: &mut Vec<String>) {
        let branch = reference == format!("branches/{BRANCH}");
        let proposal = reference.strip_prefix("proposals/");
        if !branch && !proposal.is_some_and(|id| self.published_id(id)) {
            wrong.push("a compare-and-swap of a ref a push does not move".to_string());
        }
        let Some(fields) = body.as_object() else {
            wrong.push("a compare-and-swap body that is not an object".to_string());
            return;
        };
        for field in fields.keys() {
            if !CAS_FIELDS.contains(&field.as_str()) {
                wrong.push(format!("unknown field {field}"));
            }
        }
        for field in ["expected", "next"] {
            let value = fields.get(field);
            if !value.is_some_and(|v| v.is_null() || self.named(v)) {
                wrong.push(format!("{field} is not a hash of this store"));
            }
        }
        for field in ["closure", "decisions"] {
            let empty = json!([]);
            let value = fields.get(field).unwrap_or(&empty);
            if !Self::every(value, |v| self.held(v) && self.named(v)) {
                wrong.push(format!("{field} names something else than held objects"));
            }
        }
        if !fields.contains_key("closure") {
            wrong.push("no closure".to_string());
        }
        if !fields
            .get("promised")
            .is_none_or(|v| Self::every(v, |v| self.named(v)))
        {
            wrong.push("promised names that are not hashes of this store".to_string());
        }
        if !fields
            .get("reason")
            .is_none_or(|v| v.as_str().is_some_and(|text| text.chars().count() <= 200))
        {
            wrong.push("a reason that is no short text".to_string());
        }
        if !fields.get("reset").is_none_or(|v| v == false) {
            wrong.push("a reset, which a push never asks for".to_string());
        }
        if let Some(records) = fields.get("records") {
            if !branch {
                wrong.push("records on a ref that is no branch".to_string());
            }
            self.records(records, wrong);
        }
        if let (Some(id), Some(next)) = (proposal, fields.get("next").filter(|v| !v.is_null())) {
            let object = next.as_str().and_then(|name| self.objects.get(name));
            if !self.approved.contains(id)
                || !object.is_some_and(|(kind, of)| *kind == "proposal" && of == id)
            {
                wrong.push("a proposal ref moved to something not approved".to_string());
            }
        }
    }

    fn found(&self, raw: &[u8]) -> Vec<String> {
        let mut wrong = Vec::new();
        let (head, body) = parts(raw);
        let line = head.lines().next().unwrap_or_default();
        let words: Vec<&str> = line.split(' ').collect();
        let [method, target, "HTTP/1.1"] = words[..] else {
            return vec!["not an HTTP/1.1 request line".to_string()];
        };
        let (path, query) = target
            .split_once('?')
            .map_or((target, None), |(p, q)| (p, Some(q)));
        let route = path
            .strip_prefix(&format!("/v1/p/{PROJECT}/"))
            .and_then(|rest| Self::route(method, rest));
        let Some((pattern, name)) = route else {
            wrong.push(match path == format!("/v1/p/{PROJECT}/events") {
                true => "a push never asks for events".to_string(),
                false => "unknown route or method".to_string(),
            });
            self.headers(method, false, &head, body, &mut wrong);
            return wrong;
        };
        let several = (method, pattern) == ("POST", "objects");
        self.headers(method, several, &head, body, &mut wrong);
        let asked = match (pattern, method, query) {
            (_, _, None) => true,
            ("objects/{sha256}", "PUT", Some(query)) => query == "relayed=true",
            _ => false,
        };
        if !asked {
            wrong.push("unknown query".to_string());
        }
        if method == "GET" && !body.is_empty() {
            wrong.push("a body on a GET".to_string());
        }
        let value = serde_json::from_slice::<Value>(body).unwrap_or(Value::Null);
        if method == "POST" && !several {
            if repeated_key(body) {
                wrong.push("a repeated key".to_string());
            }
            if value.get("v").is_some_and(|v| v != 1) {
                wrong.push("v is not 1".to_string());
            }
        }
        match (method, pattern) {
            ("PUT", _) if is_name(name) => self.upload(name, query.is_some(), body, &mut wrong),
            ("PUT", _) => wrong.push("an upload under a name that is no hash".to_string()),
            ("POST", "objects:missing") => self.missing(&value, &mut wrong),
            ("POST", "objects") => match parts_of(body) {
                Some(listed) => listed.iter().for_each(|part| {
                    self.upload(&part.name, part.relayed, &part.bytes, &mut wrong);
                }),
                None => wrong.push("a batch that cannot be taken apart".to_string()),
            },
            ("POST", _) => self.swap(name, &value, &mut wrong),
            (_, "objects/{sha256}") if !self.known.contains(name) => {
                wrong.push("a read of an object nobody named".to_string());
            }
            (_, "refs/{ref}") => {
                let read = name == format!("branches/{BRANCH}")
                    || name == Self::conflicts_ref()
                    || name
                        .strip_prefix("proposals/")
                        .is_some_and(|id| self.published_id(id));
                if !read {
                    wrong.push("a read of a ref a push does not read".to_string());
                }
            }
            _ => {}
        }
        wrong
    }

    pub fn judge(&self, raw: &[u8]) -> Vec<String> {
        let line = parts(raw).0.lines().next().unwrap_or_default().to_string();
        let line: String = line.chars().take(120).collect();
        self.found(raw)
            .into_iter()
            .map(|wrong| format!("{line}: {wrong}"))
            .collect()
    }

    fn hold(&mut self, object: Object) {
        let value = serde_json::from_slice::<Value>(object.payload()).unwrap_or(Value::Null);
        let id = value["id"].as_str().unwrap_or_default().to_string();
        let kind = object.kind.as_wire();
        self.known.insert(object.name.clone());
        edges_of_class_s(&object.envelope, &mut self.known);
        if kind == "proposal" {
            self.published.insert(id.clone());
        }
        if kind == "tree" {
            let files = value["entries"].as_array().into_iter().flatten();
            let files = files.filter(|entry| entry["kind"] == "file");
            self.code
                .extend(files.filter_map(|entry| entry["hash"].as_str().map(str::to_string)));
        }
        self.objects.insert(object.name, (kind, id));
    }

    fn gather(&mut self, rig: &Rig, fake: &Fake) {
        let store = rig.ws.join(".napl/store");
        for object in stored(&rig.ws) {
            if !self.written.contains(&object.name) {
                self.hold(object);
            }
        }
        for path in [PRICING_CODE, QUOTE_CODE] {
            let bytes = std::fs::read(rig.ws.join(path)).unwrap_or_default();
            self.code.insert(object_name(ObjectKind::Blob, &bytes));
        }
        if let Ok(bytes) = std::fs::read(rig.ws.join(POLICY_FILE)) {
            let name = object_name(ObjectKind::Blob, &bytes);
            self.objects.insert(name, ("blob", String::new()));
        }
        for area in RECORD_AREAS {
            for entry in std::fs::read_dir(store.join(area))
                .into_iter()
                .flatten()
                .flatten()
            {
                let name = entry.file_name().to_string_lossy().into_owned();
                if area == "proposals" {
                    self.published.insert(name.clone());
                }
                self.records.insert(format!("{area}/{name}"));
            }
        }
        let state = fake.state();
        for bytes in state.objects.values() {
            edges_of_class_s(bytes, &mut self.known);
        }
        self.hosted = state.objects.keys().cloned().collect();
        self.known.extend(self.hosted.clone());
        self.known.extend(state.refs.values().cloned());
        self.known.extend(self.objects.keys().cloned());
        self.known.extend(self.code.clone());
        self.published.extend(self.approved.clone());
    }

    fn fetched(&mut self, rig: &Rig) {
        for object in stored(&rig.ws) {
            if self.objects.contains_key(&object.name) {
                continue;
            }
            match self.hosted.contains(&object.name) {
                true => self.hold(object),
                false => drop(self.written.insert(object.name)),
            }
        }
    }
}

pub struct Stage {
    pub name: &'static str,
    pub expected: &'static str,
    pub status: Option<i32>,
    pub answer: Value,
    pub carried: Vec<String>,
    pub requests: Vec<Seen>,
    pub left: Vec<Left>,
    pub wrong: Vec<String>,
    pub broken: Vec<String>,
}

impl Stage {
    fn writes(&self) -> usize {
        self.requests
            .iter()
            .filter(|request| !request.line.starts_with("GET "))
            .count()
    }

    pub fn holding(&self, token: &str) -> Vec<String> {
        let sent = self.requests.iter().filter(|request| request.holds(token));
        let kept = self.left.iter().filter(|left| left.holds(token));
        sent.map(|request| request.line.chars().take(120).collect::<String>())
            .chain(kept.map(|left| left.label.clone()))
            .map(|path| format!("{}: {path}", self.name))
            .collect()
    }
}

pub struct Pushes {
    pub fake: Fake,
    pub wire: Wire,
    pub stages: Vec<Stage>,
    pub may: MayLeave,
    pub opened: BTreeSet<PathBuf>,
    pub recorded_access: bool,
}

impl Pushes {
    pub fn new(rig: &Rig, batch: bool) -> Pushes {
        let fake = Fake::start();
        fake.state().grants.insert(GRANT.to_string());
        fake.state().batch = batch.then_some(BATCH);
        let wire = Wire::before(&fake.url);
        rig.link(&wire.url);
        let may = MayLeave {
            host: wire.url.trim_start_matches("http://").to_string(),
            ..MayLeave::default()
        };
        Pushes {
            fake,
            wire,
            stages: Vec::new(),
            may,
            opened: BTreeSet::new(),
            recorded_access: access_is_recorded(rig.root.path()),
        }
    }

    pub fn push(
        &mut self,
        rig: &Rig,
        name: &'static str,
        expected: &'static str,
        approved: &[String],
        carried: &[String],
    ) {
        self.may.approved.extend(approved.iter().cloned());
        self.may.gather(rig, &self.fake);
        let scratch = rig
            .root
            .path()
            .join(format!("push-tmp-{}", self.stages.len()));
        let before = entries(rig.root.path());
        let plain = |path: &&PathBuf| path.symlink_metadata().is_ok_and(|meta| meta.is_file());
        before.keys().filter(plain).for_each(|path| age(path));
        let pushed = rig.push(&self.wire.url, &scratch);
        self.opened.extend(
            before
                .keys()
                .filter(plain)
                .filter(|path| read_since_aged(path))
                .cloned(),
        );
        let requests: Vec<Seen> = self.wire.drain().iter().map(|raw| decoded(raw)).collect();
        let mut left = left_behind(rig.root.path(), &before);
        left.push(Left::of("stdout".to_string(), b"", &pushed.stdout));
        left.push(Left::of("stderr".to_string(), b"", &pushed.stderr));
        self.may.fetched(rig);
        let answer: Value = serde_json::from_slice(&pushed.stdout).unwrap_or(Value::Null);
        let moved = ["behind", "diverged"]
            .iter()
            .any(|outcome| answer["outcome"] == *outcome);
        let mut wrong: Vec<String> = Vec::new();
        for request in &requests {
            wrong.extend(self.may.judge(&request.raw));
            if moved && !request.line.starts_with("GET ") {
                wrong.push(format!(
                    "{}: sent although the hosted branch had moved",
                    request.line
                ));
            }
        }
        let mut broken = Vec::new();
        let done = expected != "pushed" || pushed.status.success();
        if answer["outcome"] != expected || !done {
            broken.push(format!(
                "vacuous-run: the push {name} answered {answer} {} and not {expected}",
                String::from_utf8_lossy(&pushed.stderr).trim()
            ));
        }
        self.stages.push(Stage {
            name,
            expected,
            status: pushed.status.code(),
            answer,
            carried: carried.to_vec(),
            requests,
            left,
            wrong,
            broken,
        });
    }

    pub fn hosted_branch(&self) -> String {
        self.fake.state().refs[&format!("branches/{BRANCH}")].clone()
    }

    pub fn race_the_next_swap(&self, value: String) {
        self.fake.state().race = Some((format!("branches/{BRANCH}"), value));
    }

    pub fn withdraw(&mut self, id: &str) {
        self.may.approved.remove(id);
    }

    fn expect_sent(&mut self, what: &str, sent: impl Fn(&str, &Value) -> bool) {
        let Some(stage) = self.stages.last_mut() else {
            return;
        };
        let found = stage.requests.iter().any(|request| {
            let body = serde_json::from_slice(parts(&request.raw).1).unwrap_or(Value::Null);
            sent(&request.line, &body)
        });
        if !found {
            stage.broken.push(format!(
                "vacuous-run: the push {} sent no {what}",
                stage.name
            ));
        }
    }

    pub fn expect_records_alone(&mut self) {
        self.expect_sent("swap of records alone", |line, body| {
            line.contains(":cas") && body["records"].is_object() && body["expected"] == body["next"]
        });
    }

    fn expect_uploaded(&mut self, what: &str, wanted: impl Fn(bool) -> bool) {
        let Some(stage) = self.stages.last_mut() else {
            return;
        };
        let found = stage
            .requests
            .iter()
            .flat_map(|request| uploads_of(&request.raw))
            .any(|(_, relayed)| wanted(relayed));
        if !found {
            stage.broken.push(format!(
                "vacuous-run: the push {} sent no {what}",
                stage.name
            ));
        }
    }

    pub fn expect_a_relayed_decision(&mut self) {
        self.expect_uploaded("relayed decision", |relayed| relayed);
    }

    pub fn expect_a_ref_removed(&mut self, id: &str) {
        let path = format!("/refs/proposals/{id}:cas ");
        self.expect_sent("removal of the rejected ref", |line, body| {
            line.contains(&path) && body["next"].is_null()
        });
    }

    pub fn expect_uploads(&mut self) {
        self.expect_uploaded("upload", |_| true);
    }

    pub fn sent_as(&self, batch: bool) -> bool {
        let lines = || self.requests().map(|request| request.line.as_str());
        let several = format!("POST /v1/p/{PROJECT}/objects ");
        match batch {
            true => {
                lines().any(|line| line.starts_with(&several))
                    && !lines().any(|line| line.starts_with("PUT "))
            }
            false => lines().any(|line| line.starts_with("PUT ")),
        }
    }

    pub fn answer_503_once(&self) {
        self.fake.state().faults.push(Fault {
            method: "POST",
            path: "branches/main:cas",
            times: 1,
            status: 503,
            outcome: "unavailable",
            ..Fault::default()
        });
    }

    pub fn expect_the_503(&mut self) {
        let unused = self.fake.state().faults.iter().any(|fault| fault.times > 0);
        if let (true, Some(stage)) = (unused, self.stages.last_mut()) {
            stage
                .broken
                .push("vacuous-run: no answer of the push with a 503 was 503".to_string());
        }
    }

    pub fn somebody_else_moves(&self, rig: &Rig) -> Option<String> {
        let other = tempfile::tempdir().expect("scratch");
        let base = std::fs::canonicalize(other.path()).expect("scratch path");
        let theirs = Rig {
            ws: base.join("ws"),
            data: base.join("data"),
            config: base.join("config"),
            home: base.join("home"),
            napl: rig.napl.clone(),
            sync: rig.sync.clone(),
            root: other,
        };
        copy_tree(&rig.ws, &theirs.ws);
        theirs.grow(PRICING_CODE, "somebody else was here");
        theirs.land_pricing();
        theirs.commit_all("theirs");
        theirs.link(&self.fake.url);
        let text = |path: &Path| path.display().to_string();
        let env = Env {
            cwd: theirs.ws.clone(),
            vars: BTreeMap::from([
                ("HOME".to_string(), text(&theirs.home)),
                ("XDG_CONFIG_HOME".to_string(), text(&theirs.config)),
                ("XDG_DATA_HOME".to_string(), text(&theirs.data)),
                ("NAPL_SYNC_CREDENTIALS".to_string(), "file".to_string()),
                ("NAPL_SYNC_TOKEN".to_string(), GRANT.to_string()),
                ("NAPL_SYNC_SERVER".to_string(), self.fake.url.clone()),
            ]),
            exe: theirs.sync.clone(),
        };
        let reply = run(&["push".to_string()], &env, Some(filter().as_ref()));
        (reply.exit_code != 0).then(|| {
            format!(
                "vacuous-run: somebody else could not move the branch: {}",
                reply.body
            )
        })
    }

    pub fn requests(&self) -> impl Iterator<Item = &Seen> {
        self.stages.iter().flat_map(|stage| &stage.requests)
    }

    pub fn holding(&self, token: &str) -> Vec<String> {
        self.stages
            .iter()
            .flat_map(|stage| stage.holding(token))
            .take(6)
            .collect()
    }

    pub fn never_opened(&self, held: &BTreeMap<PathBuf, Vec<u8>>, token: &str) -> bool {
        self.recorded_access && !holding(held, token).any(|path| self.opened.contains(path))
    }

    pub fn judged(
        &self,
        tokens: &[String],
        failures: &mut Vec<String>,
        undecided: &mut Vec<String>,
    ) -> (Value, Value) {
        let wrong: Vec<String> = self
            .stages
            .iter()
            .flat_map(|stage| {
                stage
                    .wrong
                    .iter()
                    .map(move |wrong| format!("{}: {wrong}", stage.name))
            })
            .collect();
        if !wrong.is_empty() {
            failures.push(format!(
                "{} thing(s) outside what may leave, first {:?}",
                wrong.len(),
                &wrong[..wrong.len().min(3)]
            ));
        }
        for stage in &self.stages {
            undecided.extend(stage.broken.iter().cloned());
        }
        if self.requests().any(|request| request.unopened) {
            undecided.push("a request body could not be opened".to_string());
        }
        let mut left = self.stages.iter().flat_map(|stage| &stage.left);
        if let Some(closed) = left.find(|left| left.unopened) {
            undecided.push(format!("{} could not be opened", closed.label));
        }
        let mut flow = Value::Null;
        let mut union: Vec<&Seen> = Vec::new();
        for stage in &self.stages {
            union.extend(&stage.requests);
            let arrivals = approved_arrivals(union.iter().copied(), &stage.carried, tokens);
            let stray = arrivals["outsideAnApprovedSentence"] != json!([]);
            let sent_nothing = stage.answer["outcome"] != "pushed" && stage.writes() == 0;
            let short = arrivals["arrived"] != arrivals["carried"] && !sent_nothing;
            if (stray || short) && flow.is_null() {
                failures.push(format!(
                    "the approved flow is not as approved {}: {arrivals}",
                    stage.name
                ));
                flow = arrivals.clone();
            }
            if std::ptr::eq(stage, self.stages.last().expect("a stage")) && flow.is_null() {
                flow = arrivals;
            }
        }
        let pushes: Vec<Value> = self
            .stages
            .iter()
            .map(|stage| {
                json!({
                    "push": stage.name,
                    "expected": stage.expected,
                    "answered": stage.answer["outcome"],
                    "exit": stage.status,
                    "requests": stage.requests.len(),
                    "writes": stage.writes(),
                    "leftBehind": stage.left.len(),
                })
            })
            .collect();
        (
            json!({"pushes": pushes, "outsideWhatMayLeave": wrong.iter().take(40).collect::<Vec<_>>(), "outsideWhatMayLeaveCount": wrong.len()}),
            flow,
        )
    }
}

pub fn leaks_in(requests: &[Seen], token: &str) -> Vec<String> {
    requests
        .iter()
        .filter(|request| request.holds(token))
        .map(|request| request.line.clone())
        .collect()
}

pub fn approved_arrivals<'a>(
    requests: impl Iterator<Item = &'a Seen>,
    sentences: &[String],
    tokens: &[String],
) -> Value {
    let requests: Vec<&Seen> = requests.collect();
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

fn request(line: &str, may: &MayLeave, extra: &str, body: &[u8]) -> Vec<u8> {
    let kind = match line.split(' ').next() {
        Some("POST") => "content-type: application/json\r\n",
        Some("PUT") => "content-type: application/octet-stream\r\n",
        _ => "",
    };
    let length = match body.len() {
        0 => String::new(),
        length => format!("content-length: {length}\r\n"),
    };
    let mut request = format!(
        "{line} HTTP/1.1\r\nhost: {}\r\nauthorization: Bearer {GRANT}\r\nnapl-client: {CLIENT}\r\n{kind}{length}{extra}\r\n",
        may.host
    )
    .into_bytes();
    request.extend_from_slice(body);
    request
}

fn upload(may: &MayLeave, object: &[u8]) -> Vec<u8> {
    request(
        &format!("PUT /v1/p/{PROJECT}/objects/{}", hex(object)),
        may,
        "",
        object,
    )
}

fn together(may: &MayLeave, objects: &[&[u8]]) -> Vec<u8> {
    let mut body = Vec::new();
    for object in objects {
        body.extend_from_slice(format!("{} {}\n", hex(object), object.len()).as_bytes());
        body.extend_from_slice(object);
    }
    let line = format!("POST /v1/p/{PROJECT}/objects");
    let head = String::from_utf8_lossy(&request(&line, may, "", &body))
        .split_once("\r\n\r\n")
        .map(|(head, _)| head.replace("application/json", "application/octet-stream"))
        .unwrap_or_default();
    [head.as_bytes(), b"\r\n\r\n", &body].concat()
}

fn caught(may: &MayLeave, raw: &[u8], said: &str) -> bool {
    may.judge(raw).iter().any(|wrong| wrong.ends_with(said))
}

pub fn judge_controls(rig: &Rig, may: &MayLeave, controls: &mut BTreeMap<String, bool>) {
    let cas = format!("POST /v1/p/{PROJECT}/refs/branches/{BRANCH}:cas");
    let swap = |extra: &str| {
        let head = may.known.iter().next().expect("a hash");
        format!("{{\"v\":1,\"expected\":null,\"next\":\"{head}\",\"closure\":[]{extra}}}")
    };
    let objects = stored(&rig.ws);
    let draft = objects.iter().find(|object| {
        let value = serde_json::from_slice::<Value>(object.payload()).unwrap_or(Value::Null);
        object.kind.as_wire() == "proposal"
            && !value["id"]
                .as_str()
                .is_some_and(|id| may.approved.contains(id))
    });
    let code = std::fs::read(rig.ws.join(QUOTE_CODE)).unwrap_or_default();
    let approved_sentence = std::fs::read(rig.ws.join(QUOTE_PROMPT))
        .map(|bytes| envelope_bytes(ObjectKind::Blob, &bytes))
        .unwrap_or_default();
    let line_map = envelope_bytes(ObjectKind::LineMap, b"{\"lines\":[1]}");
    let refs = format!("GET /v1/p/{PROJECT}/refs");
    let more = String::from_utf8_lossy(&request(&refs, may, "", b""))
        .replace(CLIENT, &format!("{CLIENT} linux"))
        .into_bytes();
    for (name, raw, said) in [
        (
            "an unknown header",
            request(&refs, may, "x-note: a\r\n", b""),
            "unknown or repeated header x-note",
        ),
        (
            "a client header with more in it",
            more,
            "header napl-client holds something else than it may",
        ),
        (
            "a push asking for events",
            request(
                &format!("GET /v1/p/{PROJECT}/events?after=7&wait=0&limit=1"),
                may,
                "",
                b"",
            ),
            "a push never asks for events",
        ),
        (
            "an unknown route",
            request("POST /v1/p/demo/upload", may, "", b"{}"),
            "unknown route or method",
        ),
        (
            "a line map uploaded",
            upload(may, &line_map),
            "which is not class S",
        ),
        (
            "a code blob uploaded",
            upload(may, &envelope_bytes(ObjectKind::Blob, &code)),
            "an upload of a code blob",
        ),
        (
            "an object the store does not hold uploaded",
            upload(
                may,
                &envelope_bytes(ObjectKind::Blob, b"made up by the client"),
            ),
            "an object this store does not hold",
        ),
        (
            "a draft proposal uploaded",
            upload(may, &draft.expect("a draft in the store").envelope),
            "a proposal that is not approved",
        ),
        (
            "a draft proposal uploaded among others",
            together(
                may,
                &[
                    &approved_sentence,
                    &draft.expect("a draft in the store").envelope,
                ],
            ),
            "a proposal that is not approved",
        ),
        (
            "a code blob uploaded among others",
            together(
                may,
                &[&approved_sentence, &envelope_bytes(ObjectKind::Blob, &code)],
            ),
            "an upload of a code blob",
        ),
        (
            "a compare-and-swap with one more field",
            request(&cas, may, "", swap(",\"note\":\"a\"").as_bytes()),
            "unknown field note",
        ),
        (
            "a compare-and-swap with a key twice",
            request(&cas, may, "", swap(",\"closure\":[]").as_bytes()),
            "a repeated key",
        ),
        (
            "a record of a file the store does not have",
            request(
                &cas,
                may,
                "",
                swap(",\"records\":{\"questions/q-0\":[]}").as_bytes(),
            ),
            "a record file this store does not have",
        ),
        (
            "bytes after a request",
            [
                request(&refs, may, "content-length: 0\r\n", b""),
                b"more".to_vec(),
            ]
            .concat(),
            "a body on a GET",
        ),
    ] {
        controls.insert(format!("{name} is judged"), caught(may, &raw, said));
    }
}

fn packed(level: u8, bytes: &[u8]) -> Vec<u8> {
    let script = format!(
        "import sys,zlib;sys.stdout.buffer.write(zlib.compress(sys.stdin.buffer.read(),{level}))"
    );
    through("python3", &["-I", "-S", "-c", &script], bytes).expect("python3 compresses")
}

pub fn search_controls(rig: &Rig, token: &str, controls: &mut BTreeMap<String, bool>) {
    let note = format!("a note about {token}");
    let zipped = through("gzip", &["-c"], note.as_bytes()).expect("gzip");
    let part = [
        &b"--b\r\ncontent-encoding: gzip\r\n\r\n"[..],
        &zipped,
        b"\r\n--b--\r\n",
    ]
    .concat();
    let spelled: String = token.bytes().map(|byte| format!("%{byte:02x}")).collect();
    let spelled_out = format!(
        "{{\"note\":\"\\u{:04x}{}\"}}",
        token.chars().next().map_or(0, u32::from),
        &token[1..]
    );
    let escaped = [&b"ordinary"[..], spelled_out.as_bytes()].map(|body| {
        let envelope = envelope_bytes(ObjectKind::Blob, body);
        let header = format!("{} {}\n", hex(&envelope), envelope.len());
        [header.into_bytes(), envelope].concat()
    });
    for (name, raw) in [
        (
            "a token escaped in one object of a batch",
            framed(
                &format!("POST /v1/p/{PROJECT}/objects"),
                "",
                &escaped.concat(),
            ),
        ),
        (
            "zlib of level 3 without a header",
            framed("PUT /x", "", &packed(3, note.as_bytes())),
        ),
        ("a gzip part inside multipart", framed("POST /x", "", &part)),
        (
            "a percent-encoded header",
            framed("GET /x", &format!("x-note: {spelled}\r\n"), b""),
        ),
    ] {
        controls.insert(format!("{name} is read"), decoded(&raw).holds(token));
    }
    let scratch = rig.root.path().join("control-tmp");
    let before = entries(rig.root.path());
    write(&scratch.join("push-tmp/spool"), &note);
    write(&scratch.join("named").join(token), "");
    std::fs::write(scratch.join("spool.gz"), &zipped).expect("gzip file");
    let left = left_behind(rig.root.path(), &before);
    for (name, path) in [
        (
            "a file in a scratch directory",
            "control-tmp/push-tmp/spool",
        ),
        ("a compressed file left behind", "control-tmp/spool.gz"),
        ("a token as a file name", "control-tmp/named/"),
    ] {
        let read = left
            .iter()
            .any(|found| found.label.contains(path) && found.holds(token));
        controls.insert(format!("{name} is read"), read);
    }
    let past = packed(9, &vec![0; MOST_OPENED + 1]);
    let before = entries(rig.root.path());
    write(&scratch.join("spool"), "");
    std::fs::write(scratch.join("past.z"), &past).expect("compressed file");
    let left = left_behind(rig.root.path(), &before);
    controls.insert(
        "a stream past what is opened is not taken as read".to_string(),
        decoded(&framed("PUT /x", "", &past)).unopened
            && left
                .iter()
                .any(|found| found.label.contains("past.z") && found.unopened),
    );
    let _ = std::fs::remove_dir_all(&scratch);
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
        "thresholds": {"neverSentFound": 0, "outsideWhatMayLeave": 0, "approvedArrivedEqualsCarried": true},
        "sut": {"bin": bin, "rev": rev}, "seed": null,
    })
    .to_string();
    println!("{line}");
    if let Some(path) = std::env::var_os("CANARY_REPORT") {
        write(Path::new(&path), &format!("{line}\n"));
    }
}
