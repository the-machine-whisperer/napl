#![cfg(feature = "it")]

mod common;

use common::service::*;
use napl_store::store_hash::ObjectKind;
use napl_sync_api::s3::ObjectStore;
use napl_sync_api::wire::{MAX_BATCH_BYTES, MAX_BATCH_OBJECTS, MAX_OBJECT_BYTES};
use serde_json::{json, Value};
use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

const PLANTED: &str = "a raw prompt that must not travel";
const KEY: &str = "AKIAIOSFODNN7EXAMPLE";

/// A server with the three who use it signed in once, since sign-ins are
/// rate limited.
struct Hosted {
    service: Service,
    alice: String,
    bob: String,
    carol: String,
}

static SHARED: Mutex<Weak<Hosted>> = Mutex::new(Weak::new());

fn start() -> Hosted {
    let service = Service::start();
    let (alice, bob, carol) = (
        service.token(ALICE),
        service.token(BOB),
        service.token(CAROL),
    );
    Hosted {
        service,
        alice,
        bob,
        carol,
    }
}

fn shared() -> Arc<Hosted> {
    let mut slot = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
    slot.upgrade().unwrap_or_else(|| {
        let started = Arc::new(start());
        *slot = Arc::downgrade(&started);
        started
    })
}

struct Project<'a> {
    service: &'a Service,
    name: String,
    alice: String,
    bob: String,
    carol: String,
}

fn project<'a>(hosted: &'a Hosted, name: &str) -> Project<'a> {
    let service = &hosted.service;
    service.provision(&format!("org-{name}"), name, ALICE);
    for (principal, role) in [(BOB, "contributor"), (CAROL, "reviewer")] {
        let path = format!("/v1/p/{name}/members/{principal}");
        service
            .put_json(&path, &hosted.alice, json!({"role": role}))
            .expect(200);
    }
    Project {
        service,
        name: name.to_string(),
        alice: hosted.alice.clone(),
        bob: hosted.bob.clone(),
        carol: hosted.carol.clone(),
    }
}

type Sent = (Obj, bool);
type Answer = (u16, Value);

fn plain(objects: &[Obj]) -> Vec<Sent> {
    objects
        .iter()
        .map(|object| (object.clone(), false))
        .collect()
}

fn part(((name, bytes), relayed): &Sent) -> Vec<u8> {
    let mark = if *relayed { " relayed" } else { "" };
    let mut part = format!("{name} {}{mark}\n", bytes.len()).into_bytes();
    part.extend_from_slice(bytes);
    part
}

fn body(sent: &[Sent]) -> Vec<u8> {
    sent.iter().flat_map(part).collect()
}

