#![cfg(feature = "it")]

mod common;

use common::machine::Machine;
use common::service::*;
use napl::store_view::ObjectSource;
use napl_store::store_hash::verify_object;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn project(service: &Service) -> String {
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    service
        .put_json(
            &format!("/v1/p/p-a/members/{BOB}"),
            &alice,
            json!({"role": "contributor"}),
        )
        .expect(200);
    alice
}

fn hosted(service: &Service, token: &str, expr: &str) -> Value {
    let encoded: String = expr.bytes().map(|byte| format!("%{byte:02X}")).collect();
    service
        .get(&format!("/v1/p/p-a/q?expr={encoded}"), Some(token))
        .expect(200)
        .json()
}

fn local(workspace: &Path, expr: &str) -> Value {
    let (exit, out) = cli(workspace, &["q", "--shareable", expr]);
    assert_eq!(exit, 0, "q: {}", String::from_utf8_lossy(&out));
    serde_json::from_slice(&out).expect("json")
}

fn without_promised(mut document: Value) -> Value {
    for module in document["modules"].as_array_mut().expect("modules") {
        for file in module["files"].as_array_mut().expect("files") {
            if let Some(path) = file["path"].as_str() {
                *file = json!(path);
            }
        }
        for section in module["sections"].as_array_mut().expect("sections") {
            for file in section["files"].as_array_mut().expect("files") {
                file.as_object_mut().expect("file").remove("promised");
            }
        }
    }
    document
}

fn hashes(value: &Value) -> BTreeSet<String> {
    value
        .to_string()
        .split(|c: char| !c.is_ascii_hexdigit())
        .filter(|run| run.len() == 64)
        .map(str::to_string)
        .collect()
}

/// The hashes of the hosted answer that neither the local answer nor the local
/// store knows: a name the hosted copy made up would be one.
fn strangers(workspace: &Path, served: &Value, own: &Value) -> Vec<String> {
    let mut known = hashes(own);
    known.extend(napl::disk::open(workspace).names().expect("names"));
    hashes(served).difference(&known).cloned().collect()
}

#[test]
fn hosted_q_gives_the_pending_reasons_local_q_gives() {
    let service = Service::start();
    let alice = project(&service);
    private_data();
    let scratch = Scratch::new("pending");
    let workspace = scratch.0.join("ws");
    std::fs::create_dir_all(workspace.join(".napl")).expect("ws");
    write_prompt(&workspace, "base", &[], "## Greeting\nSay hello.");
    write_prompt(&workspace, "consumer", &["base"], "## Use\nGreet once.");
    land(
        &workspace,
        &scratch.0,
        "base",
        "pub fn greet() -> u8 { 1 }\n",
    );
    land(
        &workspace,
        &scratch.0,
        "consumer",
        "pub fn once() -> u8 { 1 }\n",
    );
    land(
        &workspace,
        &scratch.0,
        "base",
        "pub fn greet(loud: bool) -> u16 { 2 }\n",
    );
    let bob = Machine::new(&service, &scratch, &workspace, BOB);
    assert_eq!(bob.sync(&["push"], 0)["outcome"], "pushed");

    assert_eq!(
        local(&workspace, "[.state.modules[].pendingReasons]"),
        json!([[], ["dependency-surface-moved"]])
    );
    for expr in [
        ".state",
        ".state.modules",
        "[.state.modules[].pendingReason]",
        "[.state.modules[].pendingReasons]",
    ] {
        assert_eq!(
            hosted(&service, &alice, expr),
            local(&workspace, expr),
            "{expr}"
        );
    }
    let (served, own) = (hosted(&service, &alice, "."), local(&workspace, "."));
    assert_eq!(strangers(&workspace, &served, &own), Vec::<String>::new());
    assert_eq!(without_promised(served), own);
}

fn checkout(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("dir");
    for entry in std::fs::read_dir(from).expect("read") {
        let entry = entry.expect("entry");
        let (name, kind) = (entry.file_name(), entry.file_type().expect("type"));
        let skipped = [".git", ".claude", "target", "node_modules"];
        if skipped.iter().any(|skip| name == *skip) {
            continue;
        }
        if kind.is_dir() {
            checkout(&entry.path(), &to.join(&name));
        } else if kind.is_file() {
            std::fs::copy(entry.path(), to.join(&name)).expect("copy");
        }
    }
}

