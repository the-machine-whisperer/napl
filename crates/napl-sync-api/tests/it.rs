#![cfg(feature = "it")]

mod common;

use common::{plain, Infra, PG_DB};
use napl_store::store_hash::{canonical_json, envelope_bytes, object_name, ObjectKind};
use napl_sync_api::auth::AuthMode;
use napl_sync_api::db::{Db, STATEMENT_TIMEOUT};
use napl_sync_api::maintenance;
use napl_sync_api::query::QueryConfig;
use napl_sync_api::s3::ObjectStore;
use napl_sync_api::server::{router, App, Settings};
use napl_sync_api::wire::CONTRACT_VERSION;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_postgres::NoTls;

const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const FIRST_REQUEST_AFTER_FAULT: Duration = Duration::from_secs(2);
const LOCK_HELD_SLACK: Duration = Duration::from_secs(2);
const KILL_ROUNDS: usize = 8;
const WARM_REQUESTS: usize = 12;
const AUDIT_FAILURE_REF: &str = "branches/audit-fails";
const FAILING_AUDIT_TRIGGER: &str = r#"
create or replace function audit_probe_refuses() returns trigger as $$
begin
    raise exception 'the audit probe refuses this insert';
end;
$$ language plpgsql;
create trigger audit_probe before insert on audit
    for each row when (new.target = 'branches/audit-fails') execute function audit_probe_refuses();
"#;
const DROP_FAILING_AUDIT_TRIGGER: &str =
    "drop trigger audit_probe on audit; drop function audit_probe_refuses();";

type Check = Result<(), String>;

#[derive(Clone)]
struct Server {
    base: String,
    db: Db,
    http: reqwest::Client,
}

async fn start(infra: &Infra, mode: AuthMode) -> Result<Server, String> {
    start_at(infra, &infra.service_url(), mode).await
}

async fn start_at(infra: &Infra, service_url: &str, mode: AuthMode) -> Result<Server, String> {
    let db = Db::connect(service_url, Some(&infra.admin_url()), &plain())?;
    db.migrate().await?;
    let store = ObjectStore::new(&infra.s3_config(), &plain())?;
    let settings = Settings {
        mode,
        public_url: "http://127.0.0.1".to_string(),
        client_address_header: None,
        query: QueryConfig::new(env!("CARGO_BIN_EXE_napl-sync-api").into()),
    };
    let app = Arc::new(App::new(db.clone(), store, settings));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|error| error.to_string())?;
    let base = format!(
        "http://{}",
        listener.local_addr().map_err(|error| error.to_string())?
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, router(app)).await;
    });
    let http = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|error| error.to_string())?;
    Ok(Server { base, db, http })
}

struct Reply {
    status: u16,
    bytes: Vec<u8>,
    request_id: Option<String>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or(Value::Null)
    }
}

impl Server {
    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<Vec<u8>>,
        headers: &[(&str, &str)],
    ) -> Result<Reply, String> {
        let method =
            reqwest::Method::from_bytes(method.as_bytes()).map_err(|error| error.to_string())?;
        let mut request = self.http.request(method, format!("{}{path}", self.base));
        for (key, value) in headers {
            request = request.header(*key, *value);
        }
        if let Some(body) = body {
            request = request.body(body);
        }
        let response = request.send().await.map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        let request_id = response
            .headers()
            .get("x-request-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let bytes = response
            .bytes()
            .await
            .map_err(|error| error.to_string())?
            .to_vec();
        Ok(Reply {
            status,
            bytes,
            request_id,
        })
    }

    async fn post(&self, project: &str, tail: &str, body: &Value) -> Result<Reply, String> {
        let path = format!("/v1/p/{project}/{tail}");
        self.send(
            "POST",
            &path,
            Some(body.to_string().into_bytes()),
            &[("content-type", "application/json")],
        )
        .await
    }

    async fn get(&self, project: &str, tail: &str) -> Result<Reply, String> {
        self.send("GET", &format!("/v1/p/{project}/{tail}"), None, &[])
            .await
    }

    async fn put(&self, project: &str, name: &str, bytes: &[u8]) -> Result<Reply, String> {
        let path = format!("/v1/p/{project}/objects/{name}");
        self.send(
            "PUT",
            &path,
            Some(bytes.to_vec()),
            &[("content-type", "application/octet-stream")],
        )
        .await
    }

    async fn cas(&self, project: &str, name: &str, body: Value) -> Result<Reply, String> {
        self.post(project, &format!("refs/{name}:cas"), &body).await
    }

    async fn audit(
        &self,
        project: &str,
        action: &str,
    ) -> Result<Vec<(String, Option<String>, Option<String>)>, String> {
        let conn = self.db.admin().await?;
        let rows = conn
            .query(
                "select target, before, after from audit where project = $1 and action = $2 order by seq",
                &[&project, &action],
            )
            .await
            .map_err(|error| error.to_string())?;
        Ok(rows
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect())
    }
}

type Obj = (String, Vec<u8>);

fn frame(kind: ObjectKind, body: &Value) -> Obj {
    let payload = canonical_json(body);
    (object_name(kind, &payload), envelope_bytes(kind, &payload))
}

fn blob(text: &str) -> Obj {
    (
        object_name(ObjectKind::Blob, text.as_bytes()),
        envelope_bytes(ObjectKind::Blob, text.as_bytes()),
    )
}