impl Project<'_> {
    fn path(&self) -> String {
        format!("/v1/p/{}/objects", self.name)
    }

    fn post(&self, token: &str, body: Vec<u8>) -> Reply {
        self.service
            .send("POST", &self.path(), Some(token), Some(body))
    }

    /// Bob's request on a connection of its own: a server that is full has
    /// closed the ones left idle.
    fn anew(&self, method: &str, path: &str, body: Vec<u8>) -> Reply {
        self.service.runtime.block_on(async {
            let http = reqwest::Client::builder()
                .pool_max_idle_per_host(0)
                .timeout(Duration::from_secs(1800))
                .build()
                .expect("a client");
            let method = reqwest::Method::from_bytes(method.as_bytes()).expect("a method");
            let sent = http
                .request(method, format!("{}{path}", self.service.base))
                .bearer_auth(&self.bob)
                .body(body)
                .send()
                .await
                .expect("the server answers");
            let status = sent.status().as_u16();
            let bytes = sent.bytes().await.expect("a body").to_vec();
            Reply { status, bytes }
        })
    }

    fn put(&self, token: &str, ((name, bytes), relayed): &Sent) -> Answer {
        let query = if *relayed { "?relayed=true" } else { "" };
        let path = format!("{}/{name}{query}", self.path());
        let reply = self
            .service
            .send("PUT", &path, Some(token), Some(bytes.clone()));
        (reply.status, reply.json())
    }

    fn puts(&self, token: &str, sent: &[Sent]) -> Vec<Answer> {
        sent.iter().map(|one| self.put(token, one)).collect()
    }

    #[track_caller]
    fn batch(&self, token: &str, sent: &[Sent]) -> Vec<Answer> {
        answers(&self.post(token, body(sent)), sent)
    }

    fn rows(&self, sql: &str) -> Vec<String> {
        let sql = format!(
            "select t::text from ({}) t",
            sql.replace("$p", &format!("'{}'", self.name))
        );
        self.service
            .admin_rows(&sql)
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    fn store(&self) -> ObjectStore {
        ObjectStore::new(&self.service.infra.s3_config(), &common::plain()).expect("a store")
    }

    fn in_bucket(&self, name: &str) -> bool {
        self.held_by(&self.store(), name)
    }

    fn held_by(&self, store: &ObjectStore, name: &str) -> bool {
        self.service
            .runtime
            .block_on(store.get(&self.name, name))
            .expect("the bucket answers")
            .is_some()
    }

    fn get(&self, name: &str) -> (u16, Vec<u8>) {
        let path = format!("{}/{name}", self.path());
        let reply = self.service.get(&path, Some(&self.alice));
        (reply.status, reply.bytes)
    }

    /// Everything an upload leaves behind, without the project's own name, the
    /// times and the request ids.
    fn left(&self, sent: &[Sent]) -> Vec<(&'static str, Vec<String>)> {
        let mut left: Vec<(&'static str, Vec<String>)> = [
            ("audit", "select action, target, actor, after from audit where project = $p and action in ('ingress.refused', 'decision') order by seq"),
            ("objects", "select hash, kind, size, uploaded_by from objects where project = $p order by hash"),
            ("edges", "select src, dst, role, promisable from edges where project = $p order by src, dst, role"),
            ("decisions", "select hash, subject_kind, subject_id, outcome, declared_principal, surface from decisions where project = $p order by hash"),
            ("attested", "select hash, principal from decision_uploads where project = $p order by hash, principal"),
            ("prompt_refs", "select proposal, ref_id, hmac, harness, session, excerpt, principal from prompt_refs where project = $p order by proposal, ref_id"),
            ("usage", "select used_bytes from project_usage where project = $p"),
        ]
        .into_iter()
        .map(|(what, sql)| (what, self.rows(sql)))
        .collect();
        let stored = sent.iter().map(|((name, _), _)| {
            let (status, bytes) = self.get(name);
            format!(
                "{name} bucket {} get {status} {}",
                self.in_bucket(name),
                napl_sync_api::envelope::sha256_hex(if status == 200 { &bytes } else { b"" })
            )
        });
        left.push(("stored", stored.collect()));
        left
    }

    /// The object rows, the bytes in the bucket and the count of bytes agree.
    #[track_caller]
    fn nothing_half_kept(&self, sent: &[Sent]) -> Vec<String> {
        let mut total = 0;
        let mut kept = Vec::new();
        let (store, rows) = (
            self.store(),
            self.rows("select hash from objects where project = $p"),
        );
        for ((name, bytes), _) in sent {
            let row = rows.contains(&format!("({name})"));
            assert_eq!(row, self.held_by(&store, name), "row and bytes of {name}");
            if row && !kept.contains(name) {
                total += bytes.len();
                kept.push(name.clone());
            }
        }
        let used = self.rows("select used_bytes from project_usage where project = $p");
        assert_eq!(used, [format!("({total})")]);
        kept
    }

    fn ingress_rows(&self) -> usize {
        self.rows("select seq from audit where project = $p and action = 'ingress.refused'")
            .len()
    }

    #[track_caller]
    fn untouched(&self, sent: &[Sent]) {
        assert_eq!(self.nothing_half_kept(sent), Vec::<String>::new());
        assert_eq!(self.ingress_rows(), 0);
    }
}

#[track_caller]
fn answers(reply: &Reply, sent: &[Sent]) -> Vec<Answer> {
    let answered = reply.expect(200).json();
    assert_eq!(answered["v"], 1);
    let results = answered["results"].as_array().expect("results");
    assert_eq!(results.len(), sent.len(), "one result for each object");
    results
        .iter()
        .zip(sent)
        .map(|(result, ((name, _), _))| {
            assert_eq!(result["name"], json!(name), "in the order sent");
            let status = result["status"].as_u64().expect("a status");
            (
                u16::try_from(status).expect("a status"),
                result["body"].clone(),
            )
        })
        .collect()
}

fn said(answers: &[Answer]) -> Vec<String> {
    answers
        .iter()
        .map(|(status, body)| {
            let word = body["stored"].as_str().or(body["outcome"].as_str());
            format!("{status} {}", word.expect("a word"))
        })
        .collect()
}

/// A blob whose bytes, header included, are exactly so many.
fn blob_of(size: usize, fill: char) -> Obj {
    let payload = (size.saturating_sub(40)..size)
        .find(|&payload| format!("napl-store blob v1 {payload}\n").len() + payload == size)
        .expect("a payload of this size");
    let text = fill.to_string().repeat(payload);
    let object = blob(&text);
    assert_eq!(object.1.len(), size);
    object
}

fn raw(token: &str, payload: &str) -> Obj {
    let bytes = format!("napl-store {token} v1 {}\n{payload}", payload.len()).into_bytes();
    (napl_sync_api::envelope::sha256_hex(&bytes), bytes)
}