/// An edit no landing recorded is not in the store, so the hosted copy cannot
/// see it: the copy reads each prompt and generated file as the store records
/// it.
fn as_recorded(workspace: &Path) {
    let store = napl::disk::open(workspace);
    let payload = |name: &str| {
        let bytes = store.envelope(name).expect("read").expect("present");
        verify_object(name, &bytes).expect("verified").payload
    };
    let states =
        napl::objects::snapshot_states(&store, &head_of(workspace)).expect("states of the head");
    for state in states.values() {
        let state: Value = serde_json::from_slice(&payload(state)).expect("json");
        if let (Some(prompt), Some(path)) = (state["prompt"].as_str(), state["promptPath"].as_str())
        {
            std::fs::write(workspace.join(path), payload(prompt)).expect("prompt");
        }
        let Some(tree) = state["outputTree"].as_str() else {
            continue;
        };
        for (path, (blob, _)) in napl::store_view::flatten_tree(&store, tree).expect("tree") {
            std::fs::write(workspace.join(path), payload(&blob)).expect("code");
        }
    }
}

/// The same service with more time for a query: an unoptimized program can need
/// longer for a store this size than the test server gives.
fn given_time(service: &mut Service) {
    let address = format!("127.0.0.1:{}", free_port());
    let mut command = Command::new(env!("CARGO_BIN_EXE_napl-sync-api"));
    command
        .args(["serve", "--listen", &address, "--no-migrate"])
        .args(["--q-timeout", "300"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    environment(&service.infra, &mut command);
    command.env_remove("SYNC_CAS_ADMIN_DATABASE_URL");
    let _ = service.child.kill();
    let _ = service.child.wait();
    service.child = command.spawn().expect("the server starts");
    service.base = format!("http://{address}");
    let deadline = Instant::now() + Duration::from_secs(60);
    while service.try_send("GET", "/healthz", None, None).is_none() {
        assert!(Instant::now() < deadline, "the server never answered");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn differing(served: &Value, own: &Value, at: &str, found: &mut BTreeMap<String, usize>) {
    match (served, own) {
        _ if served == own => {}
        (Value::Object(left), Value::Object(right)) => {
            for key in left.keys().chain(right.keys()).collect::<BTreeSet<_>>() {
                let below = format!("{at}.{key}");
                differing(&served[key], &own[key], &below, found);
            }
        }
        (Value::Array(left), Value::Array(right)) if left.len() == right.len() => {
            for (one, other) in left.iter().zip(right) {
                differing(one, other, &format!("{at}[]"), found);
            }
        }
        _ => *found.entry(at.to_string()).or_default() += 1,
    }
}

#[test]
#[ignore = "pushes this repository's whole store, which takes minutes: run it with --ignored"]
fn hosted_q_of_a_copy_of_this_repositorys_own_store_makes_up_no_name() {
    let mut service = Service::start();
    given_time(&mut service);
    for setting in ["synchronous_commit = off", "fsync = off"] {
        service.admin_rows(&format!("alter system set {setting}"));
    }
    service.admin_rows("select pg_reload_conf()");
    let alice = project(&service);
    private_data();
    let scratch = Scratch::new("own-pending");
    let workspace = scratch.0.join("ws");
    checkout(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."),
        &workspace,
    );
    as_recorded(&workspace);
    let bob = Machine::new(&service, &scratch, &workspace, BOB);
    assert_eq!(bob.sync(&["push"], 0)["outcome"], "pushed");
    let (served, own) = (hosted(&service, &alice, "."), local(&workspace, "."));
    let mut found = BTreeMap::new();
    differing(&without_promised(served.clone()), &own, "", &mut found);
    println!("hosted and local q differ at: {found:#?}");
    assert_eq!(strangers(&workspace, &served, &own), Vec::<String>::new());
    assert_eq!(
        found.keys().collect::<Vec<_>>(),
        [".modules[].sections[].files[].lines[]"],
        "only the lines of whole claims on promised files differ"
    );
}
