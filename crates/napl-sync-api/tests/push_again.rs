#![cfg(feature = "it")]

mod common;

use common::machine::Machine;
use common::service::*;
use napl::store_view::ObjectSource;
use napl_store::store_hash::ObjectKind;
use napl_sync::app::{run, Env};
use napl_sync::auth::login;
use napl_sync::closure::{local_loader, walk, Gaps};
use napl_sync::config::config_dir;
use napl_sync::credentials::file_store;
use napl_sync::http::new_http;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

type Sent = Arc<Mutex<Vec<(String, String)>>>;

struct Relay {
    url: String,
    cut: Arc<AtomicBool>,
    seen: Sent,
}

impl Relay {
    fn before(server: &str) -> Relay {
        let upstream = server
            .strip_prefix("http://")
            .expect("plain HTTP")
            .to_string();
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let (cut, seen) = (Arc::new(AtomicBool::new(false)), Sent::default());
        let shared = (cut.clone(), seen.clone());
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let client = client.expect("a connection");
                let (upstream, (cut, seen)) = (upstream.clone(), shared.clone());
                std::thread::spawn(move || relay(client, &upstream, &cut, &seen));
            }
        });
        Relay { url, cut, seen }
    }

    fn take(&self) -> Vec<(String, String)> {
        std::mem::take(&mut self.seen.lock().expect("the log"))
    }
}

fn relay(client: TcpStream, upstream: &str, cut: &AtomicBool, seen: &Mutex<Vec<(String, String)>>) {
    let mut server = TcpStream::connect(upstream).expect("the server");
    let mut answers = server.try_clone().expect("clone");
    let mut back = client.try_clone().expect("clone");
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut answers, &mut back);
        let _ = back.shutdown(Shutdown::Write);
    });
    let mut requests = BufReader::new(client);
    loop {
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            if requests.read_line(&mut head).unwrap_or(0) == 0 {
                let _ = server.shutdown(Shutdown::Write);
                return;
            }
        }
        let length: usize = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .map(|(_, value)| value.trim().parse().expect("a length"))
            .unwrap_or(0);
        let mut body = vec![0; length];
        requests.read_exact(&mut body).expect("the whole body");
        let mut words = head.split_whitespace();
        let method = words.next().expect("a method").to_string();
        let target = words.next().expect("a target").to_string();
        seen.lock().expect("the log").push((method, target.clone()));
        if cut.load(Ordering::SeqCst) && target.ends_with(":cas") {
            let _ = server.shutdown(Shutdown::Both);
            let _ = requests.get_ref().shutdown(Shutdown::Both);
            return;
        }
        server
            .write_all(head.as_bytes())
            .and_then(|()| server.write_all(&body))
            .expect("forwarded");
    }
}

fn machine_behind(
    service: &Service,
    scratch: &Scratch,
    root: &Path,
    server: &str,
    principal: &str,
) -> Machine {
    private_data();
    let home = scratch.0.join("relayed");
    let vars = BTreeMap::from([
        (
            "XDG_CONFIG_HOME".to_string(),
            home.join("config").display().to_string(),
        ),
        (
            "XDG_DATA_HOME".to_string(),
            std::env::var("XDG_DATA_HOME").expect("the data home"),
        ),
        ("NAPL_SYNC_CREDENTIALS".to_string(), "file".to_string()),
    ]);
    std::fs::create_dir_all(root.join(".git")).expect("git");
    std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").expect("HEAD");
    let http = new_http().expect("http");
    let store = file_store(config_dir(&vars).expect("config dir"));
    login(&http, &store, server, &mut |line| {
        let code = line.rsplit(' ').next().expect("a user code");
        let (ok, said) = operator(&service.infra, &["approve", code, "--principal", principal]);
        assert!(ok, "{said}");
    })
    .expect("the device login");
    let env = Env {
        cwd: root.to_path_buf(),
        vars,
        exe: PathBuf::from("/usr/bin/napl-sync"),
    };
    let link = ["link", "--project", "p-a"].map(str::to_string);
    let linked = run(&link, &env, None);
    assert_eq!(linked.exit_code, 0, "{}", linked.body);
    Machine {
        root: root.to_path_buf(),
        env,
    }
}

struct Project {
    service: Service,
    scratch: Scratch,
    workspace: PathBuf,
    owner: String,
}