fn hex(digit: char) -> String {
    digit.to_string().repeat(64)
}

fn code_tree(code: &Obj) -> Obj {
    frame(
        ObjectKind::Tree,
        &json!({"entries": [{"name": "api.rs", "kind": "file", "hash": code.0, "mode": 33188}]}),
    )
}

fn proposal(id: &str) -> Obj {
    frame(
        ObjectKind::Proposal,
        &json!({"v": 1, "id": id, "base": hex('a'), "basePrompt": hex('b'), "resultPrompt": hex('c'),
            "module": "m", "modulePath": "m.napl", "ops": [], "attribution": [], "claimFiles": {},
            "claimLines": {}, "disposition": "amended", "rationale": "r", "resolves": null,
            "promptRefs": [{"id": "01J", "hmac": "h", "harness": "codex", "session": "s", "turn": "t",
                "parent": "p", "excerpt": "e"}]}),
    )
}

/// One object of each class that may never be sent and of each ordinary refusal
/// of an object, among good ones, and names twice.
fn mixed() -> Vec<Sent> {
    let good = blob("a prompt that may travel");
    let code = blob("pub fn secret_sauce() {}\n");
    let approved = proposal("p-approved");
    let draft = proposal("p-draft");
    let unsynced = raw("receipt", &format!("{{\"note\": \"{PLANTED}\"}}"));
    let member = frame(
        ObjectKind::Event,
        &json!({"content": hex('a'), "parents": [], "leaked": PLANTED}),
    );
    let secret = blob(&format!("aws_access_key_id = {KEY}\n"));
    let misnamed = (hex('1'), blob("named otherwise").1);
    let carried = decision("p-other", "approved", CAROL);
    let mut sent = plain(&[
        good.clone(),
        unsynced.clone(),
        code_tree(&code),
        code,
        member,
        draft,
        decision(&approved.0, "approved", BOB),
        approved,
        secret.clone(),
        misnamed,
        decision("p", "perhaps", BOB),
        blob_of(MAX_OBJECT_BYTES + 1, 'x'),
        good,
        unsynced,
    ]);
    sent.push((carried, true));
    sent.push((secret, false));
    sent.push((blob("the last good one"), false));
    sent
}

#[test]
fn the_same_objects_give_the_same_answers_rows_and_bytes_by_put_and_in_a_batch() {
    let hosted = shared();
    let service = &hosted.service;
    let (by_put, by_batch) = (project(&hosted, "same-put"), project(&hosted, "same-batch"));
    let sent = mixed();
    let put = by_put.puts(&by_put.bob, &sent);
    let batch = by_batch.batch(&by_batch.bob, &sent);
    assert_eq!(batch, put);
    assert_eq!(
        said(&batch),
        [
            "201 created",
            "422 kind-not-syncable",
            "201 created",
            "422 code-not-syncable",
            "422 member-not-syncable",
            "422 draft-not-syncable",
            "201 created",
            "201 created",
            "422 secret-detected",
            "422 envelope-invalid",
            "422 decision-invalid",
            "413 resource-limit",
            "200 exists",
            "422 kind-not-syncable",
            "201 created",
            "422 secret-detected",
            "201 created",
        ]
    );
    let left = by_batch.left(&sent);
    assert_eq!(left, by_put.left(&sent));

    let never = [1, 3, 4, 5, 8, 13, 15];
    let rows: Vec<String> = never
        .iter()
        .map(|&at| {
            let ((name, bytes), _) = &sent[at];
            let outcome = batch[at].1["outcome"].as_str().expect("an outcome");
            format!("(ingress.refused,{outcome}:{name},server,{})", bytes.len())
        })
        .collect();
    let refused: Vec<String> = left[0]
        .1
        .iter()
        .filter(|row| row.starts_with("(ingress.refused"))
        .cloned()
        .collect();
    assert_eq!(refused, rows);
    for at in never {
        let name = &sent[at].0 .0;
        assert_eq!(by_batch.get(name).0, 404);
        assert!(!by_batch.in_bucket(name));
    }

    let by_reviewer = plain(&[
        blob("a reviewer's blob"),
        raw("surface", PLANTED),
        decision("p-carol", "approved", CAROL),
    ]);
    let put = by_put.puts(&by_put.carol, &by_reviewer);
    let batch = by_batch.batch(&by_batch.carol, &by_reviewer);
    assert_eq!(batch, put);
    assert_eq!(
        said(&batch),
        ["403 forbidden", "422 kind-not-syncable", "201 created"]
    );
    assert_eq!(by_batch.left(&by_reviewer), by_put.left(&by_reviewer));

    let said_of = format!("{batch:?}{:?}{}", by_batch.left(&sent), service.logs());
    assert!(!said_of.contains(PLANTED));
    assert!(!said_of.contains(KEY));
}

