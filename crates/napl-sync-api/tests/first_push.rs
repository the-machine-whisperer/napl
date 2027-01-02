#![cfg(feature = "it")]

mod common;

use common::service::*;
use napl_store::store_hash::ObjectKind;
use napl_sync_api::envelope::sha256_hex;
use napl_sync_api::wire::{CONTRACT_VERSION, MAX_BATCH_OBJECTS};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const LEVELS: usize = 420;
const FILES: usize = 20;
const TREES_BESIDE: usize = 300;
const FILES_BESIDE: usize = 1000;
const SWAP_LIMIT: Duration = Duration::from_secs(1);
const PAGES: &str = "select sum(coalesce(heap_blks_read, 0) + coalesce(heap_blks_hit, 0) \
     + coalesce(idx_blks_read, 0) + coalesce(idx_blks_hit, 0))::bigint from pg_statio_user_tables";

struct History {
    objects: Vec<Obj>,
    head: String,
    code: Vec<String>,
}

fn name_of(text: String) -> String {
    sha256_hex(text.as_bytes())
}

/// A module that was generated anew at every level: one history as deep as it
/// has levels, whose trees name code that stays at home.
fn history() -> History {
    let (mut objects, mut code) = (Vec::new(), Vec::new());
    let (input, surface) = (name_of("input".into()), name_of("surface".into()));
    let prompt = blob("---\nmodule: m\ntargets: [rust]\n---\n\n# m\n\nIt adds.\n");
    let mut transition: Option<String> = None;
    let (mut event, mut snapshot): (Option<String>, Option<String>) = (None, None);
    for level in 0..LEVELS {
        let files: Vec<String> = (0..FILES)
            .map(|file| name_of(format!("code {level} {file}")))
            .collect();
        let entries: Vec<Value> = files
            .iter()
            .enumerate()
            .map(|(at, hash)| {
                json!({"hash": hash, "kind": "file", "mode": 0o100644, "name": format!("f{at:02}.rs")})
            })
            .collect();
        code.extend(files);
        let tree = frame(ObjectKind::Tree, &json!({"entries": entries}));
        let state = frame(
            ObjectKind::ModuleState,
            &json!({"contractVersion": CONTRACT_VERSION, "module": "m", "target": "rust", "inputKey": input,
                "sliceHash": null, "surfaceHash": surface, "outputTree": tree.0, "prompt": prompt.0,
                "promptPath": "m.napl"}),
        );
        let landed = transition.get_or_insert_with(|| {
            let landed = frame(
                ObjectKind::Transition,
                &json!({"baseStateKey": input, "contractVersion": CONTRACT_VERSION, "derivedProjections": [],
                    "inputKey": input, "installPaths": [], "module": "m", "newState": state.0,
                    "prompt": prompt.0, "readSet": [], "surface": surface, "target": "rust", "writeSet": []}),
            );
            objects.extend([prompt.clone(), landed.clone()]);
            landed.0
        });
        let next_event = frame(
            ObjectKind::Event,
            &json!({"content": landed, "parents": event.iter().collect::<Vec<_>>()}),
        );
        let next_snapshot = frame(
            ObjectKind::Snapshot,
            &json!({"contractVersion": CONTRACT_VERSION, "event": next_event.0,
                "parents": snapshot.iter().collect::<Vec<_>>(),
                "states": [{"module": "m", "state": state.0, "target": "rust"}]}),
        );
        (event, snapshot) = (Some(next_event.0.clone()), Some(next_snapshot.0.clone()));
        objects.extend([tree, state, next_event, next_snapshot]);
    }
    History {
        objects,
        head: snapshot.expect("a level"),
        code,
    }
}

fn upload(service: &Service, token: &str, objects: &[Obj]) {
    for batch in objects.chunks(MAX_BATCH_OBJECTS) {
        let body: Vec<u8> = batch
            .iter()
            .flat_map(|(name, bytes)| {
                let mut part = format!("{name} {}\n", bytes.len()).into_bytes();
                part.extend_from_slice(bytes);
                part
            })
            .collect();
        let path = "/v1/p/newcomer/objects";
        let answered = service
            .send("POST", path, Some(token), Some(body))
            .expect(200)
            .json();
        for result in answered["results"].as_array().expect("results") {
            assert_eq!(result["status"], 201, "{result}");
        }
    }
}

