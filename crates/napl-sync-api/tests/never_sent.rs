#![cfg(feature = "it")]

mod common;

use common::machine::Machine;
use common::service::*;
use napl::objects::{
    event_json, module_state_json, snapshot_json, transition_json, AttributionState, Footprint,
    Lineage, ModuleState, Transition,
};
use napl_store::store_hash::{envelope_bytes, ObjectKind};
use napl_sync_api::s3::ObjectStore;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::TcpStream;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

const PLANTED: &str = "a raw prompt that must not travel";
const EMPTY: &str = "";

struct Hosted {
    service: Service,
    alice: String,
    bob: String,
    carol: String,
}

static SHARED: Mutex<Weak<Hosted>> = Mutex::new(Weak::new());

fn hosted() -> Arc<Hosted> {
    let mut slot = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
    slot.upgrade().unwrap_or_else(|| {
        let service = Service::start();
        let (alice, bob, carol) = (
            service.token(ALICE),
            service.token(BOB),
            service.token(CAROL),
        );
        let started = Arc::new(Hosted {
            service,
            alice,
            bob,
            carol,
        });
        *slot = Arc::downgrade(&started);
        started
    })
}

struct Project<'a> {
    hosted: &'a Hosted,
    name: &'static str,
}

impl<'a> Project<'a> {
    fn new(hosted: &'a Hosted, name: &'static str) -> Project<'a> {
        let service = &hosted.service;
        service.provision(&format!("org-{name}"), name, ALICE);
        for (principal, role) in [(BOB, "contributor"), (CAROL, "reviewer")] {
            service
                .put_json(
                    &format!("/v1/p/{name}/members/{principal}"),
                    &hosted.alice,
                    json!({"role": role}),
                )
                .expect(200);
        }
        Project { hosted, name }
    }

    fn service(&self) -> &Service {
        &self.hosted.service
    }

    fn put(&self, object: &Obj) -> Reply {
        self.service()
            .put_object(self.name, &self.hosted.bob, object)
    }

    fn stored(&self, objects: &[Obj]) {
        self.service().upload(self.name, &self.hosted.bob, objects);
    }

    fn send(&self, method: &str, route: &str, token: &str, body: &[u8]) -> Reply {
        self.service().send(
            method,
            &format!("/v1/p/{}/{route}", self.name),
            Some(token),
            Some(body.to_vec()),
        )
    }

    fn swap(&self, reference: &str, body: &[u8]) -> Reply {
        self.send(
            "POST",
            &format!("refs/{reference}:cas"),
            &self.hosted.bob,
            body,
        )
    }

    fn policy(&self, body: &[u8]) -> Reply {
        self.send("PUT", "policy", &self.hosted.alice, body)
    }

    fn count(&self, sql: &str) -> i64 {
        self.service().admin_rows(sql)[0].get(0)
    }

    fn rows(&self) -> Vec<(String, Option<String>)> {
        self.service()
            .admin_rows(&format!(
                "select target, after from audit where project = '{}' and action = 'ingress.refused' order by seq",
                self.name
            ))
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect()
    }

    fn counter(&self) -> (i64, i64) {
        let row = &self.service().admin_rows(&format!(
            "select count(*), coalesce(sum(after::bigint), 0)::bigint from audit where project = '{}' and action = 'ingress.refused'",
            self.name
        ))[0];
        (row.get(0), row.get(1))
    }

    #[track_caller]
    fn counted(
        &self,
        status: u16,
        outcome: &str,
        bytes: usize,
        send: impl FnOnce() -> Reply,
    ) -> Value {
        let before = self.rows();
        let (rows, sum) = self.counter_or_zero(&before);
        let body = send().refused(status, outcome);
        let after = self.rows();
        assert_eq!(
            after.len(),
            before.len() + 1,
            "one row for {outcome}: {after:?}"
        );
        let (target, size) = after.last().expect("a row").clone();
        assert!(target.starts_with(&format!("{outcome}:")), "{target}");
        assert_eq!(size, Some(bytes.to_string()), "{target}");
        assert_eq!(
            self.counter(),
            (rows + 1, sum + i64::try_from(bytes).expect("small"))
        );
        for row in &after {
            assert!(!format!("{row:?}").contains("travel"), "{row:?}");
        }
        body
    }

    fn counter_or_zero(&self, rows: &[(String, Option<String>)]) -> (i64, i64) {
        if rows.iter().any(|(_, after)| after.is_none()) {
            return (0, 0);
        }
        self.counter()
    }

    #[track_caller]
    fn ordinary(&self, status: u16, outcome: &str, send: impl FnOnce() -> Reply) {
        let before = self.rows();
        send().refused(status, outcome);
        assert_eq!(self.rows(), before, "{outcome} is an ordinary refusal");
    }

    fn row_of(&self, name: &str) -> bool {
        self.count(&format!(
            "select count(*) from objects where project = '{}' and hash = '{name}'",
            self.name
        )) == 1
    }

    fn in_bucket(&self, name: &str) -> bool {
        let store =
            ObjectStore::new(&self.service().infra.s3_config(), &common::plain()).expect("a store");
        self.service()
            .runtime
            .block_on(store.get(self.name, name))
            .expect("the bucket answers")
            .is_some()
    }

    #[track_caller]
    fn not_kept(&self, name: &str) {
        self.service()
            .get(
                &format!("/v1/p/{}/objects/{name}", self.name),
                Some(&self.hosted.alice),
            )
            .refused(404, "object-absent");
        assert!(!self.row_of(name), "a row of {name} is left");
        assert!(!self.in_bucket(name), "bytes of {name} are left");
    }

    fn used(&self) -> i64 {
        self.count(&format!(
            "select used_bytes from project_usage where project = '{}'",
            self.name
        ))
    }
}

fn hex(digit: char) -> String {
    digit.to_string().repeat(64)
}

fn prompt_text(label: &str) -> String {
    format!("---\nmodule: m\ndeps: []\ntargets: [rust]\n---\n## Do\nDo {label}.\n")
}

fn tree_of(files: &[(&str, &Obj)]) -> Obj {
    let entries: Vec<Value> = files
        .iter()
        .map(|(name, file)| json!({"name": name, "kind": "file", "hash": file.0, "mode": 33188}))
        .collect();
    frame(ObjectKind::Tree, &json!({"entries": entries}))
}