fn block_index(tag: &str) -> Obj {
    let content = napl_sync_api::envelope::sha256_hex(tag.as_bytes());
    frame(
        ObjectKind::BlockIndex,
        &json!({"segVersion": 1, "subSpans": [], "atoms": [{"atomIndex": 0, "contentHash": content,
            "byteStart": 0, "byteEnd": 0, "lineStart": 1, "lineEnd": 1}]}),
    )
}

struct Fixture {
    objects: Vec<Obj>,
    module_state: String,
    event: String,
}

fn fixture(tag: &str) -> Fixture {
    let prompt = blob(&format!("prompt {tag}"));
    let index = block_index(tag);
    let state = frame(
        ObjectKind::ModuleState,
        &json!({"promptBlob": prompt.0, "blockIndex": index.0, "targets": {}}),
    );
    let event = frame(
        ObjectKind::Event,
        &json!({
            "parents": [], "module": "m", "ordinal": 1, "timestamp": "t", "engine": "e",
            "payload": {"kind": "move", "fields": {"context": tag}}
        }),
    );
    let (module_state, event_name) = (state.0.clone(), event.0.clone());
    Fixture {
        objects: vec![prompt, index, state, event],
        module_state,
        event: event_name,
    }
}

fn snapshot(fixture: &Fixture, label: &str, parents: &[&str], seq: u64) -> Obj {
    let root = json!({label: {"moduleState": fixture.module_state, "eventHead": fixture.event}});
    frame(
        ObjectKind::Snapshot,
        &json!({"parents": parents, "seq": seq, "root": root}),
    )
}

fn decision(subject: &str, outcome: &str) -> Obj {
    frame(
        ObjectKind::Decision,
        &json!({
            "v": 1, "subject": {"kind": "proposal", "id": subject}, "outcome": outcome,
            "principal": {"local": "dev"}, "surface": "auto-policy", "at": "2026-12-19T00:00:00Z"
        }),
    )
}

fn proposal(base: &str, label: &str) -> Obj {
    frame(
        ObjectKind::Proposal,
        &json!({"v": 1, "base": base, "module": "m", "ops": [], "attribution": [], "disposition": "rig", "promptRefs": [], "rationale": label}),
    )
}

async fn upload(server: &Server, project: &str, objects: &[Obj]) -> Check {
    for (name, bytes) in objects {
        let reply = server.put(project, name, bytes).await?;
        expect(
            reply.status == 201 || reply.status == 200,
            format!("PUT {name} answered {}", reply.status),
        )?;
    }
    Ok(())
}