#[test]
fn the_quota_reached_in_the_middle_refuses_what_does_not_fit_as_a_put_does() {
    let hosted = shared();
    let service = &hosted.service;
    let (by_put, by_batch) = (
        project(&hosted, "quota-put"),
        project(&hosted, "quota-batch"),
    );
    let first = blob("first");
    let big = blob(&"b".repeat(4096));
    let small = blob("small");
    let more = blob("one more than fits");
    let room = (first.1.len() + small.1.len()).to_string();
    for project in [&by_put.name, &by_batch.name] {
        let (ok, message) = operator(
            &service.infra,
            &["quota", "--project", project, "--bytes", &room],
        );
        assert!(ok, "{message}");
    }
    let sent = plain(&[first.clone(), big, small, first, more]);
    let put = by_put.puts(&by_put.bob, &sent);
    let batch = by_batch.batch(&by_batch.bob, &sent);
    assert_eq!(batch, put);
    assert_eq!(
        said(&batch),
        [
            "201 created",
            "413 quota-exceeded",
            "201 created",
            "200 exists",
            "413 quota-exceeded"
        ]
    );
    assert_eq!(by_batch.left(&sent), by_put.left(&sent));
    by_batch.nothing_half_kept(&sent[..3]);
}

#[test]
fn a_body_that_is_not_of_the_form_is_refused_whole_and_leaves_nothing() {
    let hosted = shared();
    let service = &hosted.service;
    let project = project(&hosted, "form");
    let told = service
        .get("/v1/p/form/refs", Some(&project.bob))
        .expect(200)
        .json();
    assert_eq!(
        told["batch"],
        json!({"maxObjects": 256, "maxBytes": 16_842_752})
    );
    assert_eq!((MAX_BATCH_OBJECTS, MAX_BATCH_BYTES), (256, 16_842_752));

    let sent = plain(&[raw("receipt", PLANTED), blob("good before the bad one")]);
    let good = body(&sent);
    let next = blob("next");
    let (name, bytes) = (&next.0, &next.1);
    let length = bytes.len();
    let headed = |header: String| {
        let mut all = good.clone();
        all.extend_from_slice(header.as_bytes());
        all.extend_from_slice(bytes);
        all
    };
    let upper = name.to_uppercase();
    let short = &name[1..];
    let long = format!("{name}{}", " ".repeat(40));
    let bad = vec![
        Vec::new(),
        b"\n".to_vec(),
        headed(format!("{name} {length}")),
        headed(format!("{upper} {length}\n")),
        headed(format!("{short} {length}\n")),
        headed(format!("{short}g {length}\n")),
        headed(format!("{name}\n")),
        headed(format!("{name} \n")),
        headed(format!("{name} 0{length}\n")),
        headed(format!("{name} 00\n")),
        headed(format!("{name} +{length}\n")),
        headed(format!("{name} {length}.0\n")),
        headed(format!("{name} 100000000\n")),
        headed(format!("{name}  {length}\n")),
        headed(format!(" {name} {length}\n")),
        headed(format!("{name} {length} \n")),
        headed(format!("{name} {length}\r\n")),
        headed(format!("{name} {length} Relayed\n")),
        headed(format!("{name} {length} relayed relayed\n")),
        headed(format!("{name} {length} forged\n")),
        headed(format!("{long} {length}\n")),
        headed(format!("{name} {}\n", length + 1)),
        headed(format!("{name} {}\n", length - 1)),
        [good.clone(), name.clone().into_bytes()].concat(),
        [good.clone(), b"\n".to_vec()].concat(),
    ];
    for sent_body in bad {
        let shown = String::from_utf8_lossy(&sent_body).into_owned();
        let reply = project.post(&project.bob, sent_body);
        assert_eq!(
            (reply.status, reply.json()["outcome"].as_str()),
            (400, Some("usage")),
            "{shown}: {}",
            reply.text()
        );
    }
    for query in ["?relayed=true", "?relayed=false", "?x", "?"] {
        let path = format!("{}{query}", project.path());
        service
            .send("POST", &path, Some(&project.bob), Some(good.clone()))
            .refused(400, "usage");
    }
    project.untouched(&sent);
    project.untouched(&plain(std::slice::from_ref(&next)));

    let batch = project.batch(&project.bob, &sent);
    assert_eq!(said(&batch), ["422 kind-not-syncable", "201 created"]);
    assert_eq!(project.ingress_rows(), 1);
}