fn state_of(module: &str, tree: &str, prompt: &str) -> ModuleState {
    ModuleState {
        module: module.to_string(),
        target: "rust".to_string(),
        input_key: Some(hex('1')),
        slice_hash: Some(hex('2')),
        surface_hash: hex('3'),
        output_tree: tree.to_string(),
        attribution: Some(AttributionState {
            record: hex('4'),
            prompt_hash: hex('5'),
            stale: false,
        }),
        prompt: Some(prompt.to_string()),
        prompt_path: Some(format!("crates/{module}/{module}.napl")),
    }
}

fn transition_of(module: &str, state: &str) -> Transition {
    Transition {
        module: module.to_string(),
        target: "rust".to_string(),
        input_key: hex('1'),
        base_state_key: hex('6'),
        new_state: state.to_string(),
        receipt: hex('7'),
        surface: hex('3'),
        footprint: Footprint {
            read_set: vec!["prompt".to_string()],
            write_set: vec!["module-state".to_string()],
            derived_projections: vec!["lib".to_string()],
            install_paths: vec!["src/api.rs".to_string()],
        },
        kind: Some("docs-only".to_string()),
        prompt: None,
    }
}

struct Landed {
    parts: Vec<Obj>,
    tree: Obj,
    code: Obj,
    snapshot: Obj,
}

fn landed(label: &str, code: &str) -> Landed {
    let prompt = blob(&prompt_text(label));
    let record = blob(&format!("module: {label}\n"));
    let code = blob(code);
    let tree = tree_of(&[("api.rs", &code)]);
    let mut state = state_of(label, &tree.0, &prompt.0);
    state.attribution = Some(AttributionState {
        record: record.0.clone(),
        prompt_hash: prompt.0.clone(),
        stale: false,
    });
    let state = frame(ObjectKind::ModuleState, &module_state_json(&state));
    let transition = frame(
        ObjectKind::Transition,
        &transition_json(&transition_of(label, &state.0)),
    );
    let event = frame(ObjectKind::Event, &event_json(&transition.0, &[]));
    let states = BTreeMap::from([(("rust".to_string(), label.to_string()), state.0.clone())]);
    let snapshot = frame(
        ObjectKind::Snapshot,
        &snapshot_json(&event.0, &states, &Lineage::default()),
    );
    Landed {
        parts: vec![
            record,
            tree.clone(),
            prompt,
            state,
            transition,
            event,
            snapshot.clone(),
        ],
        tree,
        code,
        snapshot,
    }
}

fn move_to(snapshot: &Obj, promised: &[&str]) -> Vec<u8> {
    json!({"v": 1, "expected": null, "next": snapshot.0, "closure": [snapshot.0], "promised": promised})
        .to_string()
        .into_bytes()
}

fn raw(token: &str, payload: &str) -> Obj {
    let bytes = format!("napl-store {token} v1 {}\n{payload}", payload.len()).into_bytes();
    (napl_sync_api::envelope::sha256_hex(&bytes), bytes)
}

#[test]
fn a_kind_that_is_not_synced_is_refused_counted_and_not_kept() {
    let hosted = hosted();
    let project = Project::new(&hosted, "p-kinds");
    for token in [
        "line-map",
        "claim-lines",
        "verdict-detail",
        "surface",
        "receipt",
    ] {
        let object = raw(token, &format!("{{\"lines\":[\"{PLANTED}\"]}}\n"));
        let body = project.counted(422, "kind-not-syncable", object.1.len(), || {
            project.put(&object)
        });
        assert_eq!(body["kind"], token);
        project.not_kept(&object.0);
    }
    let misnamed = (hex('9'), raw("line-map", "x").1);
    project.counted(422, "kind-not-syncable", misnamed.1.len(), || {
        project.put(&misnamed)
    });
    project.not_kept(&misnamed.0);
    assert!(!hosted.service.logs().contains("travel"));
}

#[test]
fn a_code_blob_a_stored_tree_names_is_refused_at_the_upload() {
    let hosted = hosted();
    let project = Project::new(&hosted, "p-code");
    let code = blob("pub fn a_raw_prompt_that_must_not_travel() {}\n");
    let unnamed = blob("named by nothing yet\n");
    project.stored(std::slice::from_ref(&tree_of(&[("api.rs", &code)])));
    let body = project.counted(422, "code-not-syncable", code.1.len(), || {
        project.put(&code)
    });
    assert_eq!(body["names"], json!([code.0]));
    project.not_kept(&code.0);
    project.counted(422, "code-not-syncable", code.1.len(), || {
        project.send(
            "PUT",
            &format!("objects/{}?relayed=true", code.0),
            &hosted.bob,
            &code.1,
        )
    });
    project.not_kept(&code.0);
    project.put(&unnamed).expect(201);

    let stored_before = blob("stored before its tree\n");
    project.put(&stored_before).expect(201);
    project.stored(std::slice::from_ref(&tree_of(&[("b.rs", &stored_before)])));
    project.counted(422, "code-not-syncable", stored_before.1.len(), || {
        project.put(&stored_before)
    });
    project.not_kept(&stored_before.0);
}

#[test]
fn bytes_that_are_also_a_prompt_stay_allowed() {
    let hosted = hosted();
    let project = Project::new(&hosted, "p-both");
    let empty = blob(EMPTY);
    let twin = blob(&prompt_text("the same bytes as a file"));
    let recorded = blob("a block index\n");
    let tree = tree_of(&[("a.napl", &twin), ("empty", &empty), ("index", &recorded)]);
    let state = frame(
        ObjectKind::ModuleState,
        &module_state_json(&state_of("m", &tree.0, &twin.0)),
    );
    let named_first = frame(
        ObjectKind::ModuleState,
        &json!({"promptBlob": recorded.0, "blockIndex": recorded.0, "targets": {}}),
    );
    project.stored(&[named_first]);
    project.stored(&[tree, empty.clone(), recorded, twin.clone(), state]);
    project.put(&empty).expect(200);
    assert_eq!(project.rows(), Vec::new());
}