fn expect(condition: bool, message: impl Into<String>) -> Check {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

fn expect_error(reply: &Reply, status: u16, outcome: &str) -> Check {
    let body = reply.json();
    expect(
        reply.status == status
            && body["outcome"] == outcome
            && body["v"] == 1
            && body["contractVersion"] == CONTRACT_VERSION,
        format!(
            "expected {status} {outcome}, got {} {}",
            reply.status,
            String::from_utf8_lossy(&reply.bytes)
        ),
    )
}

async fn scenario_objects(server: &Server) -> Check {
    let project = "it-objects";
    let (name, bytes) = blob("hello");
    let missing = server
        .post(project, "objects:missing", &json!({"names": [name]}))
        .await?;
    expect(
        missing.json()["missing"] == json!([name]),
        "a never-stored name is missing",
    )?;
    let created = server.put(project, &name, &bytes).await?;
    expect(
        created.status == 201 && created.json()["stored"] == "created",
        "first PUT creates",
    )?;
    let again = server.put(project, &name, &bytes).await?;
    expect(
        again.status == 200 && again.json()["stored"] == "exists",
        "second PUT is idempotent",
    )?;
    let pulled = server.get(project, &format!("objects/{name}")).await?;
    expect(
        pulled.status == 200 && pulled.bytes == bytes,
        "GET returns the envelope bytes",
    )?;
    let gone = server
        .get(project, &format!("objects/{}", "0".repeat(64)))
        .await?;
    expect_error(&gone, 404, "object-absent")?;
    let wrong = server.put(project, &"1".repeat(64), &bytes).await?;
    expect_error(&wrong, 422, "envelope-invalid")?;
    for token in ["line-map", "claim-lines", "receipt", "verdict-detail"] {
        let refused = format!("napl-store {token} v1 3\nabc").into_bytes();
        let reply = server
            .put(project, &envelope_name(&refused), &refused)
            .await?;
        expect_error(&reply, 422, "kind-not-syncable")?;
        expect(reply.json()["kind"] == token, "the refused kind is named")?;
    }
    let after = server
        .post(project, "objects:missing", &json!({"names": [name]}))
        .await?;
    expect(
        after.json()["missing"] == json!([]),
        "a stored name is not missing",
    )?;
    let huge = vec![b'x'; 16 * 1024 * 1024 + 1];
    let limit = server.put(project, &envelope_name(&huge), &huge).await?;
    expect_error(&limit, 413, "resource-limit")?;
    let ids = server
        .send(
            "GET",
            &format!("/v1/p/{project}/refs"),
            None,
            &[("x-request-id", "rig-c1-7")],
        )
        .await?;
    expect(
        ids.request_id.as_deref() == Some("rig-c1-7"),
        "x-request-id is echoed",
    )?;
    let minted = server.get(project, "refs").await?;
    expect(
        minted
            .request_id
            .as_deref()
            .is_some_and(|id| id.starts_with("srv-") && id.len() == 30),
        "a request id is minted",
    )?;
    let bad = server
        .send(
            "GET",
            &format!("/v1/p/{project}/refs"),
            None,
            &[("x-request-id", "rig-probe/a b")],
        )
        .await?;
    expect(
        bad.status == 200
            && bad
                .request_id
                .as_deref()
                .is_some_and(|id| id.starts_with("srv-")),
        "an id outside the charset is replaced by a minted one",
    )
}

fn envelope_name(bytes: &[u8]) -> String {
    napl_sync_api::envelope::sha256_hex(bytes)
}

async fn scenario_snapshot_parents(server: &Server) -> Check {
    let project = "it-parents";
    let fx = fixture("parents");
    upload(server, project, &fx.objects).await?;
    let root = snapshot(&fx, "root", &[], 1);
    let reply = server.put(project, &root.0, &root.1).await?;
    expect(
        reply.status == 201,
        "a 0-parent snapshot is accepted (I-11 0..2)",
    )?;
    let a = snapshot(&fx, "a", &[&root.0], 2);
    let b = snapshot(&fx, "b", &[&root.0], 2);
    let c = snapshot(&fx, "c", &[&root.0], 2);
    let three = snapshot(&fx, "three", &[&a.0, &b.0, &c.0], 3);
    let refused = server.put(project, &three.0, &three.1).await?;
    expect_error(&refused, 422, "envelope-invalid")?;
    let two = snapshot(&fx, "two", &[&a.0, &b.0], 3);
    let accepted = server.put(project, &two.0, &two.1).await?;
    expect(accepted.status == 201, "a 2-parent snapshot is accepted")
}

async fn scenario_refs_and_cas(server: &Server) -> Check {
    let project = "it-cas";
    let fx = fixture("cas");
    let s1 = snapshot(&fx, "s1", &[], 1);
    let s2 = snapshot(&fx, "s2", &[&s1.0], 2);
    let s3 = snapshot(&fx, "s3", &[&s2.0], 3);
    let fork = snapshot(&fx, "fork", &[&s1.0], 2);
    let unsent = snapshot(&fx, "unsent", &[&s3.0], 4);
    upload(server, project, &fx.objects).await?;
    upload(
        server,
        project,
        &[s1.clone(), s2.clone(), s3.clone(), fork.clone()],
    )
    .await?;
    let before = server.get(project, "refs/branches/main").await?.json();
    expect(
        before["value"].is_null() && before["version"] == 0 && before["v"] == 1,
        "a never-set ref reads null at version 0",
    )?;
    let created = server
        .cas(
            project,
            "branches/main",
            json!({"expected": null, "next": s1.0, "closure": [s1.0]}),
        )
        .await?;
    expect(
        created.status == 200 && created.json()["version"] == 1,
        "create is a fast-forward",
    )?;
    let stale = server
        .cas(
            project,
            "branches/main",
            json!({"v": 1, "expected": null, "next": s2.0, "closure": [s2.0]}),
        )
        .await?;
    expect_error(&stale, 409, "cas-conflict")?;
    expect(
        stale.json()["reason"] == "stale-expected" && stale.json()["current"] == s1.0,
        "stale names the hosted head",
    )?;
    let skip = server
        .cas(
            project,
            "branches/main",
            json!({"expected": s1.0, "next": s3.0, "closure": [s3.0]}),
        )
        .await?;
    expect(
        skip.status == 200 && skip.json()["version"] == 2,
        "a fast-forward may skip an intermediate snapshot",
    )?;
    let diverged = server
        .cas(
            project,
            "branches/main",
            json!({"expected": s3.0, "next": fork.0, "closure": [fork.0]}),
        )
        .await?;
    expect_error(&diverged, 409, "cas-conflict")?;
    expect(
        diverged.json()["reason"] == "non-fast-forward" && diverged.json()["current"] == s3.0,
        "non-fast-forward names the hosted head",
    )?;
    let same = server
        .cas(
            project,
            "branches/main",
            json!({"expected": s3.0, "next": s3.0, "closure": []}),
        )
        .await?;
    expect_error(&same, 409, "cas-conflict")?;
    let absent = server
        .cas(
            project,
            "branches/main",
            json!({"expected": s3.0, "next": unsent.0, "closure": [unsent.0]}),
        )
        .await?;
    expect_error(&absent, 422, "closure-missing")?;
    expect(
        absent.json()["missing"] == json!([unsent.0]),
        "the missing object is named",
    )?;
    let refs = server.get(project, "refs").await?.json();
    expect(
        refs["refs"] == json!([{"ref": "branches/main", "value": s3.0, "version": 2}])
            && refs["version"] == 2,
        "RefList shows the head",
    )?;
    let events = server.get(project, "events?after=0&wait=0").await?.json();
    expect(
        events["events"].as_array().map(Vec::len) == Some(2)
            && events["last"] == 2
            && events["more"] == false,
        "two events, no more",
    )?;
    let page = server
        .get(project, "events?after=0&wait=0&limit=1")
        .await?
        .json();
    expect(
        page["more"] == true && page["last"] == 1,
        "paging reports more",
    )?;
    let moves = server.audit(project, "ref.cas").await?;
    expect(
        moves.len() == 2
            && moves[1]
                == (
                    "branches/main".to_string(),
                    Some(s1.0.clone()),
                    Some(s3.0.clone()),
                ),
        "audit rows equal the two ref moves",
    )?;
    let reset = server
        .cas(
            project,
            "branches/main",
            json!({"expected": s3.0, "next": fork.0, "closure": [fork.0], "reset": true}),
        )
        .await?;
    expect(
        reset.status == 200 && reset.json()["version"] == 3,
        "an audited reset moves to a non-descendant",
    )?;
    let resets = server.audit(project, "ref.reset").await?;
    expect(resets.len() == 1, "the reset has one ref.reset audit row")?;
    let tail = server.get(project, "events?after=2&wait=0").await?.json();
    expect(
        tail["events"][0]["reset"] == true && tail["events"][0]["ref"] == "branches/main",
        "the event carries reset: true",
    )?;
    let delete = server
        .cas(
            project,
            "branches/main",
            json!({"expected": fork.0, "next": null, "closure": [], "reset": true}),
        )
        .await?;
    expect(
        delete.status == 200 && delete.json()["value"].is_null(),
        "reset may delete a branch",
    )?;
    let gone = server.get(project, "refs").await?.json();
    expect(
        gone["refs"] == json!([]) && gone["version"] == 4,
        "a deleted ref leaves RefList",
    )?;
    let all = server.audit(project, "ref.cas").await?.len()
        + server.audit(project, "ref.reset").await?.len();
    expect(
        all as i64 == gone["version"].as_i64().unwrap_or(-1),
        "audit rows equal ref moves (4)",
    )
}

async fn scenario_proposals(server: &Server) -> Check {
    let project = "it-proposals";
    let fx = fixture("proposals");
    let s1 = snapshot(&fx, "s1", &[], 1);
    upload(server, project, &fx.objects).await?;
    upload(server, project, std::slice::from_ref(&s1)).await?;
    let draft = proposal(&s1.0, "draft");
    let refused = server.put(project, &draft.0, &draft.1).await?;
    expect_error(&refused, 422, "draft-not-syncable")?;
    expect(
        refused.json()["names"] == json!([draft.0]),
        "the draft is named",
    )?;
    let missing = server
        .post(project, "objects:missing", &json!({"names": [draft.0]}))
        .await?;
    expect(
        missing.json()["missing"] == json!([draft.0]),
        "nothing of the draft was stored",
    )?;
    expect(
        server.audit(project, "ingress.refused").await?.len() == 1,
        "the refusal is counted once as ingress.refused",
    )?;
    let rejected = decision(&draft.0, "rejected");
    expect(
        server.put(project, &rejected.0, &rejected.1).await?.status == 201,
        "a decision on a draft that never lands syncs alone",
    )?;
    let still = server.put(project, &draft.0, &draft.1).await?;
    expect_error(&still, 422, "draft-not-syncable")?;
    let landed = proposal(&s1.0, "landed");
    let approved = decision(&landed.0, "approved");
    expect(
        server.put(project, &approved.0, &approved.1).await?.status == 201,
        "the approving decision uploads first",
    )?;
    expect(
        server.put(project, &landed.0, &landed.1).await?.status == 201,
        "the approved proposal uploads",
    )?;
    let without = server
        .cas(
            project,
            "proposals/pr-1",
            json!({"expected": null, "next": landed.0, "closure": [landed.0]}),
        )
        .await?;
    expect_error(&without, 422, "draft-not-syncable")?;
    let moved = server
        .cas(project, "proposals/pr-1", json!({"expected": null, "next": landed.0, "closure": [landed.0], "decisions": [approved.0]}))
        .await?;
    expect(
        moved.status == 200 && moved.json()["version"] == 1,
        "a proposals/* CAS naming its approval succeeds",
    )?;
    let wrong = server
        .cas(
            project,
            "branches/main",
            json!({"expected": null, "next": landed.0, "closure": [landed.0]}),
        )
        .await?;
    expect_error(&wrong, 422, "kind-mismatch")?;
    let snapshot_on_proposal = server
        .cas(
            project,
            "proposals/pr-2",
            json!({"expected": null, "next": s1.0, "closure": [s1.0], "decisions": [approved.0]}),
        )
        .await?;
    expect_error(&snapshot_on_proposal, 422, "kind-mismatch")?;
    let not_decision = server
        .cas(
            project,
            "proposals/pr-3",
            json!({"expected": null, "next": landed.0, "closure": [], "decisions": [s1.0]}),
        )
        .await?;
    expect_error(&not_decision, 422, "decision-invalid")?;
    let stale = server.cas(project, "proposals/pr-1", json!({"expected": null, "next": landed.0, "closure": [landed.0], "decisions": [approved.0]})).await?;
    expect_error(&stale, 409, "cas-conflict")?;
    expect(
        stale.json()["reason"] == "stale-expected",
        "a proposals/* CAS has no fast-forward rule, only the stale check",
    )?;
    let bad_decision =
        json!({"v": 1, "subject": {"kind": "proposal", "id": landed.0}, "outcome": "approved"});
    let (bad_name, bad_bytes) = frame(ObjectKind::Decision, &bad_decision);
    expect_error(
        &server.put(project, &bad_name, &bad_bytes).await?,
        422,
        "decision-invalid",
    )
}

async fn scenario_promised(server: &Server) -> Check {
    let project = "it-promised";
    let fx = fixture("promised");
    let code = blob("fn main() {}");
    let tree = frame(
        ObjectKind::Tree,
        &json!({"entries": [{"name": "main.rs", "kind": "file", "hash": code.0, "mode": 33188}]}),
    );
    let prompt = blob("prompt promised");
    let index = block_index("promised");
    let state = frame(
        ObjectKind::ModuleState,
        &json!({"promptBlob": prompt.0, "blockIndex": index.0, "targets": {"rust": {"generatedTree": tree.0}}}),
    );
    let root = json!({"m": {"moduleState": state.0, "eventHead": fx.event}});
    let snap = frame(
        ObjectKind::Snapshot,
        &json!({"parents": [], "seq": 1, "root": root}),
    );
    upload(server, project, &fx.objects).await?;
    upload(
        server,
        project,
        &[tree.clone(), state.clone(), snap.clone()],
    )
    .await?;
    let invalid = server
        .cas(
            project,
            "branches/a",
            json!({"expected": null, "next": snap.0, "closure": [snap.0], "promised": [fx.event]}),
        )
        .await?;
    expect_error(&invalid, 422, "promised-invalid")?;
    let itself = server
        .cas(
            project,
            "branches/a",
            json!({"expected": null, "next": snap.0, "closure": [], "promised": [snap.0]}),
        )
        .await?;
    expect_error(&itself, 422, "promised-invalid")?;
    let ok = server
        .cas(
            project,
            "branches/a",
            json!({"expected": null, "next": snap.0, "closure": [snap.0], "promised": [code.0]}),
        )
        .await?;
    expect(
        ok.status == 200,
        "a code blob behind a tree entry is promisable and never required",
    )?;
    let refused = server.put(project, &code.0, &code.1).await?;
    expect_error(&refused, 422, "code-not-syncable")?;
    let other = blob("bytes that no tree names");
    expect(
        server.put(project, &other.0, &other.1).await?.status == 201,
        "a client that ignores the contract stores what it promises",
    )?;
    let uploaded = server
        .cas(
            project,
            "branches/b",
            json!({"expected": null, "next": snap.0, "closure": [snap.0], "promised": [other.0]}),
        )
        .await?;
    expect_error(&uploaded, 422, "promised-uploaded")?;
    expect(
        server.audit(project, "ingress.refused").await?.len() == 2,
        "the code upload and promised-uploaded are counted for SC-11 (i)",
    )
}

async fn scenario_grammar(server: &Server) -> Check {
    let project = "it-grammar";
    let body = json!({"expected": null, "next": null, "closure": []});
    expect_error(
        &server.get(project, "refs/heads/main").await?,
        400,
        "ref-name-invalid",
    )?;
    expect_error(
        &server.cas(project, "conflicts/c1", body.clone()).await?,
        403,
        "ref-server-owned",
    )?;
    let reset_on_proposal = json!({"expected": null, "next": null, "closure": [], "reset": true});
    expect_error(
        &server
            .cas(project, "proposals/p", reset_on_proposal)
            .await?,
        422,
        "reset-not-allowed",
    )?;
    expect_error(
        &server
            .cas(
                project,
                "branches/m",
                json!({"expected": null, "next": null, "closure": [], "merge": true}),
            )
            .await?,
        400,
        "usage",
    )?;
    expect_error(
        &server
            .cas(
                project,
                "branches/m",
                json!({"v": 2, "expected": null, "next": null, "closure": []}),
            )
            .await?,
        400,
        "unsupported-version",
    )?;
    expect_error(
        &server
            .cas(
                project,
                "branches/m",
                json!({"expected": "1111", "next": null, "closure": []}),
            )
            .await?,
        400,
        "usage",
    )?;
    let unknown = json!({"expected": null, "next": null, "closure": [], "merge": true});
    expect_error(
        &server.cas(project, "heads/main", unknown).await?,
        400,
        "usage",
    )?;
    let versioned = json!({"v": 2, "expected": null, "next": null, "closure": []});
    expect_error(
        &server.cas(project, "heads/main", versioned).await?,
        400,
        "unsupported-version",
    )?;
    expect_error(
        &server
            .cas(project, "conflicts/c1", json!({"closure": []}))
            .await?,
        400,
        "usage",
    )?;
    let moving = json!({"expected": null, "next": "a".repeat(64), "closure": []});
    expect_error(
        &server.cas(project, "heads/main", moving).await?,
        400,
        "ref-name-invalid",
    )?;
    expect_error(&server.get(project, "events?wait=31").await?, 400, "usage")?;
    let names: Vec<String> = (0..10_001).map(|i| format!("{i:064x}")).collect();
    expect_error(
        &server
            .post(project, "objects:missing", &json!({"names": names}))
            .await?,
        400,
        "usage",
    )?;
    expect_error(&server.get(project, "nonsense").await?, 400, "usage")
}

async fn scenario_concurrency(server: &Server) -> Check {
    let project = "it-race";
    let fx = fixture("race");
    let root = snapshot(&fx, "root", &[], 1);
    upload(server, project, &fx.objects).await?;
    upload(server, project, std::slice::from_ref(&root)).await?;
    let first = server
        .cas(
            project,
            "branches/main",
            json!({"expected": null, "next": root.0, "closure": [root.0]}),
        )
        .await?;
    expect(first.status == 200, "the race starts from a head")?;
    let children: Vec<Obj> = (0..16)
        .map(|i| snapshot(&fx, &format!("child-{i}"), &[&root.0], 2))
        .collect();
    upload(server, project, &children).await?;
    let mut racers = tokio::task::JoinSet::new();
    for (name, _) in &children {
        let server = server.clone();
        let body = json!({"expected": root.0, "next": name, "closure": [name]});
        racers.spawn(async move { server.cas(project, "branches/main", body).await });
    }
    let mut winners = 0;
    while let Some(joined) = racers.join_next().await {
        let reply = joined.map_err(|error| error.to_string())??;
        match reply.status {
            200 => winners += 1,
            409 => expect(
                reply.json()["reason"] == "non-fast-forward"
                    || reply.json()["reason"] == "stale-expected",
                "a loser is a 409",
            )?,
            other => return Err(format!("unexpected status {other}")),
        }
    }
    expect(
        winners == 1,
        format!("exactly one of 16 racing CAS wins, got {winners}"),
    )?;
    let events = server.get(project, "events?after=0&wait=0").await?.json();
    let versions: Vec<i64> = events["events"]
        .as_array()
        .map(|items| items.iter().filter_map(|e| e["version"].as_i64()).collect())
        .unwrap_or_default();
    expect(
        versions == vec![1, 2],
        format!("versions are gap-free, got {versions:?}"),
    )?;
    expect(
        server.audit(project, "ref.cas").await?.len() == 2,
        "no audit row for a 409",
    )
}

async fn scenario_events_wait(server: &Server) -> Check {
    let project = "it-wait";
    let fx = fixture("wait");
    let root = snapshot(&fx, "root", &[], 1);
    upload(server, project, &fx.objects).await?;
    upload(server, project, std::slice::from_ref(&root)).await?;
    let quick = Instant::now();
    let empty = server.get(project, "events?after=0&wait=0").await?.json();
    expect(
        empty["events"] == json!([])
            && empty["last"] == 0
            && empty["more"] == false
            && quick.elapsed() < Duration::from_secs(2),
        "wait=0 never blocks",
    )?;
    let started = Instant::now();
    let held = server.get(project, "events?after=0&wait=1").await?.json();
    expect(
        held["events"] == json!([]) && started.elapsed() >= Duration::from_millis(900),
        "wait holds an empty feed",
    )?;
    let writer = async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        server
            .cas(
                project,
                "branches/main",
                json!({"expected": null, "next": root.0, "closure": [root.0]}),
            )
            .await
    };
    let (long, wrote) = tokio::join!(server.get(project, "events?after=0&wait=10"), writer);
    expect(wrote?.status == 200, "the writer moved the ref")?;
    let long = long?.json();
    expect(
        long["events"].as_array().map(Vec::len) == Some(1) && long["last"] == 1,
        "a waiting feed answers when an event arrives",
    )
}