#[test]
fn the_limits_hold_on_both_sides_of_their_edge() {
    let hosted = shared();
    let project = project(&hosted, "limits");
    let many = |from: usize, count: usize| {
        let blobs: Vec<Obj> = (from..from + count)
            .map(|n| blob(&format!("number {n}")))
            .collect();
        plain(&blobs)
    };
    let too_many = many(1000, MAX_BATCH_OBJECTS + 1);
    project
        .post(&project.bob, body(&too_many))
        .refused(413, "resource-limit");
    project.untouched(&too_many);

    let largest = blob_of(MAX_OBJECT_BYTES, 'a');
    let head = |sent: &Sent| part(sent).len() - sent.0 .1.len();
    let first = (largest, false);
    let room = MAX_BATCH_BYTES - part(&first).len();
    let size = room - head(&(blob_of(65_000, 'b'), false));
    let filled = vec![first, (blob_of(size, 'b'), false)];
    assert_eq!(body(&filled).len(), MAX_BATCH_BYTES);
    let over = vec![filled[0].clone(), (blob_of(size + 1, 'c'), false)];
    assert_eq!(body(&over).len(), MAX_BATCH_BYTES + 1);
    project
        .post(&project.bob, body(&over))
        .refused(413, "resource-limit");
    project.untouched(&over);
    let batch = project.batch(&project.bob, &filled);
    assert_eq!(said(&batch), ["201 created", "201 created"]);

    let full = many(0, MAX_BATCH_OBJECTS);
    let batch = project.batch(&project.bob, &full);
    assert_eq!(said(&batch), vec!["201 created"; MAX_BATCH_OBJECTS]);

    let empty = (napl_sync_api::envelope::sha256_hex(b""), Vec::new());
    let mut longest = part(&(empty.clone(), true));
    longest.extend(part(&(blob("after an empty part"), false)));
    let sent = [(empty, true), (blob("after an empty part"), false)];
    let batch = answers(&project.post(&project.bob, longest), &sent);
    assert_eq!(said(&batch), ["422 envelope-invalid", "201 created"]);
}

fn admin(service: &Service) -> tokio_postgres::Client {
    service.runtime.block_on(async {
        let (client, connection) =
            tokio_postgres::connect(&service.infra.admin_url(), tokio_postgres::NoTls)
                .await
                .expect("admin");
        tokio::spawn(connection);
        client
    })
}

fn run(service: &Service, client: &tokio_postgres::Client, sql: &str) {
    service
        .runtime
        .block_on(client.batch_execute(sql))
        .expect("runs");
}

fn count(service: &Service, client: &tokio_postgres::Client, sql: &str) -> i64 {
    service
        .runtime
        .block_on(client.query_one(sql, &[]))
        .expect("counts")
        .get(0)
}

/// The statements of the server that wait or hold a transaction.
fn busy(service: &Service, client: &tokio_postgres::Client) -> i64 {
    count(
        service,
        client,
        "select count(*) from pg_stat_activity where usename = 'napl_sync_service' \
         and (state = 'idle in transaction' or wait_event_type = 'Lock')",
    )
}

/// Holds a table while `sending` runs, until the server waits for it, does
/// `then`, and lets the table go.
fn held_at<T: Send>(
    service: &Service,
    table: &str,
    sending: impl FnOnce() -> T + Send,
    then: impl FnOnce(&tokio_postgres::Client),
) -> T {
    let (holder, watcher) = (admin(service), admin(service));
    run(
        service,
        &holder,
        &format!("begin; lock table {table} in access exclusive mode"),
    );
    std::thread::scope(|scope| {
        let sending = scope.spawn(sending);
        let from = Instant::now();
        while count(
            service,
            &watcher,
            "select count(*) from pg_stat_activity where usename = 'napl_sync_service' and wait_event_type = 'Lock'",
        ) == 0
        {
            assert!(from.elapsed() < Duration::from_secs(60), "never held at {table}");
            std::thread::sleep(Duration::from_millis(5));
        }
        then(&watcher);
        run(service, &holder, "commit");
        sending.join().expect("sent")
    })
}

/// Sends the head of a batch and so much of its body.
fn begun(project: &Project<'_>, body: &[u8], so_much: usize) -> TcpStream {
    let address = project.service.base.trim_start_matches("http://");
    let mut stream = TcpStream::connect(address).expect("connects");
    let head = format!(
        "POST {} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {}\r\ncontent-length: {}\r\n\r\n",
        project.path(),
        project.bob,
        body.len()
    );
    stream.write_all(head.as_bytes()).expect("sends");
    stream.write_all(&body[..so_much]).expect("sends");
    stream
}