#[test]
fn a_blob_that_came_before_its_tree_is_refused_by_the_swap_and_removed() {
    let hosted = hosted();
    let project = Project::new(&hosted, "p-late");
    for (label, promise) in [("plain", false), ("promised", true)] {
        let landed = landed(label, &format!("pub fn {label}() {{}}\n"));
        project.put(&landed.code).expect(201);
        project.stored(&landed.parts);
        let promised = [landed.code.0.as_str()];
        let body = move_to(&landed.snapshot, if promise { &promised[..] } else { &[] });
        let reference = format!("branches/{label}");
        let used = project.used();
        let refused = project.counted(422, "code-not-syncable", landed.code.1.len(), || {
            project.swap(&reference, &body)
        });
        assert_eq!(refused["names"], json!([landed.code.0]));
        project.not_kept(&landed.code.0);
        assert_eq!(
            used - project.used(),
            i64::try_from(landed.code.1.len()).expect("small")
        );
        let rows = project.rows();
        project.swap(&reference, &body).expect(200);
        assert_eq!(project.rows(), rows);
    }
}

#[test]
fn two_swaps_and_two_uploads_that_meet_on_one_blob_never_keep_it() {
    let hosted = hosted();
    let project = Project::new(&hosted, "p-meet");
    for turn in 0..6 {
        let landed = landed(&format!("m{turn}"), &format!("pub fn meet{turn}() {{}}\n"));
        project.put(&landed.code).expect(201);
        project.stored(&landed.parts);
        let body = move_to(&landed.snapshot, &[]);
        let statuses = std::thread::scope(|scope| {
            let sent: Vec<_> = ["a", "b"]
                .map(|side| {
                    let (project, body) = (&project, &body);
                    scope
                        .spawn(move || project.swap(&format!("branches/{side}{turn}"), body).status)
                })
                .into_iter()
                .collect();
            sent.into_iter()
                .map(|thread| thread.join().expect("sent"))
                .collect::<Vec<u16>>()
        });
        assert!(statuses.contains(&422), "{statuses:?}");
        assert!(
            statuses.iter().all(|status| [200, 422].contains(status)),
            "{statuses:?}"
        );
        project.not_kept(&landed.code.0);
    }
    for turn in 0..6 {
        let landed = landed(&format!("u{turn}"), &format!("pub fn race{turn}() {{}}\n"));
        let upload_tree = std::slice::from_ref(&landed.tree);
        std::thread::scope(|scope| {
            scope.spawn(|| project.stored(upload_tree));
            scope.spawn(|| {
                let status = project.put(&landed.code).status;
                assert!([201, 422].contains(&status), "{status}");
            });
        });
        project.stored(&landed.parts);
        let body = move_to(&landed.snapshot, &[]);
        let reply = project.swap(&format!("branches/u{turn}"), &body);
        assert!([200, 422].contains(&reply.status), "{}", reply.text());
        project.not_kept(&landed.code.0);
    }
}

#[test]
fn a_draft_proposal_is_counted_with_its_bytes() {
    let hosted = hosted();
    let project = Project::new(&hosted, "p-draft");
    let draft = frame(
        ObjectKind::Proposal,
        &json!({"v": 1, "base": hex('a'), "module": "m", "rationale": PLANTED}),
    );
    project.counted(422, "draft-not-syncable", draft.1.len(), || {
        project.put(&draft)
    });
    project.not_kept(&draft.0);

    let landed = landed("ref", "pub fn referred() {}\n");
    project.stored(&landed.parts);
    let proposal = frame(
        ObjectKind::Proposal,
        &json!({"v": 1, "base": landed.snapshot.0, "module": "m", "rationale": "approved"}),
    );
    let approval = decision(&proposal.0, "approved", BOB);
    project.stored(&[approval, proposal.clone()]);
    let body = json!({"expected": null, "next": proposal.0, "closure": [proposal.0]})
        .to_string()
        .into_bytes();
    project.counted(422, "draft-not-syncable", body.len(), || {
        project.swap("proposals/p", &body)
    });
}

#[test]
fn an_unknown_field_in_a_swap_is_counted() {
    let hosted = hosted();
    let project = Project::new(&hosted, "p-swap");
    let landed = landed("swap", "pub fn swapped() {}\n");
    project.stored(&landed.parts);
    for (extra, outcome) in [
        (json!({"prompt": PLANTED}), "usage"),
        (json!({"rawSync": true}), "usage"),
        (
            json!({"records": {"notes/transcript": [hex('a')]}}),
            "usage",
        ),
        (json!({"v": 2, "prompt": PLANTED}), "unsupported-version"),
    ] {
        let mut body =
            json!({"expected": null, "next": landed.snapshot.0, "closure": [landed.snapshot.0]});
        body.as_object_mut()
            .expect("an object")
            .extend(extra.as_object().expect("an object").clone());
        let body = body.to_string().into_bytes();
        project.counted(400, outcome, body.len(), || {
            project.swap("branches/main", &body)
        });
    }
    assert_eq!(
        project.count("select count(*) from refs where project = 'p-swap'"),
        0
    );
    assert!(!hosted.service.logs().contains("travel"));
}

#[test]
fn an_unknown_field_in_a_policy_and_raw_sync_are_counted() {
    let hosted = hosted();
    let project = Project::new(&hosted, "p-policy");
    for (document, status, outcome) in [
        (json!({"policy": {"v": 1}, "prompt": PLANTED}), 400, "usage"),
        (
            json!({"policy": {"v": 1, "prompt": PLANTED}}),
            422,
            "policy-invalid",
        ),
        (
            json!({"policy": {"v": 1, "review": {"prompt": PLANTED}}}),
            422,
            "policy-invalid",
        ),
        (
            json!({"policy": {"v": 1, "ci": {"pendingProposals": {"prompt": PLANTED}}}}),
            422,
            "policy-invalid",
        ),
        (
            json!({"policy": {"v": 1, "mode": "neither", "drift": {"prompt": PLANTED}}}),
            422,
            "policy-invalid",
        ),
        (
            json!({"policy": {"v": 1, "commitGate": {"prompt": PLANTED}}}),
            422,
            "policy-invalid",
        ),
        (
            json!({"policy": {"v": 1, "rawSync": true}}),
            422,
            "policy-invalid",
        ),
    ] {
        let body = document.to_string().into_bytes();
        project.counted(status, outcome, body.len(), || project.policy(&body));
    }
    assert_eq!(
        project.count("select count(*) from policies where project = 'p-policy'"),
        0
    );
    assert!(!hosted.service.logs().contains("travel"));
}