async fn scenario_audit_is_insert_only(server: &Server) -> Check {
    let service = server.db.conn().await.map_err(|error| error.detail)?;
    let admin = server.db.admin().await?;
    for client in [&*service, &admin] {
        expect(
            client
                .execute("update audit set actor = 'x'", &[])
                .await
                .is_err(),
            "UPDATE of the audit log is refused",
        )?;
        expect(
            client.execute("delete from audit", &[]).await.is_err(),
            "DELETE from the audit log is refused",
        )?;
        expect(
            client.batch_execute("truncate audit").await.is_err(),
            "TRUNCATE of the audit log is refused",
        )?;
    }
    Ok(())
}

async fn scenario_tenants(infra: &Infra) -> Check {
    let server = start(infra, AuthMode::Token).await?;
    let token_a = maintenance::provision(&server.db, "org-1", "t-a", None)
        .await
        .map_err(|e| e.detail)?;
    maintenance::provision(&server.db, "org-2", "t-b", None)
        .await
        .map_err(|e| e.detail)?;
    let bearer = |token: &str| format!("Bearer {token}");
    let own = server
        .send(
            "GET",
            "/v1/p/t-a/refs",
            None,
            &[("authorization", &bearer(&token_a))],
        )
        .await?;
    expect(own.status == 200, "a token reads its own project")?;
    expect_error(&server.get("t-a", "refs").await?, 401, "unauthenticated")?;
    let forged = server
        .send(
            "GET",
            "/v1/p/t-a/refs",
            None,
            &[("authorization", "Bearer nope")],
        )
        .await?;
    expect_error(&forged, 401, "unauthenticated")?;
    let mut successes = 0;
    for attempt in 0..50 {
        let (path, method) = if attempt % 2 == 0 {
            ("/v1/p/t-b/refs".to_string(), "GET")
        } else {
            (format!("/v1/p/t-b/objects/{}", "a".repeat(64)), "GET")
        };
        let reply = server
            .send(method, &path, None, &[("authorization", &bearer(&token_a))])
            .await?;
        if reply.status != 404 || reply.json()["outcome"] != "project-absent" {
            successes += 1;
        }
    }
    expect(
        successes == 0,
        format!("{successes} of 50 cross-tenant attempts were not 404 project-absent"),
    )?;
    let (name, bytes) = blob("tenant");
    let put = server
        .send(
            "PUT",
            &format!("/v1/p/t-a/objects/{name}"),
            Some(bytes),
            &[("authorization", &bearer(&token_a))],
        )
        .await?;
    expect(put.status == 201, "a token writes its own project")?;
    let rows = server.audit("t-a", "ingress.refused").await?;
    expect(
        rows.is_empty(),
        "no ingress refusal was recorded for a conforming client",
    )
}