/// Five objects, of which the second is an approved proposal: judging it reads
/// the decisions, and storing it writes its prompt references.
fn five(project: &Project<'_>, label: &str) -> Vec<Sent> {
    let approved = proposal(label);
    project.service.upload(
        &project.name,
        &project.bob,
        &[decision(&approved.0, "approved", BOB)],
    );
    plain(&[
        blob(&format!("{label} one")),
        approved,
        blob(&format!("{label} three")),
        raw("receipt", label),
        blob(&format!("{label} five")),
    ])
}

fn kept_of_five(project: &Project<'_>, sent: &[Sent]) -> Vec<bool> {
    let mut all = sent.to_vec();
    let approval = decision(&sent[1].0 .0, "approved", BOB);
    all.push((approval, false));
    let kept = project.nothing_half_kept(&all);
    sent.iter()
        .map(|((name, _), _)| kept.contains(name))
        .collect()
}

#[test]
fn a_freeze_a_removal_and_a_cut_in_the_middle_of_a_batch() {
    let hosted = &start();
    let service = &hosted.service;
    let freeze = |name: &str| {
        let (ok, message) = operator(&service.infra, &["freeze", "--project", name]);
        assert!(ok, "{message}");
    };
    let remove = |project: &Project<'_>| {
        let path = format!("/v1/p/{}/members/{BOB}", project.name);
        service
            .send("DELETE", &path, Some(&project.alice), None)
            .expect(204);
    };
    for ending in ["freeze", "removal"] {
        let by_put = project(hosted, &format!("{ending}-put"));
        let by_batch = project(hosted, &format!("{ending}-batch"));
        let (sent_put, sent) = (five(&by_put, ending), five(&by_batch, ending));
        assert_eq!(sent_put, sent);
        let act = |project: &Project<'_>| match ending {
            "freeze" => freeze(&project.name),
            _ => remove(project),
        };
        let put = held_at(
            service,
            "decisions",
            || by_put.puts(&by_put.bob, &sent),
            |_| act(&by_put),
        );
        let batch = held_at(
            service,
            "decisions",
            || by_batch.batch(&by_batch.bob, &sent),
            |_| act(&by_batch),
        );
        assert_eq!(batch, put, "{ending}");
        println!("{ending}: {:?}", said(&batch));
        assert_eq!(said(&batch)[0], "201 created");
        for answer in &batch[1..] {
            assert!(answer.0 >= 400, "{ending}: {batch:?}");
        }
        assert_eq!(by_batch.left(&sent), by_put.left(&sent), "{ending}");
        assert_eq!(
            kept_of_five(&by_batch, &sent),
            [true, false, false, false, false]
        );
        assert_eq!(by_batch.ingress_rows(), 0);
    }

    let cut = project(hosted, "cut-body");
    let sent = five(&cut, "cut in the body");
    let whole = body(&sent);
    for so_much in [1, part(&sent[0]).len(), whole.len() - 1] {
        let stream = begun(&cut, &whole, so_much);
        std::thread::sleep(Duration::from_millis(300));
        drop(stream);
    }
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(
        kept_of_five(&cut, &sent),
        [false, false, false, false, false]
    );
    assert_eq!(cut.ingress_rows(), 0);

    for (table, label, kept) in [
        ("decisions", "cut-judging", false),
        ("prompt_refs", "cut-storing", true),
    ] {
        let cut = project(hosted, label);
        let sent = five(&cut, label);
        let whole = body(&sent);
        let stream = Mutex::new(None);
        held_at(
            service,
            table,
            || *stream.lock().expect("the stream") = Some(begun(&cut, &whole, whole.len())),
            |_| {
                std::thread::sleep(Duration::from_millis(100));
                drop(stream.lock().expect("the stream").take());
                std::thread::sleep(Duration::from_millis(200));
            },
        );
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(
            kept_of_five(&cut, &sent),
            [true, kept, false, false, false],
            "{label}"
        );
        assert_eq!(cut.ingress_rows(), 1, "{label}");
        assert_eq!(busy(service, &admin(service)), 0, "{label}");
    }
}

struct Stops<'a>(&'a AtomicBool);

impl Drop for Stops<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn more_files(many: libc::rlim_t) {
    let mut bounds = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut bounds), 0);
        bounds.rlim_cur = bounds.rlim_cur.max(bounds.rlim_max.min(many));
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &bounds), 0);
    }
}

/// Sends requests that are refused from many lanes until told to stop.
fn crowd(service_base: &str, path: &str, lanes: usize, stop: &AtomicBool) {
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    runtime.block_on(async {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(400))
            .build()
            .expect("a client");
        while !stop.load(Ordering::Relaxed) {
            let sent: Vec<_> = (0..lanes)
                .map(|lane| {
                    let refused = http
                        .post(format!("{service_base}{path}"))
                        .bearer_auth(format!("wrong{lane}"))
                        .body("nothing");
                    tokio::spawn(refused.send())
                })
                .collect();
            for one in sent {
                let _ = one.await;
            }
        }
    });
}