#[test]
fn a_ref_name_outside_the_allowed_ones_is_counted_and_not_repeated() {
    let hosted = hosted();
    let project = Project::new(&hosted, "p-name");
    let body = json!({"expected": null, "next": hex('a'), "closure": []})
        .to_string()
        .into_bytes();
    for reference in [
        "transcripts/travel",
        "branches/a..travel",
        "proposals/a/travel",
    ] {
        project.counted(400, "ref-name-invalid", body.len(), || {
            project.swap(reference, &body)
        });
    }
    let both = json!({"expected": null, "next": null, "closure": [], "prompt": PLANTED})
        .to_string()
        .into_bytes();
    project.counted(400, "usage", both.len(), || {
        project.swap("heads/travel", &both)
    });
}

#[test]
fn a_secret_in_a_body_or_a_reason_is_counted() {
    let hosted = hosted();
    let project = Project::new(&hosted, "p-secret");
    let key = "AKIAIOSFODNN7EXAMPLE";
    let object = blob(&format!("aws_access_key_id = {key}\n"));
    project.counted(422, "secret-detected", object.1.len(), || {
        project.put(&object)
    });
    project.not_kept(&object.0);

    let landed = landed("secret", "pub fn secret() {}\n");
    project.stored(&landed.parts);
    let moved =
        json!({"expected": null, "next": landed.snapshot.0, "closure": [landed.snapshot.0]});
    let with = |extra: Value| {
        let mut body = moved.clone();
        body.as_object_mut()
            .expect("an object")
            .extend(extra.as_object().expect("an object").clone());
        body.to_string().into_bytes()
    };
    for body in [
        with(json!({"reason": format!("aws_access_key_id = {key}")})),
        with(json!({"records": {(format!("proposals/{key}")): [landed.snapshot.0]}})),
    ] {
        project.counted(422, "secret-detected", body.len(), || {
            project.swap("branches/main", &body)
        });
    }
    let broken = format!("{{\"reason\": \"aws_access_key_id = {key}\"").into_bytes();
    project.counted(400, "usage", broken.len(), || {
        project.swap("branches/main", &broken)
    });
    let policy = json!({"policy": {"v": 1}, "protectedRefs": [format!("branches/{key}")]})
        .to_string()
        .into_bytes();
    project.counted(422, "secret-detected", policy.len(), || {
        project.policy(&policy)
    });
    for row in project.rows() {
        assert!(!format!("{row:?}").contains(key), "{row:?}");
    }
    assert!(!hosted.service.logs().contains(key));
    assert_eq!(
        project.count("select count(*) from refs where project = 'p-secret'"),
        0
    );
}

fn claim() -> Value {
    json!({"direction": "prompt_to_code", "lines": [1, 2], "path": "src/a.rs", "sentence": {"promptLines": [1, 1]}})
}

fn prompt_ref() -> Value {
    json!({"id": "01J", "hmac": "h", "harness": "codex", "session": "s", "turn": "t", "parent": "p", "excerpt": "e"})
}

fn whole_objects() -> Vec<(ObjectKind, Value, Vec<&'static str>)> {
    let mut compiled = module_state_json(&state_of("m", &hex('a'), &hex('b')));
    compiled["claims"] =
        json!([{"lines": "file", "path": "src/a.rs", "sentence": "intro/0011223344556677"}]);
    compiled["coverage"] = json!({"src/a.rs": {"fileHash": hex('c'), "lineMap": hex('d'),
        "unexplained": [{"lines": [1, 2], "deleted": 1}]}});
    compiled["satisfies"] = json!({"rules#tone": hex('e'), "rules#gone": null});
    let states = BTreeMap::from([(("rust".to_string(), "m".to_string()), hex('a'))]);
    let lineage = Lineage {
        parents: vec![hex('b')],
        migrations: vec![hex('c')],
    };
    let tokens = json!({"input": 1, "output": 2, "cacheRead": 3, "cacheWrite": 4});
    let generated = json!({"parents": [hex('a')], "module": "m", "target": "rust", "ordinal": 2, "timestamp": "t",
        "engine": "e", "stateBefore": "unknown", "stateAfter": hex('b'), "attemptId": "x",
        "payload": {"kind": "gen", "fields": {"mode": "full", "outcome": "ok", "attempts": 1, "taskBundle": hex('c'),
            "diagnostics": ["d"],
            "provenance": {"model": "m", "tokens": tokens, "estimatedCostUsd": "1", "wallMs": 1, "priceTableVersion": 1},
            "usage": [{"attempt": 1, "outcome": "ok", "requestedModel": "a", "resolvedModel": "b", "source": "lock",
                "engine": "e", "tokens": tokens, "costUsd": "1", "durationMs": 1, "numTurns": 1}]}}});
    let blocks = json!({"segVersion": 1,
        "atoms": [{"atomIndex": 0, "contentHash": hex('a'), "byteStart": 0, "byteEnd": 1, "lineStart": 1, "lineEnd": 1}],
        "subSpans": [{"parentAtomIndex": 0, "subIndex": 0, "contentHash": hex('b'), "byteStart": 0, "byteEnd": 1,
            "lineStart": 1, "lineEnd": 1}]});
    let target = napl::target::builtin_target("typescript").expect("a target");
    let ops = json!([
        {"op": "add-sentence", "section": "s", "after": "a", "text": "t"},
        {"op": "modify-sentence", "sentence": "s", "text": "t"},
        {"op": "remove-sentence", "sentence": "s"},
        {"op": "add-section", "after": "a", "title": "t", "anchor": "n", "level": 2, "sentences": ["x"]},
        {"op": "rename-section", "section": "s", "title": "t"},
        {"op": "remove-section", "section": "s"}
    ]);
    let proposal = json!({"v": 1, "id": "p-1", "base": hex('a'), "basePrompt": hex('b'), "resultPrompt": hex('c'),
        "module": "m", "modulePath": "m.napl", "ops": ops, "attribution": [claim()], "claimFiles": {"src/a.rs": hex('d')},
        "claimLines": {"src/a.rs": hex('e')}, "disposition": "amended", "promptRefs": [prompt_ref()],
        "rationale": "r", "resolves": null});
    vec![
        (
            ObjectKind::Snapshot,
            snapshot_json(&hex('d'), &states, &lineage),
            vec!["", "/states/0"],
        ),
        (
            ObjectKind::Snapshot,
            json!({"parents": [], "seq": 1, "root": {"m": {"moduleState": hex('a'), "eventHead": hex('b')}}}),
            vec!["", "/root/m"],
        ),
        (
            ObjectKind::Tree,
            json!({"entries": [{"name": "a", "kind": "file", "hash": hex('f'), "mode": 33188}]}),
            vec!["", "/entries/0"],
        ),
        (
            ObjectKind::ModuleState,
            compiled,
            vec![
                "",
                "/attribution",
                "/claims/0",
                "/coverage/src~1a.rs",
                "/coverage/src~1a.rs/unexplained/0",
            ],
        ),
        (
            ObjectKind::ModuleState,
            json!({"promptBlob": hex('a'), "blockIndex": hex('b'), "mapl": hex('c'), "ir": hex('d'),
                "targets": {"rust": {"generatedTree": hex('e'), "attribution": hex('f')}}}),
            vec!["", "/targets/rust"],
        ),
        (
            ObjectKind::Event,
            event_json(&hex('a'), &[hex('b')]),
            vec![""],
        ),
        (
            ObjectKind::Event,
            generated,
            vec![
                "",
                "/payload",
                "/payload/fields",
                "/payload/fields/provenance",
                "/payload/fields/provenance/tokens",
                "/payload/fields/usage/0",
            ],
        ),
        (
            ObjectKind::Transition,
            transition_json(&transition_of("m", &hex('a'))),
            vec![""],
        ),
        (
            ObjectKind::BlockIndex,
            blocks,
            vec!["", "/atoms/0", "/subSpans/0"],
        ),
        (
            ObjectKind::TargetDef,
            napl::target::target_def_json(&target),
            vec!["", "/surfaceGrammar"],
        ),
        (
            ObjectKind::Proposal,
            proposal,
            vec![
                "",
                "/ops/0",
                "/ops/3",
                "/attribution/0",
                "/attribution/0/sentence",
                "/promptRefs/0",
            ],
        ),
        (
            ObjectKind::Decision,
            json!({"v": 1, "subject": {"kind": "proposal", "id": "p-1"}, "outcome": "approved",
                "principal": {"local": "dev", "hosted": BOB}, "surface": "tty", "at": "2026-12-19T00:00:00Z",
                "durationMs": 1, "note": "n"}),
            vec!["", "/subject", "/principal"],
        ),
        (
            ObjectKind::Provenance,
            json!({"v": 1, "transition": hex('a'), "principal": {"local": "a", "hosted": BOB},
                "agent": {"harness": "codex", "model": "m"}, "promptRefs": [prompt_ref()], "decision": hex('b'),
                "decisions": [hex('b')], "proposals": [hex('c')]}),
            vec!["", "/principal", "/agent", "/promptRefs/0"],
        ),
        (
            ObjectKind::Verdict,
            json!({"v": 1, "sentence": "m#intro/0011223344556677", "verdict": "unclear",
                "judge": {"harness": "codex", "model": "m"}, "specHash": hex('a'), "detail": hex('b')}),
            vec!["", "/judge"],
        ),
        (
            ObjectKind::Migration,
            json!({"from": 4, "to": 5, "base": hex('a'),
                "equivalences": [{"module": "m", "target": "rust", "oldInputKey": hex('b'), "newInputKey": hex('c')}]}),
            vec!["", "/equivalences/0"],
        ),
    ]
}