async fn run_all(infra: &Infra) -> Vec<String> {
    let mut failures = Vec::new();
    let open = match start(infra, AuthMode::Open).await {
        Ok(server) => server,
        Err(error) => return vec![format!("start: {error}")],
    };
    let results = [
        ("objects", scenario_objects(&open).await),
        ("snapshot-parents", scenario_snapshot_parents(&open).await),
        ("refs-and-cas", scenario_refs_and_cas(&open).await),
        ("proposals", scenario_proposals(&open).await),
        ("promised", scenario_promised(&open).await),
        ("grammar", scenario_grammar(&open).await),
        ("concurrency", scenario_concurrency(&open).await),
        ("events-wait", scenario_events_wait(&open).await),
        (
            "audit-insert-only",
            scenario_audit_is_insert_only(&open).await,
        ),
        ("tenants", scenario_tenants(infra).await),
    ];
    for (name, result) in results {
        match result {
            Ok(()) => eprintln!("scenario {name}: ok"),
            Err(error) => {
                eprintln!("scenario {name}: FAILED {error}");
                failures.push(format!("{name}: {error}"));
            }
        }
    }
    failures
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime")
}

async fn admin(infra: &Infra) -> Result<tokio_postgres::Client, String> {
    let (client, connection) = tokio_postgres::connect(&infra.admin_url(), NoTls)
        .await
        .map_err(|error| error.to_string())?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(client)
}

