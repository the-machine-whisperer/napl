use super::Infra;
use napl::store_view::ObjectSource;
use napl_store::store_hash::{
    canonical_json, envelope_bytes, object_name, verify_object, ObjectKind,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const ALICE: &str = "alice@example.org";
pub const BOB: &str = "bob@example.org";
pub const CAROL: &str = "carol@example.org";
pub const DAVE: &str = "dave@example.org";

pub static NEXT: AtomicUsize = AtomicUsize::new(0);
static PRIVATE_DATA: OnceLock<Scratch> = OnceLock::new();

pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(label: &str) -> Scratch {
        let unique = NEXT.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "napl-sync-it-{}-{label}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("scratch");
        Scratch(root)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct Service {
    pub child: Child,
    pub base: String,
    pub log: PathBuf,
    pub http: reqwest::Client,
    pub runtime: tokio::runtime::Runtime,
    pub infra: Infra,
    pub _scratch: Scratch,
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct Reply {
    pub status: u16,
    pub bytes: Vec<u8>,
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or(Value::Null)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }

    #[track_caller]
    pub fn expect(&self, status: u16) -> &Reply {
        assert_eq!(self.status, status, "{}", self.text());
        self
    }

    #[track_caller]
    pub fn refused(&self, status: u16, outcome: &str) -> Value {
        let body = self.json();
        assert_eq!(
            (self.status, body["outcome"].as_str()),
            (status, Some(outcome)),
            "{}",
            self.text()
        );
        body
    }
}

pub fn environment(infra: &Infra, command: &mut Command) {
    command
        .env("SYNC_CAS_DATABASE_URL", infra.service_url())
        .env("SYNC_CAS_ADMIN_DATABASE_URL", infra.admin_url())
        .env("SYNC_CAS_S3_ENDPOINT", infra.s3_config().endpoint)
        .env("SYNC_CAS_S3_BUCKET", super::S3_BUCKET)
        .env("SYNC_CAS_S3_ACCESS_KEY", super::S3_USER)
        .env("SYNC_CAS_S3_SECRET_KEY", super::S3_SECRET);
}

pub fn operator(infra: &Infra, args: &[&str]) -> (bool, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_napl-sync-api"));
    command.args(args);
    environment(infra, &mut command);
    let output = command.output().expect("the binary runs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let shown = if output.status.success() {
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    } else {
        text
    };
    (output.status.success(), shown)
}

pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("a free port")
        .local_addr()
        .expect("address")
        .port()
}

impl Service {
    pub fn start() -> Service {
        Service::on(Infra::up().expect("docker compose up --wait"))
    }

    /// Serves from a database that may hold an earlier schema already.
    pub fn on(infra: Infra) -> Service {
        let (ok, message) = operator(&infra, &["migrate"]);
        assert!(ok, "{message}");
        let scratch = Scratch::new("service");
        let log = scratch.0.join("server.log");
        let file = std::fs::File::create(&log).expect("log file");
        let port = free_port();
        let mut command = Command::new(env!("CARGO_BIN_EXE_napl-sync-api"));
        command
            .args([
                "serve",
                "--listen",
                &format!("127.0.0.1:{port}"),
                "--q-timeout",
                "20",
                "--no-migrate",
            ])
            .stdout(Stdio::from(file.try_clone().expect("clone")))
            .stderr(Stdio::from(file));
        environment(&infra, &mut command);
        command.env_remove("SYNC_CAS_ADMIN_DATABASE_URL");
        let child = command.spawn().expect("the server starts");
        let service = Service {
            child,
            base: format!("http://127.0.0.1:{port}"),
            log,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(400))
                .build()
                .expect("client"),
            runtime: tokio::runtime::Runtime::new().expect("runtime"),
            infra,
            _scratch: scratch,
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        while service.try_send("GET", "/healthz", None, None).is_none() {
            assert!(
                Instant::now() < deadline,
                "the server never answered: {}",
                service.logs()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        service
    }

    pub fn logs(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    pub fn try_send(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<Vec<u8>>,
    ) -> Option<Reply> {
        self.runtime.block_on(async {
            let method = reqwest::Method::from_bytes(method.as_bytes()).expect("method");
            let mut request = self.http.request(method, format!("{}{path}", self.base));
            if let Some(token) = token {
                request = request.header("authorization", format!("Bearer {token}"));
            }
            if let Some(body) = body {
                request = request.body(body);
            }
            let response = request.send().await.ok()?;
            let status = response.status().as_u16();
            let bytes = response.bytes().await.ok()?.to_vec();
            Some(Reply { status, bytes })
        })
    }

    #[track_caller]
    pub fn send(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<Vec<u8>>,
    ) -> Reply {
        self.try_send(method, path, token, body)
            .expect("the server answers")
    }

    pub fn post(&self, path: &str, token: Option<&str>, body: Value) -> Reply {
        self.send("POST", path, token, Some(body.to_string().into_bytes()))
    }

    pub fn put_json(&self, path: &str, token: &str, body: Value) -> Reply {
        self.send(
            "PUT",
            path,
            Some(token),
            Some(body.to_string().into_bytes()),
        )
    }

    pub fn get(&self, path: &str, token: Option<&str>) -> Reply {
        self.send("GET", path, token, None)
    }

    pub fn put_object(&self, project: &str, token: &str, object: &Obj) -> Reply {
        let path = format!("/v1/p/{project}/objects/{}", object.0);
        self.send("PUT", &path, Some(token), Some(object.1.clone()))
    }

    pub fn relay(&self, project: &str, token: &str, objects: &[Obj]) {
        for object in objects {
            let path = format!("/v1/p/{project}/objects/{}?relayed=true", object.0);
            let reply = self.send("PUT", &path, Some(token), Some(object.1.clone()));
            assert!(
                matches!(reply.status, 200 | 201),
                "PUT {}: {}",
                object.0,
                reply.text()
            );
        }
    }

    pub fn upload(&self, project: &str, token: &str, objects: &[Obj]) {
        for object in objects {
            let reply = self.put_object(project, token, object);
            assert!(
                matches!(reply.status, 200 | 201),
                "PUT {}: {}",
                object.0,
                reply.text()
            );
        }
    }

    pub fn cas(&self, project: &str, token: &str, name: &str, body: Value) -> Reply {
        self.post(
            &format!("/v1/p/{project}/refs/{name}:cas"),
            Some(token),
            body,
        )
    }

    pub fn device_code(&self) -> (String, String) {
        let reply = self.post("/v1/auth/device", None, json!({"client": "napl-sync"}));
        let body = reply.expect(200).json();
        (
            body["deviceCode"]
                .as_str()
                .expect("device code")
                .to_string(),
            body["userCode"].as_str().expect("user code").to_string(),
        )
    }

    pub fn poll(&self, device: &str) -> Reply {
        self.post("/v1/auth/token", None, json!({"deviceCode": device}))
    }

    pub fn sign_in(&self, principal: &str) -> Value {
        let (device, user) = self.device_code();
        let (ok, message) = operator(&self.infra, &["approve", &user, "--principal", principal]);
        assert!(ok, "{message}");
        self.poll(&device).expect(200).json()
    }

    pub fn token(&self, principal: &str) -> String {
        self.sign_in(principal)["accessToken"]
            .as_str()
            .expect("access token")
            .to_string()
    }

    pub fn provision(&self, org: &str, project: &str, owner: &str) -> String {
        let (ok, token) = operator(
            &self.infra,
            &[
                "provision",
                "--org",
                org,
                "--project",
                project,
                "--owner",
                owner,
            ],
        );
        assert!(ok, "{token}");
        token
    }

    pub fn admin_rows(&self, sql: &str) -> Vec<tokio_postgres::Row> {
        self.runtime.block_on(async {
            let (client, connection) =
                tokio_postgres::connect(&self.infra.admin_url(), tokio_postgres::NoTls)
                    .await
                    .expect("admin connection");
            tokio::spawn(async move {
                let _ = connection.await;
            });
            client.query(sql, &[]).await.expect("admin query")
        })
    }
}

pub type Obj = (String, Vec<u8>);

pub fn frame(kind: ObjectKind, body: &Value) -> Obj {
    let payload = canonical_json(body);
    (object_name(kind, &payload), envelope_bytes(kind, &payload))
}

pub fn blob(text: &str) -> Obj {
    (
        object_name(ObjectKind::Blob, text.as_bytes()),
        envelope_bytes(ObjectKind::Blob, text.as_bytes()),
    )
}

/// A block index of one atom, told apart by its label.
pub fn block_index(label: &str) -> Obj {
    let content = napl_sync_api::envelope::sha256_hex(label.as_bytes());
    frame(
        ObjectKind::BlockIndex,
        &json!({"segVersion": 1, "subSpans": [], "atoms": [{"atomIndex": 0, "contentHash": content,
            "byteStart": 0, "byteEnd": 0, "lineStart": 1, "lineEnd": 1}]}),
    )
}

pub fn gen_snapshot(label: &str, parents: &[&str]) -> (Vec<Obj>, Obj) {
    let prompt = blob(&format!("prompt {label}"));
    let index = block_index(label);
    let state = frame(
        ObjectKind::ModuleState,
        &json!({"promptBlob": prompt.0, "blockIndex": index.0, "targets": {}}),
    );
    let event = frame(
        ObjectKind::Event,
        &json!({"parents": [], "module": "m", "ordinal": 1, "timestamp": "t", "engine": "e",
            "payload": {"kind": "move", "fields": {"context": label}}}),
    );
    let root = json!({label: {"moduleState": state.0, "eventHead": event.0}});
    let snapshot = frame(
        ObjectKind::Snapshot,
        &json!({"parents": parents, "seq": 1, "root": root}),
    );
    (vec![prompt, index, state, event], snapshot)
}

pub fn decision(subject: &str, outcome: &str, declared: &str) -> Obj {
    frame(
        ObjectKind::Decision,
        &json!({"v": 1, "subject": {"kind": "proposal", "id": subject}, "outcome": outcome,
            "principal": {"local": declared}, "surface": "tty", "at": "2026-12-19T00:00:00Z"}),
    )
}

pub fn placement(module: &str) -> String {
    format!("crates/{module}")
}

pub fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent");
    }
    std::fs::write(path, contents).expect("write");
}

pub fn private_data() {
    PRIVATE_DATA.get_or_init(|| {
        let data = Scratch::new("data");
        std::env::set_var("XDG_DATA_HOME", &data.0);
        data
    });
}

pub fn napl_binary() -> &'static Path {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY.get_or_init(|| {
        let built = Command::new(env!("CARGO"))
            .args(["build", "--locked", "-p", "napl", "--bin", "napl"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .status()
            .expect("cargo runs");
        assert!(built.success(), "the napl binary does not build");
        Path::new(env!("CARGO_BIN_EXE_napl-sync-api")).with_file_name("napl")
    })
}

pub fn cli(workspace: &Path, args: &[&str]) -> (i32, Vec<u8>) {
    let output = Command::new(napl_binary())
        .args(args)
        .current_dir(workspace)
        .output()
        .expect("napl runs");
    (output.status.code().expect("an exit code"), output.stdout)
}

pub fn write_prompt(workspace: &Path, module: &str, deps: &[&str], body: &str) {
    write(
        &workspace
            .join(placement(module))
            .join(format!("{module}.napl")),
        &format!(
            "---\nmodule: {module}\ndeps: [{}]\ntargets: [rust]\n---\n{body}\n",
            deps.join(", ")
        ),
    );
    write(
        &workspace.join(placement(module)).join("Cargo.toml"),
        "[package]\n",
    );
}

pub fn land(workspace: &Path, scratch: &Path, module: &str, code: &str) {
    let candidate = scratch.join(format!("candidate-{}", NEXT.fetch_add(1, Ordering::SeqCst)));
    write(&candidate.join(placement(module)).join("src/api.rs"), code);
    let attribution = scratch.join(format!(
        "attribution-{}.yaml",
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    write(
        &attribution,
        &format!(
            "module: {module}\ntarget: rust\nstale: false\nentries:\n  - promptLines: [2, 2]\n    file: \"crates/{module}/src/api.rs\"\n    lines: [1, 1]\n"
        ),
    );
    let (code, out) = cli(
        workspace,
        &[
            "add",
            candidate.to_str().expect("path"),
            "--module",
            module,
            "--attribution",
            attribution.to_str().expect("path"),
        ],
    );
    assert_eq!(code, 0, "add: {}", String::from_utf8_lossy(&out));
    let record = serde_json::from_slice::<Value>(&out).expect("json")["record"]
        .as_str()
        .expect("record")
        .to_string();
    let (code, out) = cli(workspace, &["commit", "--staged", &record]);
    assert_eq!(code, 0, "commit: {}", String::from_utf8_lossy(&out));
}

pub fn head_of(workspace: &Path) -> String {
    napl::disk::open(workspace)
        .head()
        .expect("head")
        .expect("committed")
}

pub struct Closure {
    pub objects: Vec<Obj>,
    pub decisions: Vec<Obj>,
    pub records: Vec<Obj>,
    pub code: BTreeSet<String>,
}

/// What a right client would upload of a workspace's store: `code` names the
/// generated files, which are not among the `objects`.
pub fn closure_of(workspace: &Path) -> Closure {
    let store = napl::disk::open(workspace);
    let mut objects = Vec::new();
    let mut decisions = Vec::new();
    let mut records = Vec::new();
    let mut code = BTreeSet::new();
    for name in store.names().expect("names") {
        let bytes = store.envelope(&name).expect("read").expect("present");
        let verified = verify_object(&name, &bytes).expect("verified");
        match verified.kind.as_wire() {
            "receipt" | "surface" | "line-map" | "claim-lines" | "verdict-detail" => continue,
            "decision" => {
                decisions.push((name, bytes));
                continue;
            }
            "proposal" | "provenance" => {
                records.push((name, bytes));
                continue;
            }
            _ => {}
        }
        if verified.kind == ObjectKind::Tree {
            let tree: Value = serde_json::from_slice(&verified.payload).expect("tree");
            for entry in tree["entries"].as_array().expect("entries") {
                if entry["kind"] == "file" {
                    code.insert(entry["hash"].as_str().expect("hash").to_string());
                }
            }
        }
        objects.push((name, bytes));
    }
    objects.retain(|(name, _)| !code.contains(name));
    Closure {
        objects,
        decisions,
        records,
        code,
    }
}

pub fn greeting_workspace(scratch: &Scratch) -> PathBuf {
    private_data();
    let workspace = scratch.0.join("ws");
    std::fs::create_dir_all(workspace.join(".napl")).expect("ws");
    write_prompt(
        &workspace,
        "base",
        &[],
        "## Greeting\nSay hello. Wave goodbye.",
    );
    land(
        &workspace,
        &scratch.0,
        "base",
        "pub fn greet() -> u8 { 1 }\n",
    );
    workspace
}

pub fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("dir");
    for entry in std::fs::read_dir(from).expect("read") {
        let entry = entry.expect("entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("copy");
        }
    }
}

pub fn advance(
    service: &Service,
    project: &str,
    token: &str,
    name: &str,
    workspace: &Path,
    expected: Option<&str>,
) -> Reply {
    let closure = closure_of(workspace);
    service.upload(project, token, &closure.objects);
    service.relay(project, token, &closure.decisions);
    service.upload(project, token, &closure.records);
    let head = head_of(workspace);
    service.cas(
        project,
        token,
        name,
        json!({"expected": expected, "next": head, "closure": [head]}),
    )
}

pub const PROMPT: &str = "crates/base/base.napl";

pub fn prompt_text(sentences: &str) -> String {
    format!("---\nmodule: base\ndeps: []\ntargets: [rust]\n---\n## Greeting\n{sentences}\n")
}

pub fn approve(workspace: &Path, id: &str, sentences: &str, principal: &str) -> (String, String) {
    approve_text(workspace, id, "base", &prompt_text(sentences), principal)
}

pub fn approve_text(
    workspace: &Path,
    id: &str,
    module: &str,
    result: &str,
    principal: &str,
) -> (String, String) {
    let path = format!("{}/{module}.napl", placement(module));
    let base = std::fs::read_to_string(workspace.join(&path)).expect("prompt");
    let draft = json!({
        "v": 1, "id": id, "module": module, "modulePath": path, "disposition": "amended",
        "ops": [], "attribution": [], "promptRefs": [], "rationale": "r",
        "result": {"hash": napl_store::hash::content_hash(result), "text": result},
    });
    napl::proposals::save_draft(workspace, id, &draft, &base).expect("a draft");
    let proposal = napl::proposals::find(workspace, id).expect("the proposal");
    let decision = napl::review::decision_json(
        &napl::review::proposal_subject(&proposal),
        "approved",
        principal,
        "tty",
        None,
    );
    let name = napl::proposals::record(workspace, &proposal, Some(&decision))
        .expect("recorded")
        .expect("a decision");
    (proposal.object, name)
}

pub fn amend_base(workspace: &Path, scratch: &Path, sentences: &str) -> String {
    let code = format!(
        "pub fn greet() -> u32 {{ {} }}\n",
        NEXT.fetch_add(1, Ordering::SeqCst)
    );
    write(&workspace.join(PROMPT), &prompt_text(sentences));
    land(workspace, scratch, "base", &code);
    head_of(workspace)
}

pub fn transition_at_head(workspace: &Path) -> String {
    let store = napl::disk::open(workspace);
    let event = napl::objects::snapshot_event(&store, &head_of(workspace)).expect("event");
    napl::objects::event_transition(&store, &event).expect("transition")
}

pub fn forged_provenance(transition: &str, proposal: &str, decision: &str) -> Obj {
    frame(
        ObjectKind::Provenance,
        &json!({"v": 1, "transition": transition, "principal": {"local": "x"}, "agent": {"harness": null},
            "promptRefs": [], "proposals": [proposal], "decisions": [decision]}),
    )
}