#[test]
fn an_unknown_member_in_an_object_of_any_syncable_kind_is_refused_and_counted() {
    let hosted = hosted();
    let project = Project::new(&hosted, "p-member");
    let mut refused = Vec::new();
    let mut accepted = Vec::new();
    for (kind, whole, places) in whole_objects() {
        for place in places {
            let mut spoiled = whole.clone();
            spoiled
                .pointer_mut(place)
                .and_then(Value::as_object_mut)
                .unwrap_or_else(|| panic!("{} has {place}", kind.as_wire()))
                .insert("leaked".to_string(), json!(PLANTED));
            refused.push((format!("{} at {place}", kind.as_wire()), kind, spoiled));
        }
        accepted.push((kind, whole));
    }
    for (kind, place) in [
        (ObjectKind::Decision, "/note"),
        (ObjectKind::Proposal, "/rationale"),
        (ObjectKind::Proposal, "/claimFiles/src~1a.rs"),
        (ObjectKind::ModuleState, "/satisfies/rules#tone"),
        (ObjectKind::Transition, "/readSet"),
    ] {
        let (_, mut spoiled, _) = whole_objects()
            .into_iter()
            .find(|(of, whole, _)| *of == kind && whole.pointer(place).is_some())
            .expect("a whole object");
        *spoiled.pointer_mut(place).expect("the member") = json!({"leaked": PLANTED});
        refused.push((format!("{} holding {place}", kind.as_wire()), kind, spoiled));
    }
    for (label, kind, body) in refused {
        let object = frame(kind, &body);
        let before = project.rows().len();
        let reply = project.put(&object);
        assert_eq!(
            (reply.status, reply.json()["outcome"].as_str()),
            (422, Some("member-not-syncable")),
            "{label}: {}",
            reply.text()
        );
        assert!(
            !reply.text().contains("travel"),
            "{label}: {}",
            reply.text()
        );
        let rows = project.rows();
        assert_eq!(rows.len(), before + 1, "{label}");
        assert_eq!(
            rows.last().expect("a row"),
            &(
                format!("member-not-syncable:{}", object.0),
                Some(object.1.len().to_string())
            ),
            "{label}"
        );
        project.not_kept(&object.0);
    }
    let rows = project.rows();
    for (kind, body) in accepted {
        let object = frame(kind, &body);
        if kind == ObjectKind::Proposal {
            project.stored(&[decision(&object.0, "approved", BOB)]);
        }
        let reply = project.put(&object);
        assert_eq!(reply.status, 201, "{}: {}", kind.as_wire(), reply.text());
    }
    assert_eq!(project.rows(), rows, "a whole object leaves no row");
    let bytes = envelope_bytes(ObjectKind::Blob, b"{\"leaked\": 1}");
    project
        .put(&(napl_sync_api::envelope::sha256_hex(&bytes), bytes))
        .expect(201);
    assert!(!hosted.service.logs().contains("travel"));
}