async fn scenario_audit_failure(infra: &Infra) -> Check {
    let server = start(infra, AuthMode::Open).await?;
    let admin = admin(infra).await?;
    let project = "it-audit-failure";
    let fx = fixture("audit-failure");
    let s1 = snapshot(&fx, "s1", &[], 1);
    upload(&server, project, &fx.objects).await?;
    upload(&server, project, std::slice::from_ref(&s1)).await?;
    let landed = server
        .cas(
            project,
            "branches/main",
            json!({"expected": null, "next": s1.0, "closure": [s1.0]}),
        )
        .await?;
    expect(
        landed.status == 200 && landed.json()["version"] == 1,
        "a first move lands",
    )?;
    admin
        .batch_execute(FAILING_AUDIT_TRIGGER)
        .await
        .map_err(|error| error.to_string())?;
    let body = json!({"expected": null, "next": s1.0, "closure": [s1.0]});
    let refused = server.cas(project, AUDIT_FAILURE_REF, body.clone()).await?;
    expect_error(&refused, 503, "unavailable")?;
    let state = server
        .get(project, &format!("refs/{AUDIT_FAILURE_REF}"))
        .await?
        .json();
    expect(
        state["value"].is_null() && state["version"] == 0,
        "the ref did not move when its audit row failed",
    )?;
    let events = server.get(project, "events?after=0&wait=0").await?.json();
    expect(
        events["events"].as_array().map(Vec::len) == Some(1) && events["last"] == 1,
        "no event was written for the failed move",
    )?;
    let refs = server.get(project, "refs").await?.json();
    expect(
        refs["version"] == 1 && refs["refs"].as_array().map(Vec::len) == Some(1),
        "the project counter and the ref list are unchanged",
    )?;
    expect(
        server.audit(project, "ref.cas").await?.len() == 1,
        "no audit row was written for the failed move",
    )?;
    admin
        .batch_execute(DROP_FAILING_AUDIT_TRIGGER)
        .await
        .map_err(|error| error.to_string())?;
    let again = server.cas(project, AUDIT_FAILURE_REF, body).await?;
    expect(
        again.status == 200 && again.json()["version"] == 2,
        "the same move lands once the audit insert works, at the next version",
    )?;
    expect(
        server.audit(project, "ref.cas").await?.len() == 2,
        "the landed move has its one audit row",
    )
}