fn run(service: &Service, statement: &str) {
    service.admin_rows(statement);
}

/// The edges of a project that holds far more than the newcomer brings: trees
/// of a thousand files.
fn beside(service: &Service, first: usize, last: usize) {
    run(
        service,
        &format!(
            "insert into edges select 'org-beside', 'beside', encode(sha256(convert_to('tree ' || t, 'UTF8')), 'hex'), \
             encode(sha256(convert_to('file ' || t || ' ' || f, 'UTF8')), 'hex'), 'code', true \
             from generate_series({first}, {last}) t, generate_series(1, {FILES_BESIDE}) f"
        ),
    );
}

/// Takes the edges of the newcomer out, lets `with_statistics` leave the
/// statistics as it likes, and puts them back: they are not known of.
fn unknown_to(service: &Service, with_statistics: impl FnOnce()) {
    run(
        service,
        "create table held as select * from edges where project = 'newcomer'",
    );
    run(service, "delete from edges where project = 'newcomer'");
    with_statistics();
    run(service, "insert into edges select * from held");
    run(service, "drop table held");
}

/// What every connection of the service has read of the tables so far. Closing
/// them makes them report it.
fn pages(service: &Service) -> i64 {
    service.admin_rows(
        "select pg_terminate_backend(pid, 5000) from pg_stat_activity where usename = 'napl_sync_service'",
    );
    service.admin_rows(PAGES)[0].get(0)
}

/// Swaps the branch to the head as a first push does, then takes the branch and
/// the marks back, so that the next swap has the same work.
fn swap(service: &Service, token: &str, history: &History) -> (Duration, i64) {
    let before = pages(service);
    service.get("/v1/p/newcomer/refs", Some(token)).expect(200);
    let started = Instant::now();
    let reply = service.cas(
        "newcomer",
        token,
        "branches/main",
        json!({"v": 1, "expected": null, "next": history.head, "closure": [history.head],
            "promised": history.code, "reason": "first push"}),
    );
    let took = started.elapsed();
    reply.expect(200);
    let read = pages(service) - before;
    run(service, "delete from closed where project = 'newcomer'");
    run(service, "delete from refs where project = 'newcomer'");
    (took, read)
}

/// A first push goes through whatever else the server holds and whatever its
/// statistics say: it costs about what it costs once they know the project.
#[test]
fn a_first_push_costs_the_same_whether_the_statistics_know_the_project_or_not() {
    let service = Service::start();
    let alice = service.token(ALICE);
    service.provision("org-newcomer", "newcomer", ALICE);
    for table in ["edges", "closed", "objects"] {
        run(
            &service,
            &format!("alter table {table} set (autovacuum_enabled = false)"),
        );
    }
    let history = history();
    upload(&service, &alice, &history.objects);
    let brought: i64 =
        service.admin_rows("select count(*) from edges where project = 'newcomer'")[0].get(0);
    assert!(LEVELS >= 400 && brought >= 10_000, "{brought} edges");

    unknown_to(&service, || {
        beside(&service, 1, 1);
        run(&service, "analyze edges");
        beside(&service, 2, TREES_BESIDE);
    });
    let stale = swap(&service, &alice, &history);

    unknown_to(&service, || run(&service, "analyze edges"));
    let unknown = swap(&service, &alice, &history);

    for table in ["edges", "closed", "objects"] {
        run(&service, &format!("analyze {table}"));
    }
    let known = swap(&service, &alice, &history);

    println!("stale fan-out {stale:?}, unknown project {unknown:?}, known {known:?}");
    assert!(known.1 > brought, "the pages are counted: {known:?}");
    for (what, (took, read)) in [("stale", stale), ("unknown", unknown), ("known", known)] {
        assert!(took <= SWAP_LIMIT, "{what}: the swap took {took:?}");
        assert!(
            read <= known.1 * 3 / 2,
            "{what}: the swap read {read} pages, {} once the project is known",
            known.1
        );
    }
}