impl Project {
    fn new(label: &str) -> Project {
        let service = Service::start();
        service.provision("org-1", "p-a", ALICE);
        let owner = service.token(ALICE);
        let scratch = Scratch::new(label);
        let workspace = greeting_workspace(&scratch);
        Project {
            service,
            scratch,
            workspace,
            owner,
        }
    }

    fn amend(&self, workspace: &Path, sentences: &str) -> String {
        amend_base(workspace, &self.scratch.0, sentences)
    }

    fn held(&self, name: &str) -> bool {
        let path = format!("/v1/p/p-a/objects/{name}");
        let reply = self.service.get(&path, Some(&self.owner));
        assert!(matches!(reply.status, 200 | 404), "{}", reply.text());
        reply.status == 200
    }

    fn main(&self) -> Value {
        let reply = self
            .service
            .get("/v1/p/p-a/refs/branches/main", Some(&self.owner));
        reply.expect(200).json()["value"].clone()
    }

    #[track_caller]
    fn arrived(&self, workspace: &Path) {
        let head = head_of(workspace);
        assert_eq!(self.main(), head.as_str());
        let store = workspace.join(".napl/store");
        let closure = walk(&[head], &mut local_loader(&store), Gaps::Fail).expect("closure");
        for object in closure.objects {
            assert!(self.held(&object.name), "{}", object.name);
        }
    }
}

#[test]
fn a_client_whose_hosted_head_somebody_else_moved_pushes_again_and_goes_through() {
    let project = Project::new("moved");
    let alice = Machine::new(
        &project.service,
        &project.scratch,
        &project.workspace,
        ALICE,
    );
    let first = head_of(&project.workspace);
    alice.sync(&["push"], 0);

    let theirs = project.scratch.0.join("theirs");
    copy_tree(&project.workspace, &theirs);
    project
        .service
        .put_json(
            &format!("/v1/p/p-a/members/{BOB}"),
            &project.owner,
            json!({"role": "contributor"}),
        )
        .expect(200);
    let bob = Machine::new(&project.service, &project.scratch, &theirs, BOB);
    project.amend(&theirs, "Say hello. Wave goodbye. Bow.");
    bob.sync(&["push"], 0);
    copy_tree(
        &theirs.join(".napl/store"),
        &project.workspace.join(".napl/store"),
    );
    copy_tree(&theirs.join("crates"), &project.workspace.join("crates"));
    project.amend(&project.workspace, "Say hello. Bow.");
    assert_eq!(alice.sync(&["push"], 0)["outcome"], "pushed");
    project.arrived(&project.workspace);

    let second = project.amend(&project.workspace, "Say hello. Bow twice.");
    alice.sync(&["push"], 0);
    let reset = json!({"expected": second, "next": first, "closure": [], "reset": true,
                       "reason": "moved by somebody else"});
    project
        .service
        .cas("p-a", &project.owner, "branches/main", reset)
        .expect(200);
    let (ok, said) = operator(&project.service.infra, &["gc", "--older-than-days", "0"]);
    assert!(ok, "{said}");
    assert!(!project.held(&second), "{said}");
    assert_eq!(alice.sync(&["push"], 0)["outcome"], "pushed");
    project.arrived(&project.workspace);
}

#[test]
fn a_client_whose_push_was_cut_off_after_the_upload_pushes_again_and_goes_through() {
    let project = Project::new("cut");
    let relay = Relay::before(&project.service.base);
    let alice = machine_behind(
        &project.service,
        &project.scratch,
        &project.workspace,
        &relay.url,
        ALICE,
    );
    alice.sync(&["push"], 0);
    let first = head_of(&project.workspace);

    let second = project.amend(&project.workspace, "Say hello. Bow.");
    relay.cut.store(true, Ordering::SeqCst);
    relay.take();
    alice.sync(&["push"], 34);
    let uploads = |sent: Vec<(String, String)>| -> BTreeSet<String> {
        sent.into_iter()
            .filter(|(method, target)| {
                method == "PUT" || (method == "POST" && target.ends_with("/objects"))
            })
            .map(|(_, target)| target)
            .collect()
    };
    assert!(!uploads(relay.take()).is_empty());
    assert!(project.held(&second));
    assert_eq!(project.main(), first.as_str());

    relay.cut.store(false, Ordering::SeqCst);
    assert_eq!(alice.sync(&["push"], 0)["outcome"], "pushed");
    assert_eq!(uploads(relay.take()), BTreeSet::new());
    project.arrived(&project.workspace);
}