#[test]
fn an_ordinary_refusal_leaves_no_row() {
    let hosted = hosted();
    let project = Project::new(&hosted, "p-plain");
    let landed = landed("plain", "pub fn plain() {}\n");
    project.stored(&landed.parts);
    let body = |value: Value| value.to_string().into_bytes();
    let moved = move_to(&landed.snapshot, &[]);
    project.ordinary(409, "cas-conflict", || {
        let stale = json!({"expected": hex('a'), "next": landed.snapshot.0, "closure": []});
        project.swap("branches/main", &body(stale))
    });
    project.ordinary(422, "closure-missing", || {
        let short = json!({"expected": null, "next": landed.snapshot.0, "closure": [hex('a')]});
        project.swap("branches/main", &body(short))
    });
    project.ordinary(403, "forbidden", || {
        let prompt = json!({"prompt": PLANTED});
        project.send(
            "POST",
            "refs/branches/main:cas",
            &hosted.carol,
            &body(prompt),
        )
    });
    project.ordinary(403, "forbidden", || {
        project.send(
            "PUT",
            &format!("objects/{}", landed.code.0),
            &hosted.carol,
            &landed.code.1,
        )
    });
    project.ordinary(403, "forbidden", || {
        let policy = json!({"policy": {"v": 1, "rawSync": true}, "prompt": PLANTED});
        project.send("PUT", "policy", &hosted.bob, &body(policy))
    });
    project.ordinary(403, "ref-server-owned", || {
        project.swap("conflicts/x", &moved)
    });
    project.ordinary(422, "reset-not-allowed", || {
        let reset = json!({"expected": null, "next": hex('a'), "closure": [], "reset": true});
        project.swap("proposals/p", &body(reset))
    });
    let huge = blob(&"x".repeat(16 * 1024 * 1024));
    project.ordinary(413, "resource-limit", || project.put(&huge));
    let long = json!({"expected": null, "next": null, "closure": [], "prompt": "x".repeat(4 * 1024 * 1024)});
    project.ordinary(413, "resource-limit", || {
        project.swap("branches/main", &body(long))
    });
    project.ordinary(422, "envelope-invalid", || {
        project.put(&(hex('1'), landed.code.1.clone()))
    });
    project.ordinary(422, "decision-invalid", || {
        project.put(&decision("p", "perhaps", BOB))
    });
    project.ordinary(422, "policy-invalid", || {
        project.policy(&body(json!({"policy": {"v": 1, "mode": "neither"}})))
    });
    project
        .policy(&body(
            json!({"policy": {"v": 1, "review": {"approvers": ["role:reviewer"]}}}),
        ))
        .expect(200);
    project.ordinary(403, "policy-unsatisfied", || {
        project.swap("branches/main", &moved)
    });
    assert_eq!(project.rows(), Vec::new());
}

fn admin(service: &Service) -> tokio_postgres::Client {
    service.runtime.block_on(async {
        let (client, connection) =
            tokio_postgres::connect(&service.infra.admin_url(), tokio_postgres::NoTls)
                .await
                .expect("admin connection");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        client
    })
}