/// Connections that begin a request and say no more.
fn half_heads(service: &Service, many: usize) -> Vec<TcpStream> {
    let address = service.base.trim_start_matches("http://");
    (0..many)
        .map(|_| {
            let mut stream = TcpStream::connect(address).expect("connects");
            let sent = stream.write_all(b"GET /healthz HTTP/1.1\r\nhost: x\r\n");
            sent.expect("sends");
            stream
        })
        .collect()
}

#[test]
fn a_full_batch_is_answered_beside_a_crowd_and_takes_no_more_than_a_put() {
    more_files(16_384);
    let hosted = &start();
    let service = &hosted.service;
    let project = project(hosted, "crowd");

    let alone = proposal("alone");
    let among = proposal("among");
    for proposal in [&alone, &among] {
        service.upload(
            "crowd",
            &project.bob,
            &[decision(&proposal.0, "approved", BOB)],
        );
    }
    let of_a_put = Mutex::new(0);
    let answer = held_at(
        service,
        "decisions",
        || project.put(&project.bob, &(alone, false)),
        |watcher| *of_a_put.lock().expect("a count") = busy(service, watcher),
    );
    assert_eq!(answer.0, 201, "{answer:?}");
    let few = plain(&[blob("before"), among, blob("behind")]);
    let of_a_batch = Mutex::new(0);
    let batch = held_at(
        service,
        "decisions",
        || project.batch(&project.bob, &few),
        |watcher| *of_a_batch.lock().expect("a count") = busy(service, watcher),
    );
    assert_eq!(said(&batch), ["201 created"; 3]);
    let of_a_put = *of_a_put.lock().expect("a count");
    assert_eq!(*of_a_batch.lock().expect("a count"), of_a_put);
    assert_eq!(of_a_put, 1);

    let beside = self::project(hosted, "beside");
    let crowded: Vec<Obj> = (0..MAX_BATCH_OBJECTS)
        .map(|n| blob(&format!("beside a crowd {n}")))
        .collect();
    let sent = plain(&crowded);
    let mut silent = half_heads(service, 4600);
    let first = &mut silent[0];
    first
        .set_read_timeout(Some(Duration::from_secs(60)))
        .expect("a timeout");
    let closed = first.read(&mut [0]);
    assert!(
        !matches!(&closed, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "the server never was full"
    );
    let stop = &AtomicBool::new(false);
    let batch = std::thread::scope(|scope| {
        let _stops = Stops(stop);
        for path in ["/v1/p/beside/objects", "/v1/p/beside/tokens"] {
            scope.spawn(move || crowd(&service.base, path, 50, stop));
        }
        std::thread::sleep(Duration::from_secs(1));
        let from = Instant::now();
        for turn in 0..5 {
            let object = blob(&format!("alone beside a crowd {turn}"));
            let path = format!("{}/{}", beside.path(), object.0);
            let reply = beside.anew("PUT", &path, object.1);
            assert!(matches!(reply.status, 201 | 503), "{}", reply.text());
        }
        println!("5 PUTs beside the crowd: {:?}", from.elapsed());
        let from = Instant::now();
        let batch = answers(&beside.anew("POST", &beside.path(), body(&sent)), &sent);
        println!(
            "a batch of {MAX_BATCH_OBJECTS} beside the crowd: {:?}",
            from.elapsed()
        );
        let connections = count(
            service,
            &admin(service),
            "select count(*) from pg_stat_activity where usename = 'napl_sync_service'",
        );
        assert!(connections <= 37, "{connections}");
        batch
    });
    let mut all = sent.clone();
    all.extend(plain(
        &(0..5)
            .map(|turn| blob(&format!("alone beside a crowd {turn}")))
            .collect::<Vec<_>>(),
    ));
    let mut kept = beside.nothing_half_kept(&all);
    kept.retain(|name| sent.iter().any(|((sent, _), _)| sent == name));
    let (mut created, mut begun) = (0, 0);
    for ((status, body), ((name, _), _)) in batch.iter().zip(&sent) {
        begun += usize::from(body["retryAfterSeconds"] != 0);
        match status {
            201 => {
                created += 1;
                assert!(kept.contains(name), "{name}");
            }
            _ => assert_eq!(body["outcome"], "unavailable", "{status} {body}"),
        }
    }
    println!("{created} of {begun} begun and {MAX_BATCH_OBJECTS} sent were stored");
    assert_eq!(kept.len(), created);
    assert!(
        created > begun / 2,
        "only {created} of {begun} begun were stored"
    );
}

/// The status of the one answer that comes next on a connection that stays open.
fn status_of(stream: &mut TcpStream) -> std::io::Result<u16> {
    let (mut seen, mut some) = (Vec::new(), [0; 1024]);
    loop {
        if let Some((head, body)) = String::from_utf8_lossy(&seen).split_once("\r\n\r\n") {
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .and_then(|length| length.parse().ok())
                .unwrap_or(0);
            if body.len() >= length {
                let status = head.split(' ').nth(1).and_then(|code| code.parse().ok());
                return Ok(status.expect("a status"));
            }
        }
        let read = stream.read(&mut some)?;
        if read == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        seen.extend_from_slice(&some[..read]);
    }
}

fn ask(stream: &mut TcpStream, token: &str, path: &str) {
    let head = format!("GET {path} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {token}\r\n\r\n");
    stream.write_all(head.as_bytes()).expect("sends");
}

/// A connection of its own whose first request was refused.
fn refused_once(service: &Service) -> TcpStream {
    let address = service.base.trim_start_matches("http://");
    let mut stream = TcpStream::connect(address).expect("connects");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("a timeout");
    ask(&mut stream, "wrong", "/v1/p/turns/refs");
    assert_eq!(status_of(&mut stream).expect("answers"), 401);
    stream
}

/// On a full server 64 who were refused once begin a long poll, one for each
/// turn there is. The next who was refused once is answered all the same. Each
/// is in before the next connects: one that still waits is closed first.
#[test]
fn a_turn_of_a_full_server_is_given_back_once_the_caller_is_let_in() {
    more_files(16_384);
    let hosted = &start();
    let service = &hosted.service;
    let project = project(hosted, "turns");
    let mut silent = half_heads(service, 4600);
    let first = &mut silent[0];
    first
        .set_read_timeout(Some(Duration::from_secs(60)))
        .expect("a timeout");
    let closed = first.read(&mut [0]);
    assert!(
        !matches!(&closed, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "the server never was full"
    );
    let waiting: Vec<TcpStream> = (0..64)
        .map(|_| {
            let mut stream = refused_once(service);
            let feed = "/v1/p/turns/events?after=999999&wait=25";
            ask(&mut stream, &project.bob, feed);
            std::thread::sleep(Duration::from_millis(50));
            stream
        })
        .collect();
    std::thread::sleep(Duration::from_secs(2));
    let mut next = refused_once(service);
    let from = Instant::now();
    ask(&mut next, &project.bob, "/v1/p/turns/refs");
    let status = status_of(&mut next).expect("answered while the long polls wait");
    println!("beside 64 long polls: {:?}", from.elapsed());
    assert_eq!(status, 200);
    assert!(from.elapsed() < Duration::from_secs(5));
    for mut stream in waiting {
        stream.set_nonblocking(true).expect("does not wait");
        let none = stream.read(&mut [0]);
        assert!(
            matches!(&none, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "a long poll was answered or closed: {none:?}"
        );
    }
}

/// Every object takes 0.4 s, so 200 of them take longer than the minute in
/// which a batch begins one.
#[test]
fn a_batch_begins_no_further_object_a_minute_after_its_body_has_come() {
    let hosted = &start();
    let service = &hosted.service;
    let project = project(hosted, "slow");
    let client = admin(service);
    run(
        service,
        &client,
        "create function napl_slow() returns trigger language plpgsql \
         as 'begin perform pg_sleep(0.4); return new; end'; \
         create trigger napl_slow before insert on objects \
         for each row execute function napl_slow()",
    );
    let sent = plain(
        &(0..200)
            .map(|n| blob(&format!("slow {n}")))
            .collect::<Vec<_>>(),
    );
    let from = Instant::now();
    let answered = project.batch(&project.bob, &sent);
    let took = from.elapsed();
    let begun = answered
        .iter()
        .take_while(|(status, _)| *status == 201)
        .count();
    println!("{begun} of {} stored in {took:?}", sent.len());
    assert!(
        took > Duration::from_secs(60) && took < Duration::from_secs(70),
        "{took:?}"
    );
    assert!(begun > 0 && begun < sent.len(), "{begun}");
    for (status, body) in &answered[begun..] {
        assert_eq!(
            (
                *status,
                body["outcome"].as_str(),
                body["retryAfterSeconds"].as_u64()
            ),
            (503, Some("unavailable"), Some(0)),
            "{body}"
        );
    }
    let kept = project.nothing_half_kept(&sent);
    let first: Vec<&String> = sent[..begun].iter().map(|((name, _), _)| name).collect();
    assert_eq!(kept.iter().collect::<Vec<_>>(), first);
    run(service, &client, "drop trigger napl_slow on objects");
    let rest = project.batch(&project.bob, &sent[begun..]);
    assert_eq!(said(&rest), vec!["201 created"; sent.len() - begun]);
}