#[test]
fn a_client_whose_object_the_server_removed_pushes_again_and_goes_through() {
    let project = Project::new("removed");
    let alice = Machine::new(
        &project.service,
        &project.scratch,
        &project.workspace,
        ALICE,
    );
    alice.sync(&["push"], 0);
    let before = closure_of(&project.workspace).code;
    project.amend(&project.workspace, "Say hello. Bow.");
    let store = napl::disk::open(&project.workspace);
    let added: Vec<Obj> = closure_of(&project.workspace)
        .code
        .difference(&before)
        .map(|name| {
            let bytes = store.envelope(name).expect("read").expect("present");
            (name.clone(), bytes)
        })
        .collect();
    assert!(!added.is_empty());
    for code in &added {
        project
            .service
            .put_object("p-a", &project.owner, code)
            .expect(201);
    }
    let refused = alice.sync(&["push"], 33);
    assert_eq!(refused["serverOutcome"], "code-not-syncable", "{refused}");
    for (name, _) in &added {
        assert!(!project.held(name));
    }
    assert_eq!(alice.sync(&["push"], 0)["outcome"], "pushed");
    project.arrived(&project.workspace);
}

fn name_of(workspace: &Path, kind: ObjectKind) -> String {
    let store = workspace.join(".napl/store");
    let head = head_of(workspace);
    let closure = walk(&[head], &mut local_loader(&store), Gaps::Fail).expect("closure");
    let found = closure.objects.iter().find(|object| object.kind == kind);
    found.expect("an object of the kind").name.clone()
}

impl Project {
    fn lose(&self, name: &str, complete_marks: bool) {
        self.service.admin_rows(&format!(
            "delete from objects where project='p-a' and hash='{name}' returning hash"
        ));
        if complete_marks {
            self.service
                .admin_rows("delete from closed where project='p-a' returning hash");
        }
        assert!(!self.held(name));
    }

    fn empty_checkout(&self, label: &str) -> Machine {
        let root = self.scratch.0.join(label);
        std::fs::create_dir_all(root.join(".napl")).expect("a checkout");
        Machine::new(&self.service, &self.scratch, &root, ALICE)
    }
}

#[test]
fn a_push_repairs_a_server_that_lost_an_object() {
    let project = Project::new("lost");
    let alice = Machine::new(
        &project.service,
        &project.scratch,
        &project.workspace,
        ALICE,
    );
    alice.sync(&["push"], 0);
    let state = name_of(&project.workspace, ObjectKind::ModuleState);

    project.lose(&state, false);
    assert_eq!(alice.sync(&["push"], 0)["outcome"], "up-to-date");
    assert!(!project.held(&state));
    let pulled = project.empty_checkout("before").sync(&["pull"], 25);
    let detail = pulled["detail"].as_str().expect("a detail");
    assert!(detail.contains(&state), "{pulled}");
    assert!(detail.contains("napl-sync push --recheck"), "{pulled}");
    assert_eq!(alice.sync(&["push", "--recheck"], 0)["outcome"], "pushed");
    assert!(project.held(&state));
    project.empty_checkout("after").sync(&["pull"], 0);

    project.lose(&state, true);
    project.amend(&project.workspace, "Say hello. Bow.");
    assert_eq!(alice.sync(&["push"], 0)["outcome"], "pushed");
    assert!(project.held(&state));
    project.arrived(&project.workspace);

    let land = |id: &str, text: &str| {
        let (_, decision) = approve(&project.workspace, id, text, "principal:alice");
        alice.decided_here(&decision);
        project.amend(&project.workspace, text);
        alice.sync(&["push"], 0);
    };
    land("p-1", "Say hello. Bow. Smile.");
    let rows = project
        .service
        .admin_rows("select hash from objects where project='p-a' and kind='provenance'");
    let record: String = rows.first().expect("a landing record").get(0);
    project.lose(&record, false);
    land("p-2", "Say hello. Bow. Smile. Wave.");
    assert!(project.held(&record));
    project.arrived(&project.workspace);
}