fn waited_for(what: &str, mut seen: impl FnMut() -> bool) {
    let began = Instant::now();
    while !seen() {
        assert!(began.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Sends a whole request while `lock` keeps the server from going on with it,
/// hangs up, and lets go of the lock once the server has had time to notice.
fn hung_up(service: &Service, lock: &str, head: &str, token: &str, body: &[u8]) {
    let holder = admin(service);
    let run = |sql: &str| {
        service
            .runtime
            .block_on(holder.batch_execute(sql))
            .expect("the database answers")
    };
    run(&format!("begin; lock table {lock} mode"));
    let mut stream =
        TcpStream::connect(service.base.trim_start_matches("http://")).expect("connects");
    let head = format!(
        "{head} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {token}\r\ncontent-length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).expect("sends");
    stream.write_all(body).expect("sends");
    waited_for("the server got as far as the lock", || {
        service.admin_rows("select count(*) from pg_locks where not granted")[0].get::<_, i64>(0)
            > 0
    });
    drop(stream);
    std::thread::sleep(Duration::from_millis(300));
    run("commit");
}

#[test]
fn a_refusal_is_counted_also_when_the_sender_hangs_up_after_its_last_byte() {
    let service = Service::start();
    service.provision("org-1", "p-cut", ALICE);
    let token = service.token(ALICE);
    let rows = || -> Vec<String> {
        service
            .admin_rows("select target from audit where action = 'ingress.refused' order by seq")
            .iter()
            .map(|row| row.get(0))
            .collect()
    };
    let mut expected = Vec::new();
    let mut counted = |targets: Vec<String>| {
        expected.extend(targets);
        waited_for(&format!("rows {expected:?}"), || {
            rows().len() >= expected.len()
        });
        assert_eq!(rows(), expected);
    };
    let row_written = "audit in share";
    let judged = "decisions in access exclusive";
    let put = |name: &str| format!("PUT /v1/p/p-cut/objects/{name}");

    let early = raw("line-map", "cut while the caller is asked for");
    hung_up(
        &service,
        "sessions in access exclusive",
        &put(&early.0),
        &token,
        &early.1,
    );
    counted(vec![format!("kind-not-syncable:{}", early.0)]);

    let alone = raw("line-map", "cut alone");
    hung_up(&service, row_written, &put(&alone.0), &token, &alone.1);
    counted(vec![format!("kind-not-syncable:{}", alone.0)]);

    let draft = frame(
        ObjectKind::Proposal,
        &json!({"v": 1, "base": null, "module": "m", "rationale": "a draft"}),
    );
    hung_up(&service, judged, &put(&draft.0), &token, &draft.1);
    counted(vec![format!("draft-not-syncable:{}", draft.0)]);

    let behind = blob("behind the cut\n");
    let parts = [
        draft.clone(),
        behind.clone(),
        raw("line-map", "cut in a batch"),
    ];
    let batch: Vec<u8> = parts
        .iter()
        .flat_map(|part| {
            [
                format!("{} {}\n", part.0, part.1.len()).into_bytes(),
                part.1.clone(),
            ]
        })
        .flatten()
        .collect();
    hung_up(&service, judged, "POST /v1/p/p-cut/objects", &token, &batch);
    counted(vec![
        format!("draft-not-syncable:{}", parts[0].0),
        format!("kind-not-syncable:{}", parts[2].0),
    ]);
    service
        .get(&format!("/v1/p/p-cut/objects/{}", behind.0), Some(&token))
        .refused(404, "object-absent");

    let landed = landed("cut", "pub fn cut() {}\n");
    service.upload("p-cut", &token, std::slice::from_ref(&landed.code));
    service.upload("p-cut", &token, &landed.parts);
    let moved = move_to(&landed.snapshot, &[]);
    hung_up(
        &service,
        row_written,
        "POST /v1/p/p-cut/refs/branches/main:cas",
        &token,
        &moved,
    );
    counted(vec![format!("code-not-syncable:{}", landed.code.0)]);
    waited_for("the early code goes", || {
        service
            .get(
                &format!("/v1/p/p-cut/objects/{}", landed.code.0),
                Some(&token),
            )
            .status
            == 404
    });
}

#[test]
fn a_never_sent_object_with_another_fault_is_counted_too() {
    let hosted = hosted();
    let project = Project::new(&hosted, "p-faults");
    for (kind, body) in [
        (
            ObjectKind::BlockIndex,
            json!({"segVersion": "1", "atoms": [], "subSpans": [], "x": PLANTED}),
        ),
        (
            ObjectKind::Tree,
            json!({"entries": [{"name": 1, "kind": "file", "hash": hex('a'), "mode": 33188, "x": PLANTED}]}),
        ),
        (
            ObjectKind::Snapshot,
            json!({"parents": 1, "seq": 1, "root": {"m": {"moduleState": hex('a'), "x": PLANTED}}}),
        ),
        (
            ObjectKind::ModuleState,
            json!({"promptBlob": 1, "blockIndex": hex('b'), "targets": {"rust": {"x": PLANTED}}}),
        ),
        (
            ObjectKind::Event,
            json!({"parents": 1, "module": "m", "payload": {"kind": "gen", "fields": {"usage": [{"tokens": {"x": PLANTED}}]}}}),
        ),
    ] {
        let object = frame(kind, &body);
        project.counted(422, "member-not-syncable", object.1.len(), || {
            project.put(&object)
        });
        project.not_kept(&object.0);
    }
    let key = "AKIAIOSFODNN7EXAMPLE";
    let misnamed = (hex('e'), blob(&format!("aws_access_key_id = {key}\n")).1);
    project.counted(422, "secret-detected", misnamed.1.len(), || {
        project.put(&misnamed)
    });
    project.not_kept(&misnamed.0);
    let bytes = b"napl-store line-map v1 3 x\nabc".to_vec();
    let worded = (napl_sync_api::envelope::sha256_hex(&bytes), bytes);
    project.counted(422, "kind-not-syncable", worded.1.len(), || {
        project.put(&worded)
    });
    project.not_kept(&worded.0);
    assert!(!hosted.service.logs().contains("travel"));
}

#[test]
fn an_object_of_any_kind_but_a_blob_that_is_no_json_object_is_refused() {
    let hosted = hosted();
    let project = Project::new(&hosted, "p-whole");
    let code = format!("fn main() {{ {PLANTED} }}");
    for kind in [
        ObjectKind::Transition,
        ObjectKind::TargetDef,
        ObjectKind::Verdict,
        ObjectKind::Migration,
        ObjectKind::Snapshot,
        ObjectKind::Tree,
        ObjectKind::ModuleState,
        ObjectKind::Event,
        ObjectKind::BlockIndex,
    ] {
        for object in [
            frame(kind, &json!(code)),
            frame(kind, &json!([code])),
            raw(kind.as_wire(), &code),
        ] {
            let body = project.counted(422, "member-not-syncable", object.1.len(), || {
                project.put(&object)
            });
            assert_eq!(body["kind"], kind.as_wire());
            project.not_kept(&object.0);
        }
    }
    for (kind, outcome) in [
        (ObjectKind::Proposal, "envelope-invalid"),
        (ObjectKind::Decision, "decision-invalid"),
        (ObjectKind::Provenance, "envelope-invalid"),
    ] {
        let object = frame(kind, &json!(code));
        project.ordinary(422, outcome, || project.put(&object));
        project.not_kept(&object.0);
    }
    assert!(!hosted.service.logs().contains("travel"));
}

#[test]
fn a_secret_in_a_ref_name_is_refused_counted_and_written_nowhere() {
    let hosted = hosted();
    let project = Project::new(&hosted, "p-keyname");
    let key = "AKIAIOSFODNN7EXAMPLE";
    let landed = landed("keyname", "pub fn keyname() {}\n");
    project.stored(&landed.parts);
    let moved = move_to(&landed.snapshot, &[&landed.code.0]);
    for family in ["branches", "proposals", "conflicts", "heads"] {
        let reference = format!("{family}/{key}");
        let body = project.counted(422, "secret-detected", moved.len(), || {
            project.swap(&reference, &moved)
        });
        assert!(!body.to_string().contains(key), "{body}");
    }
    let broken = b"{".to_vec();
    project.counted(400, "usage", broken.len(), || {
        project.swap(&format!("branches/{key}"), &broken)
    });
    for (table, column) in [("refs", "name"), ("events", "ref"), ("audit", "target")] {
        assert_eq!(
            project.count(&format!(
                "select count(*) from {table} where project = 'p-keyname' and {column} like '%{key}%'"
            )),
            0,
            "{table}"
        );
    }
    assert!(!hosted.service.logs().contains(key));
}

#[test]
fn an_answer_names_a_kind_only_when_the_store_knows_it() {
    let hosted = hosted();
    let project = Project::new(&hosted, "p-named");
    let long = "K".repeat(100_000);
    for token in ["transcript", "AKIAIOSFODNN7EXAMPLE", long.as_str()] {
        let object = raw(token, "x");
        let body = project.counted(422, "kind-not-syncable", object.1.len(), || {
            project.put(&object)
        });
        assert_eq!(body["kind"], "unknown");
        assert!(body.to_string().len() < 300, "{}", body.to_string().len());
        assert!(!body.to_string().contains(token));
        let batch = [
            format!("{} {}\n", object.0, object.1.len()).into_bytes(),
            object.1.clone(),
        ]
        .concat();
        let answered = project
            .send("POST", "objects", &hosted.bob, &batch)
            .expect(200)
            .text();
        assert!(!answered.contains(token) && answered.len() < 500);
    }
    let known = raw("line-map", "x");
    let body = project.counted(422, "kind-not-syncable", known.1.len(), || {
        project.put(&known)
    });
    assert_eq!(body["kind"], "line-map");
}

#[test]
fn the_client_pushes_again_after_a_code_blob_was_refused_and_removed() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    service
        .put_json(
            &format!("/v1/p/p-a/members/{BOB}"),
            &alice,
            json!({"role": "contributor"}),
        )
        .expect(200);
    let scratch = Scratch::new("again");
    let workspace = greeting_workspace(&scratch);
    let bob = Machine::new(&service, &scratch, &workspace, BOB);
    let code = closure_of(&workspace)
        .code
        .into_iter()
        .next()
        .expect("generated code");
    let bytes = napl::store_view::ObjectSource::envelope(&napl::disk::open(&workspace), &code)
        .expect("read")
        .expect("present");
    let stray = (code, bytes);
    service.upload("p-a", &alice, std::slice::from_ref(&stray));
    let refused = bob.sync(&["push"], 33);
    assert_eq!(refused["serverOutcome"], "code-not-syncable", "{refused}");
    let rows = |service: &Service| {
        let row = &service.admin_rows(
            "select count(*), coalesce(sum(after::bigint), 0)::bigint from audit where project = 'p-a' and action = 'ingress.refused'",
        )[0];
        (row.get::<_, i64>(0), row.get::<_, i64>(1))
    };
    let size = i64::try_from(stray.1.len()).expect("small");
    assert_eq!(rows(&service), (1, size));
    service
        .get(&format!("/v1/p/p-a/objects/{}", stray.0), Some(&alice))
        .refused(404, "object-absent");
    let pushed = bob.sync(&["push"], 0);
    assert_eq!(pushed["outcome"], "pushed", "{pushed}");
    assert_eq!(rows(&service), (1, size));
}

#[test]
#[ignore = "pushes this repository's whole store, which takes minutes: run it with --ignored"]
fn a_push_of_this_repositorys_own_store_leaves_no_row() {
    let service = Service::start();
    for setting in ["synchronous_commit = off", "fsync = off"] {
        service.admin_rows(&format!("alter system set {setting}"));
    }
    service.admin_rows("select pg_reload_conf()");
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    service
        .put_json(
            &format!("/v1/p/p-a/members/{BOB}"),
            &alice,
            json!({"role": "contributor"}),
        )
        .expect(200);
    private_data();
    let scratch = Scratch::new("own");
    let workspace = scratch.0.join("ws");
    let own = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.napl");
    copy_tree(&own, &workspace.join(".napl"));
    let bob = Machine::new(&service, &scratch, &workspace, BOB);
    let pushed = bob.sync(&["push"], 0);
    assert_eq!(pushed["outcome"], "pushed", "{pushed}");
    assert!(pushed["uploaded"].as_u64() > Some(0), "{pushed}");
    println!("own store: {pushed}");
    let kinds =
        service.admin_rows("select kind, count(*) from objects group by kind order by kind");
    for row in &kinds {
        println!("{} {}", row.get::<_, String>(0), row.get::<_, i64>(1));
    }
    let row = &service.admin_rows("select count(*) from audit where action = 'ingress.refused'")[0];
    assert_eq!(row.get::<_, i64>(0), 0);
}

fn landing(workspace: &Path, args: &[&str]) {
    let (exit, out) = cli(workspace, args);
    assert_eq!(exit, 0, "{args:?}: {}", String::from_utf8_lossy(&out));
    let staged: Value = serde_json::from_slice(&out).expect("json");
    let record = staged["record"].as_str().expect("record");
    let (exit, out) = cli(workspace, &["commit", "--staged", record]);
    assert_eq!(exit, 0, "commit: {}", String::from_utf8_lossy(&out));
}

#[test]
fn a_push_of_anchored_and_spec_modules_with_their_marks_leaves_no_row() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    service
        .put_json(
            &format!("/v1/p/p-a/members/{BOB}"),
            &alice,
            json!({"role": "contributor"}),
        )
        .expect(200);
    private_data();
    let scratch = Scratch::new("marks");
    let workspace = scratch.0.join("ws");
    std::fs::create_dir_all(workspace.join(".napl")).expect("ws");
    write(
        &workspace.join("rules/rules.napl"),
        "---\nmodule: rules\nkind: spec\n---\n# Tone\n\nEvery message is kind.\n",
    );
    write(
        &workspace.join("guide.napl"),
        "---\nmodule: guide\nkind: anchored\ncovers: [\"src/legacy/*.ts\"]\nsatisfies: [\"rules#tone\"]\n---\n# Refunds\n\nA refund above the order total is refused.\n",
    );
    let covered = workspace.join("src/legacy/refund.ts");
    let claims = scratch.0.join("claims.json");
    write(
        &claims,
        r#"[{"sentence": {"promptLines": [9, 9]}, "path": "src/legacy/refund.ts", "lines": [1, 2]}]"#,
    );
    landing(&workspace, &["add", "--module", "rules"]);
    write(&covered, "const a = 1\nconst b = 2\nconst c = 3\n");
    landing(
        &workspace,
        &[
            "add",
            "--module",
            "guide",
            "--attribution",
            claims.to_str().expect("path"),
        ],
    );
    write(
        &covered,
        "const a = 1\nconst b = 2\nconst c = 30\nconst e = 5\n",
    );
    landing(&workspace, &["add", "--module", "guide"]);
    write(&covered, "const a = 1\nconst b = 2\n");
    landing(&workspace, &["add", "--module", "guide"]);

    let store = napl::disk::open(&workspace);
    let states: Vec<Value> = napl::objects::snapshot_states(&store, &head_of(&workspace))
        .expect("states")
        .values()
        .map(|state| {
            let bytes = napl::store_view::ObjectSource::envelope(&store, state)
                .expect("read")
                .expect("present");
            serde_json::from_slice(napl_sync_api::envelope::payload_of(&bytes)).expect("json")
        })
        .collect();
    let guide = states
        .iter()
        .find(|state| state["module"] == "guide")
        .expect("guide");
    assert!(
        guide["claims"][0]["sentence"].is_string()
            && guide["satisfies"]["rules#tone"].is_string()
            && guide["coverage"]["src/legacy/refund.ts"]["unexplained"][0]["deleted"].is_u64(),
        "the store holds what the shapes have to allow: {guide}"
    );

    let bob = Machine::new(&service, &scratch, &workspace, BOB);
    assert_eq!(bob.sync(&["push"], 0)["outcome"], "pushed");
    let row = &service.admin_rows("select count(*) from audit where action = 'ingress.refused'")[0];
    assert_eq!(row.get::<_, i64>(0), 0);
}