async fn warm_pool(server: &Server, project: &str) -> Check {
    let mut reads = tokio::task::JoinSet::new();
    for _ in 0..WARM_REQUESTS {
        let server = server.clone();
        let project = project.to_string();
        reads.spawn(async move { server.get(&project, "refs").await });
    }
    while let Some(joined) = reads.join_next().await {
        let reply = joined.map_err(|error| error.to_string())??;
        expect(
            reply.status == 200,
            format!("a warming read answered {}", reply.status),
        )?;
    }
    Ok(())
}

async fn kill_backends(admin: &tokio_postgres::Client) -> Check {
    let others = "from pg_stat_activity where datname = $1 and pid <> pg_backend_pid() and backend_type = 'client backend'";
    admin
        .query(
            &format!("select pg_terminate_backend(pid) {others}"),
            &[&PG_DB],
        )
        .await
        .map_err(|error| error.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left: i64 = admin
            .query_one(&format!("select count(*) {others}"), &[&PG_DB])
            .await
            .map_err(|error| error.to_string())?
            .get(0);
        if left == 0 {
            return Ok(());
        }
        expect(
            Instant::now() < deadline,
            format!("{left} backends outlived pg_terminate_backend"),
        )?;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn scenario_backends_killed(infra: &Infra) -> Check {
    let server = start(infra, AuthMode::Open).await?;
    let admin = admin(infra).await?;
    let project = "it-killed";
    let mut failures = 0;
    for round in 0..KILL_ROUNDS {
        warm_pool(&server, project).await?;
        kill_backends(&admin).await?;
        let mut failed = 0;
        loop {
            let reply = server.get(project, "refs").await?;
            if reply.status == 200 {
                break;
            }
            expect_error(&reply, 503, "unavailable")?;
            failed += 1;
            expect(failed <= 1, format!("round {round}: {failed} requests failed in a row after the backends were killed"))?;
        }
        failures += failed;
    }
    eprintln!("backends-killed: {failures} failed first requests in {KILL_ROUNDS} rounds");
    Ok(())
}

struct Proxy {
    address: String,
    generation: Arc<AtomicUsize>,
}

fn pump(mut from: TcpStream, mut to: TcpStream, born: usize, generation: Arc<AtomicUsize>) {
    let mut buffer = [0u8; 16 * 1024];
    while let Ok(read) = from.read(&mut buffer) {
        if read == 0 {
            break;
        }
        if born == generation.load(Ordering::SeqCst) && to.write_all(&buffer[..read]).is_err() {
            break;
        }
    }
}

fn start_proxy(target: &str) -> Result<Proxy, String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|error| error.to_string())?;
    let address = listener
        .local_addr()
        .map_err(|error| error.to_string())?
        .to_string();
    let generation = Arc::new(AtomicUsize::new(0));
    let (target, seen) = (target.to_string(), generation.clone());
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let Ok(server) = TcpStream::connect(&target) else {
                continue;
            };
            let born = seen.load(Ordering::SeqCst);
            let (Ok(client_read), Ok(server_read)) = (client.try_clone(), server.try_clone())
            else {
                continue;
            };
            let (up, down) = (seen.clone(), seen.clone());
            std::thread::spawn(move || pump(client_read, server, born, up));
            std::thread::spawn(move || pump(server_read, client, born, down));
        }
    });
    Ok(Proxy {
        address,
        generation,
    })
}

async fn scenario_connection_stops_answering(infra: &Infra) -> Check {
    let proxy = start_proxy(&infra.pg)?;
    let url = infra.service_url_at(&proxy.address);
    let server = start_at(infra, &url, AuthMode::Open).await?;
    let project = "it-silent";
    warm_pool(&server, project).await?;
    proxy.generation.fetch_add(1, Ordering::SeqCst);
    let started = Instant::now();
    let reply = server.get(project, "refs").await?;
    let waited = started.elapsed();
    expect(
        reply.status == 200,
        format!(
            "the first request after the pooled connections went silent answered {}",
            reply.status
        ),
    )?;
    expect(
        waited < FIRST_REQUEST_AFTER_FAULT,
        format!("the first request waited {waited:?} on a silent connection"),
    )
}

async fn scenario_lock_wait(infra: &Infra) -> Check {
    let server = start(infra, AuthMode::Open).await?;
    let admin = admin(infra).await?;
    let project = "it-lock";
    let fx = fixture("lock");
    let s1 = snapshot(&fx, "s1", &[], 1);
    upload(&server, project, &fx.objects).await?;
    upload(&server, project, std::slice::from_ref(&s1)).await?;
    let configured: String = server
        .db
        .conn()
        .await
        .map_err(|error| error.detail)?
        .query_one("show statement_timeout", &[])
        .await
        .map_err(|error| error.to_string())?
        .get(0);
    expect(
        configured == format!("{}ms", STATEMENT_TIMEOUT.as_millis()),
        format!("a pooled connection reports statement_timeout {configured}"),
    )?;
    admin
        .batch_execute("begin")
        .await
        .map_err(|error| error.to_string())?;
    admin
        .query(
            "select 1 from projects where id = $1 for update",
            &[&project],
        )
        .await
        .map_err(|error| error.to_string())?;
    let body = json!({"expected": null, "next": s1.0, "closure": [s1.0]});
    let started = Instant::now();
    let blocked = server.cas(project, "branches/main", body.clone()).await?;
    let waited = started.elapsed();
    expect_error(&blocked, 503, "unavailable")?;
    expect(
        waited >= STATEMENT_TIMEOUT,
        format!("the blocked CAS answered after {waited:?}, before the statement timeout"),
    )?;
    expect(
        waited < STATEMENT_TIMEOUT + LOCK_HELD_SLACK,
        format!("the blocked CAS waited {waited:?}"),
    )?;
    admin
        .batch_execute("rollback")
        .await
        .map_err(|error| error.to_string())?;
    let state = server.get(project, "refs/branches/main").await?.json();
    expect(
        state["value"].is_null() && state["version"] == 0,
        "the timed-out CAS moved nothing",
    )?;
    let freed = server.cas(project, "branches/main", body).await?;
    expect(
        freed.status == 200 && freed.json()["version"] == 1,
        "the same CAS lands once the lock is released",
    )
}

#[test]
fn the_i09_contract_holds_against_postgres_and_minio() {
    let infra = Infra::up().expect("docker compose up --wait");
    let failures = runtime().block_on(run_all(&infra));
    assert!(failures.is_empty(), "failed scenarios: {failures:#?}");
}

#[test]
fn a_failing_audit_insert_leaves_the_ref_and_the_event_unchanged() {
    let infra = Infra::up().expect("docker compose up --wait");
    let outcome = runtime().block_on(scenario_audit_failure(&infra));
    assert_eq!(outcome, Ok(()));
}

#[test]
fn the_first_request_after_the_database_kills_every_connection_fails_at_most_once() {
    let infra = Infra::up().expect("docker compose up --wait");
    let outcome = runtime().block_on(scenario_backends_killed(&infra));
    assert_eq!(outcome, Ok(()));
}

#[test]
fn a_pooled_connection_that_stopped_answering_is_not_reused() {
    let infra = Infra::up().expect("docker compose up --wait");
    let outcome = runtime().block_on(scenario_connection_stops_answering(&infra));
    assert_eq!(outcome, Ok(()));
}

#[test]
fn a_cas_blocked_on_the_project_row_lock_answers_503_within_the_statement_timeout() {
    let infra = Infra::up().expect("docker compose up --wait");
    let outcome = runtime().block_on(scenario_lock_wait(&infra));
    assert_eq!(outcome, Ok(()));
}
