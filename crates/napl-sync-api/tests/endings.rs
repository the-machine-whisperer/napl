#![cfg(feature = "it")]

mod common;

use common::service::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Barrier, Mutex};
use std::time::{Duration, Instant};

fn put_member(service: &Service, token: &str, project: &str, name: &str, role: &str) -> Reply {
    let path = format!("/v1/p/{project}/members/{name}");
    service.put_json(&path, token, json!({"role": role}))
}

fn remove(service: &Service, token: &str, project: &str, name: &str) -> Reply {
    let path = format!("/v1/p/{project}/members/{name}");
    service.send("DELETE", &path, Some(token), None)
}

fn mint(service: &Service, token: &str, project: &str, role: &str) -> String {
    let path = format!("/v1/p/{project}/tokens");
    let grant = service.post(&path, Some(token), json!({"role": role}));
    text(&grant.expect(200).json(), "token")
}

fn refresh(service: &Service, token: &str) -> Reply {
    service.post("/v1/auth/refresh", None, json!({"refreshToken": token}))
}

fn sign_out(service: &Service, token: &str) -> Reply {
    service.post("/v1/auth/revoke", Some(token), json!({}))
}

fn refs(service: &Service, token: &str, project: &str) -> u16 {
    let path = format!("/v1/p/{project}/refs");
    service.get(&path, Some(token)).status
}

fn count(service: &Service, sql: &str) -> i64 {
    service.admin_rows(sql)[0].get(0)
}

fn execute(service: &Service, sql: &str) {
    service.runtime.block_on(async {
        let (client, connection) =
            tokio_postgres::connect(&service.infra.admin_url(), tokio_postgres::NoTls)
                .await
                .expect("admin");
        tokio::spawn(connection);
        client.batch_execute(sql).await.expect("runs");
    });
}

fn text(value: &Value, field: &str) -> String {
    value[field].as_str().expect(field).to_string()
}

fn invited(service: &Service, token: &str, project: &str, name: &str) -> String {
    let body = json!({"principal": name, "role": "contributor"});
    let path = format!("/v1/p/{project}/invitations");
    text(
        &service.post(&path, Some(token), body).expect(200).json(),
        "url",
    )
}

fn accept(service: &Service, url: &str, code: &str) -> u16 {
    let token = url.split_once("invitation=").expect("an invitation").1;
    service.runtime.block_on(async {
        service
            .http
            .post(format!("{}/app/join", service.base))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("invitation={token}&code={code}"))
            .send()
            .await
            .expect("the server answers")
            .status()
            .as_u16()
    })
}

fn number(name: &str) -> i32 {
    let digest = napl_sync_api::envelope::sha256_hex(name.as_bytes());
    u32::from_str_radix(&digest[..8], 16).expect("a number") as i32
}

/// A name whose lock has its number at about this place, 0 lowest, 1 highest.
fn name_at(place: f64) -> String {
    (0..)
        .map(|n: u32| format!("n{n}@example.org"))
        .find(|name| {
            let at = (f64::from(number(name)) - f64::from(i32::MIN)) / 4_294_967_296.0;
            (at - place).abs() < 0.005
        })
        .expect("a name")
}

fn set_to(name: &str, otherwise: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| otherwise.to_string())
}

struct Stops<'a>(&'a AtomicBool);

impl Drop for Stops<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// When each request was sent and how it was answered.
type Seen = Mutex<Vec<(Instant, u16)>>;

fn accepted_since(seen: &Seen, since: Instant) -> usize {
    let seen = seen.lock().expect("what was seen");
    let late = |(sent, status): &&(Instant, u16)| *sent > since && *status < 300;
    seen.iter().filter(late).count()
}

/// Every ending of the row, as `what status milliseconds`, and whether each was
/// accepted at once and held.
fn endings_beside_a_row_of_busy_names(owner_at: f64, about_the_caller_too: bool) {
    let service = &Service::start();
    let owner = &name_at(owner_at);
    let levels: Vec<usize> = set_to("LEVELS", "3,3,2")
        .split(',')
        .filter_map(|many| many.parse().ok())
        .collect();
    let row: Vec<String> = (0..=levels.len())
        .map(|place| name_at(0.3 + 0.1 * place as f64))
        .collect();
    let beside = name_at(0.25);
    let member = &row[0];
    if set_to("FAST", "") == "yes" {
        for setting in ["synchronous_commit", "fsync", "full_page_writes"] {
            execute(service, &format!("alter system set {setting} = off"));
        }
        execute(service, "select pg_reload_conf()");
    }
    service.provision("org-1", "p-a", owner);
    let alice = &service.token(owner);
    put_member(service, alice, "p-a", member, "contributor").expect(200);
    let held = &service.token(member);
    let spare: Vec<String> = (0..4).map(|_| service.token(member)).collect();
    let mut changes: Vec<(String, String, String)> = Vec::new();
    for (level, many) in levels.iter().enumerate() {
        let acting = service.token(&row[level + 1]);
        for turn in 0..*many {
            let project = format!("p-x{level}-{turn}");
            service.provision("org-2", &project, &row[level + 1]);
            let mut about = vec![row[level].clone()];
            if set_to("CONTROL", "") == "yes" && level == 0 {
                about = vec![beside.clone()];
            }
            if about_the_caller_too && level == 0 {
                about.push(owner.clone());
            }
            changes.extend(
                about
                    .into_iter()
                    .map(|name| (project.clone(), name, acting.clone())),
            );
        }
    }
    let codes = || execute(service, "delete from device_codes");
    codes();
    let terminals: usize = set_to("REFRESH", "14").parse().expect("a number");
    let last = row.last().expect("a last name");
    let terminals: Vec<Value> = (0..terminals)
        .map(|lane| {
            if lane % 15 == 14 {
                codes();
            }
            service.sign_in(last)
        })
        .collect();
    codes();
    let rounds: usize = set_to("REMOVALS", "1").parse().expect("a number");
    let stop = &AtomicBool::new(false);
    let (reads, writes) = (&Seen::default(), &Seen::default());
    let traffic = &Mutex::new(BTreeMap::<u16, usize>::new());
    let sent = |status: u16| *traffic.lock().expect("traffic").entry(status).or_default() += 1;
    let sent = &sent;
    let load = || {
        let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
        load.split(' ').next().unwrap_or_default().to_string()
    };
    println!("ROW levels {levels:?}, terminals {}, owner at {owner_at}, about the caller too {about_the_caller_too}, load {}", terminals.len(), load());
    let mut said: Vec<String> = Vec::new();
    let mut wrong: Vec<String> = Vec::new();
    std::thread::scope(|scope| {
        let _stops = Stops(stop);
        for (project, about, token) in &changes {
            scope.spawn(move || {
                for turn in 0.. {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let role = ["reviewer", "contributor"][turn % 2];
                    sent(put_member(service, token, project, about, role).status);
                }
            });
        }
        for tokens in &terminals {
            scope.spawn(move || {
                let mut token = text(tokens, "refreshToken");
                while !stop.load(Ordering::Relaxed) {
                    let body = json!({"refreshToken": token});
                    let reply = service.post("/v1/auth/refresh", None, body);
                    sent(reply.status);
                    if reply.status == 200 {
                        token = text(&reply.json(), "refreshToken");
                    }
                }
            });
        }
        scope.spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let at = Instant::now();
                let status = refs(service, held, "p-a");
                reads.lock().expect("reads").push((at, status));
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        scope.spawn(move || {
            for turn in 0.. {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let at = Instant::now();
                let object = decision(&format!("{turn:064x}"), "approved", "somebody");
                let status = service.put_object("p-a", held, &object).status;
                writes.lock().expect("writes").push((at, status));
            }
        });
        std::thread::sleep(Duration::from_secs(2));
        let mut one = |what: &str, wanted: u16, act: &dyn Fn() -> u16| -> Instant {
            let from = Instant::now();
            let status = act();
            let took = from.elapsed().as_millis();
            let line = format!("{what} {status} {took}");
            if status != wanted || took >= 3000 {
                wrong.push(line.clone());
            }
            said.push(line);
            from
        };
        for turn in 0..10 {
            let role = ["reviewer", "contributor"][turn % 2];
            one("role", 200, &|| {
                put_member(service, alice, "p-a", member, role).status
            });
        }
        for token in &spare {
            one("sign-out", 204, &|| sign_out(service, token).status);
            if refs(service, token, "p-a") != 401 {
                panic!("a signed out terminal reads");
            }
        }
        let theirs = format!("select count(*) from decision_uploads where principal = '{member}'");
        for round in 0..rounds {
            if round > 0 {
                put_member(service, alice, "p-a", member, "contributor").expect(200);
                std::thread::sleep(Duration::from_millis(300));
            }
            let from = one("removal", 204, &|| {
                remove(service, alice, "p-a", member).status
            });
            let answered = Instant::now();
            let written = count(service, &theirs);
            assert!(written > 0, "the member wrote nothing");
            std::thread::sleep(Duration::from_millis(1200));
            assert_eq!(accepted_since(reads, answered), 0, "reads after the answer");
            assert_eq!(
                accepted_since(writes, answered),
                0,
                "writes after the answer"
            );
            assert_eq!(count(service, &theirs), written, "rows after the answer");
            let late = accepted_since(reads, from + Duration::from_secs(1));
            assert_eq!(late, 0, "reads a second after the request");
        }
        for args in [
            vec![
                "provision",
                "--org",
                "org-1",
                "--project",
                "p-a",
                "--owner",
                member,
            ],
            vec!["erase", "--principal", member],
        ] {
            let from = Instant::now();
            let (ok, why) = operator(&service.infra, &args);
            println!(
                "ROW {} {ok} {} ms {}",
                args[0],
                from.elapsed().as_millis(),
                if ok { "" } else { &why }
            );
            assert!(ok, "{args:?}: {why}");
        }
    });
    println!("ROW {said:?}");
    println!(
        "ROW traffic {:?}, load {}",
        traffic.lock().expect("traffic"),
        load()
    );
    assert_eq!(wrong, Vec::<String>::new());
    let deadlocks = "select deadlocks from pg_stat_database where datname = current_database()";
    assert_eq!(count(service, deadlocks), 0);
}

/// A25, as the verifier's A1 has it: friends change a role of the member, and of
/// each other, in projects of their own, and the last of them refreshes many
/// terminals. The owner's name has the lower number.
#[test]
fn a_row_of_busy_names_does_not_hold_off_an_ending() {
    let owner_at = set_to("OWNER_AT", "0.05").parse().expect("a place");
    endings_beside_a_row_of_busy_names(owner_at, set_to("BOTH", "") == "yes");
}

/// The same with the owner's name last, and the row about both names.
#[test]
fn a_row_of_busy_names_about_the_caller_does_not_hold_off_an_ending() {
    endings_beside_a_row_of_busy_names(0.95, true);
}

fn slow(service: &Service, seconds: f32, tables: &[&str]) {
    let mut sql = format!(
        "create function slow() returns trigger as $$ begin perform pg_sleep({seconds}); return new; end; $$ language plpgsql;"
    );
    for table in tables {
        sql += &format!(
            "create trigger slow before insert on {table} for each row execute function slow();"
        );
    }
    execute(service, &sql);
}

/// alice owns p-a, bob contributes.
fn owner_and_member() -> (Service, String, String) {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = service.token(ALICE);
    put_member(&service, &alice, "p-a", BOB, "contributor").expect(200);
    let bob = service.token(BOB);
    (service, alice, bob)
}

/// Ends somebody's access while a write of theirs is in flight, and says whether
/// a read of theirs was refused before that write was over. The answer never comes
/// before it.
fn refused_while_in_flight(
    service: &Service,
    turn: &mut usize,
    token: &str,
    end: &(dyn Fn() -> u16 + Sync),
) -> bool {
    let object = decision(&format!("{:064x}", *turn), "approved", "somebody");
    *turn += 1;
    let inside = format!(
        "select count(*) from pg_locks l join pg_stat_activity a on a.pid = l.pid \
         where a.wait_event = 'PgSleep' and l.locktype = 'advisory' and l.classid = 3 and l.objid::bigint = {}",
        number(BOB) as u32
    );
    std::thread::scope(|scope| {
        let writing = scope.spawn(move || service.put_object("p-a", token, &object).status);
        while count(service, &inside) == 0 {
            if writing.is_finished() {
                return false;
            }
        }
        let ending = scope.spawn(end);
        loop {
            let answered = ending.is_finished();
            if refs(service, token, "p-a") != 200 {
                break;
            }
            assert!(!answered, "read after the answer");
        }
        let answered = ending.is_finished();
        let in_flight = count(service, &inside) > 0;
        assert!(
            !(answered && in_flight),
            "answered while a write was in flight"
        );
        assert!((200..=204).contains(&ending.join().expect("the ending")));
        assert_eq!(writing.join().expect("the write"), 201);
        in_flight
    })
}

/// A25 (a) and (b), A32: each kind of ending takes the access away at once, and
/// answers when the write that was let in before is over. One that missed the
/// moment on a busy host is asked again.
#[test]
fn an_ending_takes_effect_before_it_waits_for_what_is_in_flight() {
    let (service, alice, _) = &owner_and_member();
    slow(service, 0.7, &["decision_uploads"]);
    let mut turn = 0;
    let mut each = |what: &str, minted: bool, end: &(dyn Fn(&str) -> u16 + Sync)| {
        let seen = (0..5).any(|_| {
            put_member(service, alice, "p-a", BOB, "owner").expect(200);
            let mut token = service.token(BOB);
            if minted {
                token = mint(service, &token, "p-a", "reviewer");
            }
            refused_while_in_flight(service, &mut turn, &token, &|| end(&token))
        });
        assert!(seen, "{what}: no read was refused while it waited");
    };
    each("removal", false, &|_| {
        remove(service, alice, "p-a", BOB).status
    });
    each("demotion", true, &|_| {
        put_member(service, alice, "p-a", BOB, "reviewer").status
    });
    each("sign-out", false, &|token| sign_out(service, token).status);
}

/// A25 (d): something that does not come to its end, which no request can do,
/// stays in the name. The ending gives up waiting and says what holds.
#[test]
fn an_ending_that_cannot_wait_says_that_the_access_has_ended() {
    let (service, alice, bob) = owner_and_member();
    std::thread::scope(|scope| {
        let stuck = format!(
            "begin; select pg_advisory_xact_lock_shared(3, {}); select pg_sleep(14); commit",
            number(BOB)
        );
        let service = &service;
        let stuck = scope.spawn(move || execute(service, &stuck));
        std::thread::sleep(Duration::from_millis(500));
        let refused = remove(service, &alice, "p-a", BOB).refused(503, "unavailable");
        let detail = text(&refused, "detail");
        assert!(detail.contains("the access has ended"), "{detail}");
        assert_eq!(refs(service, &bob, "p-a"), 404);
        stuck.join().expect("over");
    });
    remove(&service, &alice, "p-a", BOB).expect(204);
}

/// A25: an owner who is to lose the role fills the way to the project with
/// changes that each take their time.
#[test]
fn a_crowd_at_the_project_does_not_hold_off_an_ending() {
    let (service, alice, _) = owner_and_member();
    put_member(&service, &alice, "p-a", BOB, "owner").expect(200);
    let bob = &service.token(BOB);
    slow(&service, 0.3, &["grants"]);
    let (service, alice, stop) = (&service, &alice, &AtomicBool::new(false));
    std::thread::scope(|scope| {
        let _stops = Stops(stop);
        for _ in 0..14 {
            scope.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let body = json!({"role": "ci"});
                    service.post("/v1/p/p-a/tokens", Some(bob), body);
                }
            });
        }
        std::thread::sleep(Duration::from_secs(1));
        for (what, status) in [("demotion", 200), ("removal", 204)] {
            let from = Instant::now();
            let reply = match what {
                "demotion" => put_member(service, alice, "p-a", BOB, "contributor"),
                _ => remove(service, alice, "p-a", BOB),
            };
            assert_eq!(reply.status, status, "{what}");
            assert!(
                from.elapsed() < Duration::from_millis(1500),
                "{what} {:?}",
                from.elapsed()
            );
        }
    });
}

/// Names were owned before, which kept these two apart.
#[test]
fn a_new_name_goes_to_one_of_two_links_that_are_accepted_at_once() {
    let service = &Service::start();
    for project in ["p-a", "p-c"] {
        service.provision("org-1", project, ALICE);
    }
    let alice = &service.token(ALICE);
    for turn in 0..8 {
        let name = format!("new{turn}@example.org");
        let links = ["p-a", "p-c"].map(|project| invited(service, alice, project, &name));
        let codes = [service.device_code(), service.device_code()];
        let start = &Barrier::new(2);
        let answers = std::thread::scope(|scope| {
            let accepting: Vec<_> = links
                .iter()
                .zip(&codes)
                .map(|(link, (_, code))| {
                    scope.spawn(move || {
                        start.wait();
                        accept(service, link, code)
                    })
                })
                .collect();
            let mut answers: Vec<u16> = accepting
                .into_iter()
                .map(|one| one.join().expect("an answer"))
                .collect();
            answers.sort();
            answers
        });
        assert_eq!(answers, [200, 403], "{name}");
        let signed_in = codes
            .iter()
            .filter(|(device, _)| service.poll(device).status == 200);
        assert_eq!(signed_in.count(), 1, "{name}");
        execute(service, "delete from device_codes");
    }
}

/// Each removal still sees the other membership, and the sign-in that is limited
/// to the org ends all the same.
#[test]
fn removals_from_the_last_two_projects_of_an_org_at_once_end_the_sign_in() {
    let service = &Service::start();
    for project in ["p-a", "p-c"] {
        service.provision("org-1", project, ALICE);
    }
    let alice = &service.token(ALICE);
    for turn in 0..8 {
        let name = &format!("new{turn}@example.org");
        let (device, code) = service.device_code();
        assert_eq!(
            accept(service, &invited(service, alice, "p-a", name), &code),
            200
        );
        let theirs = text(&service.poll(&device).expect(200).json(), "accessToken");
        put_member(service, alice, "p-c", name, "reviewer").expect(200);
        let start = &Barrier::new(2);
        std::thread::scope(|scope| {
            for project in ["p-a", "p-c"] {
                scope.spawn(move || {
                    start.wait();
                    remove(service, alice, project, name).expect(204);
                });
            }
        });
        put_member(service, alice, "p-a", name, "reviewer").expect(200);
        assert_eq!(refs(service, &theirs, "p-a"), 401, "{name}");
        execute(service, "delete from device_codes");
    }
}

/// A26 (M2): somebody goes on uploading decisions that name the person.
#[test]
fn an_erasure_ends_while_somebody_goes_on_naming_the_person() {
    let (service, alice, bob) = owner_and_member();
    put_member(&service, &alice, "p-a", CAROL, "contributor").expect(200);
    let carol = &service.token(CAROL);
    let before: Vec<Obj> = (0..20)
        .map(|turn| decision(&format!("{turn:064x}"), "approved", BOB))
        .collect();
    service.upload("p-a", &bob, &before);
    let hashes: Vec<String> = before
        .iter()
        .map(|object| format!("'{}'", object.0))
        .collect();
    let (service, stop) = (&service, &AtomicBool::new(false));
    std::thread::scope(|scope| {
        let _stops = Stops(stop);
        for lane in 1..9u64 {
            scope.spawn(move || {
                for turn in 0u64.. {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let object = decision(&format!("{lane:032x}{turn:032x}"), "approved", BOB);
                    service.put_object("p-a", carol, &object);
                }
            });
        }
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                put_member(service, &alice, "p-a", BOB, "reviewer");
            }
        });
        std::thread::sleep(Duration::from_secs(1));
        for _ in 0..2 {
            let (ok, said) = operator(&service.infra, &["erase", "--principal", BOB]);
            assert!(ok, "{said}");
        }
    });
    let named = format!(
        "select count(*) from decisions where position('{BOB}' in declared_principal) > 0 and hash in ({})",
        hashes.join(",")
    );
    assert_eq!(count(service, &named), 0);
    assert_eq!(count(service, "select count(*) from erasures"), 0);
}

/// A26 (M3): objects that name many others, collected in lots that are weighed.
#[test]
fn a_lot_of_a_gc_is_as_large_as_its_edges_allow() {
    let service = Service::start();
    service.provision("org-1", "p-a", ALICE);
    execute(
        &service,
        "insert into objects (org, project, hash, kind, size, uploaded_by, unreachable_since) \
             select 'org-1', 'p-a', lpad(to_hex(n), 64, '0'), 'blob', 1, 'x', now() - interval '40 days' from generate_series(1, 300) n; \
         insert into edges (org, project, src, dst, role, promisable) \
             select 'org-1', 'p-a', lpad(to_hex(n), 64, '0'), 'e' || lpad(to_hex(e), 63, '0'), 'parent', false from generate_series(1, 300) n, generate_series(1, 1000) e; \
         create table lots (at bigserial, edges bigint); \
         create function lot() returns trigger as $$ begin insert into lots (edges) select count(*) from gone; return null; end; $$ language plpgsql; \
         create trigger lot after delete on edges referencing old table as gone for each statement execute function lot();",
    );
    let (ok, said) = operator(&service.infra, &["gc"]);
    assert!(ok && said.contains("deleted 300"), "{said}");
    let first = count(
        &service,
        "select edges from lots where edges > 0 order by at limit 1",
    );
    let largest = count(&service, "select max(edges) from lots");
    assert_eq!(first, 1000);
    assert!(largest <= 20_000, "{largest}");
}

/// A26 (M6).
#[test]
fn an_erasure_that_is_open_is_named_by_whatever_it_stops() {
    let (service, _, _) = owner_and_member();
    let open = "the erasure of bob@example.org is not finished";
    execute(
        &service,
        "insert into erasures (principal, tombstone) values ('bob@example.org', 'erased:0')",
    );
    let (_, code) = service.device_code();
    let provision = [
        "provision",
        "--org",
        "org-1",
        "--project",
        "p-a",
        "--owner",
        BOB,
    ];
    for command in [&["approve", &code, "--principal", BOB][..], &provision] {
        let (ok, said) = operator(&service.infra, command);
        assert!(!ok && said.contains(open), "{said}");
    }
    assert_eq!(
        count(
            &service,
            "select count(*) from members where role = 'owner'"
        ),
        1
    );
    let (ok, said) = operator_with_errors(&service, &["gc"]);
    assert!(ok && said.contains(open), "{said}");
}

fn operator_with_errors(service: &Service, args: &[&str]) -> (bool, String) {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_napl-sync-api"));
    command.args(args);
    environment(&service.infra, &mut command);
    let output = command.output().expect("runs");
    let said = [output.stdout, output.stderr].concat();
    (
        output.status.success(),
        String::from_utf8_lossy(&said).into_owned(),
    )
}

/// Holds an advisory lock for some seconds, as something slow would.
fn holds(service: &Service, space: i32, key: &str, seconds: f32) {
    hold(service, "", space, key, seconds);
}

/// The same as one of several who share it.
fn holds_shared(service: &Service, space: i32, key: &str, seconds: f32) {
    hold(service, "_shared", space, key, seconds);
}

fn hold(service: &Service, how: &str, space: i32, key: &str, seconds: f32) {
    let lock = format!(
        "begin; select pg_advisory_xact_lock{how}({space}, {}); select pg_sleep({seconds}); commit",
        number(key)
    );
    execute(service, &lock);
}

fn connections(service: &Service) -> i64 {
    count(
        service,
        "select count(*) from pg_stat_activity where usename = 'napl_sync_service'",
    )
}

/// Sends the same requests from many lanes until told to stop, and hangs up when
/// one takes long.
fn crowd(
    lanes: usize,
    stop: &AtomicBool,
    send: impl Fn(&reqwest::Client, usize) -> reqwest::RequestBuilder,
) {
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    runtime.block_on(async {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(400))
            .build()
            .expect("a client");
        while !stop.load(Ordering::Relaxed) {
            let sent: Vec<_> = (0..lanes)
                .map(|lane| tokio::spawn(send(&http, lane).send()))
                .collect();
            for one in sent {
                let _ = one.await;
            }
        }
    });
}

/// Signs somebody in in a browser and gives its cookie.
fn browser_of(service: &Service, name: &str) -> String {
    browser_by(service, &service.token(name))
}

/// A browser session made from a sign-in, and so limited as that one is.
fn browser_by(service: &Service, token: &str) -> String {
    let link = service.post("/v1/auth/web-links", Some(token), json!({}));
    let link = text(&link.expect(200).json(), "url");
    service.runtime.block_on(async {
        let redeem = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("a client")
            .post(format!("{}/app/sign-in", service.base))
            .body(format!(
                "token={}",
                link.split_once("token=").expect("a token").1
            ));
        let answer = redeem.send().await.expect("the server answers");
        let set = answer.headers()["set-cookie"].to_str().expect("a cookie");
        set.split(';').next().expect("a cookie").to_string()
    })
}

fn browser_leaves(service: &Service, cookie: &str) -> u16 {
    service.runtime.block_on(async {
        let out = service
            .http
            .post(format!("{}/app/sign-out", service.base))
            .header("cookie", cookie);
        out.send()
            .await
            .expect("the server answers")
            .status()
            .as_u16()
    })
}

/// A29: bob's token fell into other hands. What it made revokes itself, more than
/// one line holds, while every ending of bob's takes its time, and one of his used
/// refresh tokens is sent by many at once. Bob was let in by an owner's link, so
/// his own sign-ins and the tokens made from them are of one org and their lines
/// are told apart only by what came.
#[test]
fn what_others_hold_of_a_person_does_not_hold_off_their_way_out() {
    let service = &Service::start();
    service.provision("org-1", "p-a", ALICE);
    let alice = &service.token(ALICE);
    let (device, code) = service.device_code();
    let link = invited(service, alice, "p-a", BOB);
    assert_eq!(accept(service, &link, &code), 200);
    let bob = text(&service.poll(&device).expect(200).json(), "accessToken");
    put_member(service, alice, "p-a", BOB, "owner").expect(200);
    let first = mint(service, &bob, "p-a", "owner");
    let made: Vec<String> = (0..70)
        .map(|_| mint(service, &first, "p-a", "reviewer"))
        .collect();
    let again = || {
        let (device, code) = service.device_code();
        let approved = json!({"userCode": code});
        let path = "/v1/auth/device/approve";
        service.post(path, Some(&bob), approved).expect(204);
        service.poll(&device).expect(200).json()
    };
    let used: Vec<String> = (0..2)
        .map(|_| {
            let used = text(&again(), "refreshToken");
            refresh(service, &used).expect(200);
            used
        })
        .collect();
    let stays = text(&again(), "accessToken");
    let browser = browser_by(service, &bob);
    let ends: [(&str, u16, &(dyn Fn() -> u16 + Sync)); 4] = [
        ("sign-out", 204, &|| sign_out(service, &bob).status),
        ("browser", 200, &|| browser_leaves(service, &browser)),
        ("reuse", 401, &|| refresh(service, &used[1]).status),
        ("first token", 204, &|| sign_out(service, &first).status),
    ];
    let refused = &AtomicUsize::new(0);
    std::thread::scope(|scope| {
        scope.spawn(|| holds_shared(service, 3, BOB, 1.5));
        std::thread::sleep(Duration::from_millis(300));
        for token in &made {
            scope.spawn(move || {
                let status = sign_out(service, token).status;
                refused.fetch_add(usize::from(status == 503), Ordering::Relaxed);
            });
        }
        for _ in 0..60 {
            scope.spawn(|| assert_eq!(refresh(service, &used[0]).status, 401));
        }
        std::thread::sleep(Duration::from_millis(400));
        for (what, wanted, end) in ends {
            scope.spawn(move || {
                let from = Instant::now();
                let status = end();
                assert!(
                    status == wanted && from.elapsed() < Duration::from_secs(3),
                    "{what}: {status} {:?}",
                    from.elapsed()
                );
            });
        }
    });
    assert!(
        refused.load(Ordering::Relaxed) > 0,
        "the crowd never filled its line"
    );
    assert_eq!(refs(service, &stays, "p-a"), 200);
    assert_eq!(count(service, "select count(*) from chains c join standings s on s.id = c.standing where s.principal = 'bob@example.org'"), 1);
}

/// A36: a name is one across the server. Dave, who owns another org, invites
/// bob's there, signs in under it and keeps its lines there full. Every ending
/// bob asks for goes through at the first try all the same.
#[test]
fn what_is_done_with_a_name_in_another_org_holds_off_none_of_its_endings() {
    let (service, alice, _) = &owner_and_member();
    put_member(service, alice, "p-a", BOB, "owner").expect(200);
    put_member(service, alice, "p-a", CAROL, "contributor").expect(200);
    let bob = &service.token(BOB);
    let first = &mint(service, bob, "p-a", "owner");
    service.provision("org-9", "p-m", DAVE);
    let dave = &service.token(DAVE);
    let (device, code) = service.device_code();
    let link = invited(service, dave, "p-m", BOB);
    assert_eq!(accept(service, &link, &code), 200);
    let hers = &text(&service.poll(&device).expect(200).json(), "accessToken");
    put_member(service, dave, "p-m", BOB, "owner").expect(200);
    let made: Vec<String> = (0..60)
        .map(|_| mint(service, hers, "p-m", "reviewer"))
        .collect();
    let held = format!(
        "begin; select pg_advisory_xact_lock(8, {}); \
         select 1 from grants where org = 'org-9' for update; select pg_sleep(4); commit",
        number("p-m")
    );
    let (removals, revocations) = &(AtomicUsize::new(0), AtomicUsize::new(0));
    std::thread::scope(|scope| {
        scope.spawn(move || execute(service, &held));
        std::thread::sleep(Duration::from_millis(500));
        for (turn, token) in made.iter().enumerate() {
            scope.spawn(move || {
                let status = remove(service, hers, "p-m", &format!("no{turn}@example.org")).status;
                removals.fetch_add(usize::from(status == 503), Ordering::Relaxed);
            });
            scope.spawn(move || {
                let status = sign_out(service, token).status;
                revocations.fetch_add(usize::from(status == 503), Ordering::Relaxed);
            });
        }
        let since = Instant::now();
        while removals.load(Ordering::Relaxed) == 0 || revocations.load(Ordering::Relaxed) == 0 {
            assert!(
                since.elapsed() < Duration::from_secs(2),
                "her lines never filled"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let ends: [(&str, u16, &(dyn Fn() -> u16 + Sync)); 3] = [
            ("removal", 204, &|| {
                remove(service, bob, "p-a", CAROL).status
            }),
            ("first token", 204, &|| sign_out(service, first).status),
            ("sign-out", 204, &|| sign_out(service, bob).status),
        ];
        for (what, wanted, end) in ends {
            let from = Instant::now();
            let status = end();
            assert!(
                status == wanted && from.elapsed() < Duration::from_secs(3),
                "{what}: {status} {:?}",
                from.elapsed()
            );
        }
    });
    assert_eq!(refs(service, bob, "p-a"), 401);
    assert_eq!(refs(service, hers, "p-m"), 200);
}

/// Sends a signal to a process of the database.
fn signal(service: &Service, signal: &str, process: i32) {
    let port = service.infra.pg.rsplit_once(':').expect("a port").1;
    let port = format!("publish={port}");
    let docker = |args: &[&str]| {
        let ran = std::process::Command::new("docker").args(args).output();
        let ran = ran.expect("docker runs");
        assert!(ran.status.success(), "{ran:?}");
        String::from_utf8_lossy(&ran.stdout).trim().to_string()
    };
    let container = docker(&["ps", "-q", "--filter", &port]);
    docker(&["exec", &container, "kill", signal, &process.to_string()]);
}

/// A30: the database's process behind the connection that finds out who asks stops
/// in the middle of the statement and says nothing more. The test holds the lock
/// that the statement waits for until the process is stopped.
#[test]
fn a_silent_database_process_does_not_stop_endings() {
    let (service, alice, bob) = &owner_and_member();
    let (holder, looker) = (&admin(service), &admin(service));
    said(
        service,
        holder,
        "begin; set local transaction_timeout = '20s'; lock table grants in access exclusive mode",
    );
    std::thread::scope(|scope| {
        let caught = scope.spawn(move || {
            let status = sign_out(service, "nothing").status;
            (status, Instant::now())
        });
        let waiting = "select pid from pg_stat_activity where usename = 'napl_sync_service' and wait_event_type = 'Lock'";
        let since = Instant::now();
        let process: i32 = loop {
            let found = service.runtime.block_on(looker.query_opt(waiting, &[]));
            if let Some(row) = found.expect("looks") {
                break row.get(0);
            }
            assert!(
                since.elapsed() < Duration::from_secs(15),
                "the question never waited"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        signal(service, "-STOP", process);
        let stopped = Instant::now();
        said(service, holder, "commit");
        assert_eq!(sign_out(service, bob).status, 204);
        assert!(stopped.elapsed() < Duration::from_secs(6));
        let (status, answered) = caught.join().expect("the one caught");
        assert!(status == 401 && answered.duration_since(stopped) < Duration::from_secs(6));
        let since = Instant::now();
        assert_eq!(remove(service, alice, "p-a", BOB).status, 204);
        assert!(since.elapsed() < Duration::from_secs(3));
        signal(service, "-CONT", process);
    });
}

/// A31: a login of the database without a right on any table.
#[test]
fn only_the_service_asks_the_database_who_asks() {
    let (service, alice, _) = &owner_and_member();
    service.provision("org-1", "p-c", ALICE);
    let token = mint(service, alice, "p-a", "reviewer");
    execute(
        service,
        "create role guest login password 'guest'; update projects set frozen = true",
    );
    let asks = |project: &str| {
        format!(
            "select role is not null, frozen, about_a_member from who_asks(array['{}'], array['{project}'], array['{ALICE}'])",
            napl_sync_api::envelope::sha256_hex(token.as_bytes())
        )
    };
    let refused = service.runtime.block_on(async {
        let mut guest: tokio_postgres::Config = service.infra.admin_url().parse().expect("a url");
        let (client, connection) = guest
            .user("guest")
            .password("guest")
            .connect(tokio_postgres::NoTls)
            .await
            .expect("the guest logs in");
        tokio::spawn(connection);
        let refused = client.query(&asks("p-a"), &[]).await;
        refused.err().and_then(|error| error.code().cloned())
    });
    assert_eq!(
        refused,
        Some(tokio_postgres::error::SqlState::INSUFFICIENT_PRIVILEGE)
    );
    for (project, told) in [("p-a", true), ("p-c", false)] {
        let row = &service.admin_rows(&asks(project))[0];
        let said: [bool; 3] = [row.get(0), row.get(1), row.get(2)];
        assert_eq!(said, [told; 3], "{project}");
    }
}

/// A27: every connection for everybody is taken by requests that need no sign-in,
/// others ask for endings with nothing that holds, and an owner of another
/// project fills their own line. Each kind of ending goes through at once.
#[test]
fn a_crowd_does_not_take_the_connections_of_an_ending() {
    let (service, _, _) = owner_and_member();
    service.provision("org-2", "p-d", DAVE);
    let dave = &service.token(DAVE);
    let (terminal, token) = (service.token(BOB), service.provision("org-1", "p-a", ALICE));
    let browser = browser_of(&service, BOB);
    let used = service.sign_in(BOB);
    let next = refresh(&service, &text(&used, "refreshToken"))
        .expect(200)
        .json();
    let home = || {
        service.runtime.block_on(async {
            let page = service
                .http
                .get(format!("{}/app", service.base))
                .header("cookie", &browser);
            page.send()
                .await
                .expect("the server answers")
                .status()
                .as_u16()
        })
    };
    assert_eq!((refs(&service, &token, "p-a"), home()), (200, 200));
    let alice = &service.token(ALICE);
    let (service, stop) = (&service, &AtomicBool::new(false));
    let base = &service.base;
    std::thread::scope(|scope| {
        let _stops = Stops(stop);
        for (space, key) in [(1, "device-codes"), (8, "p-d")] {
            scope.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    holds(service, space, key, 1.0);
                }
            });
        }
        scope.spawn(move || {
            crowd(200, stop, |http, _| {
                http.post(format!("{base}/v1/auth/device"))
                    .body(json!({"client": "napl-sync"}).to_string())
            });
        });
        scope.spawn(move || {
            crowd(200, stop, |http, lane| {
                let member = format!("{base}/v1/p/p-a/members/{BOB}");
                match lane % 3 {
                    0 => http.delete(member).bearer_auth(format!("wrong{lane}")),
                    1 => http
                        .post(format!("{base}/v1/auth/revoke"))
                        .bearer_auth(format!("wrong{lane}")),
                    _ => http
                        .delete(format!("{base}/v1/p/p-d/members/nobody{lane}"))
                        .bearer_auth(dave),
                }
            });
        });
        std::thread::sleep(Duration::from_millis(1500));
        let mut went = Vec::new();
        let mut one = |what: &str, wanted: u16, act: &dyn Fn() -> u16| {
            let from = Instant::now();
            let status = act();
            went.push(format!("{what} {status} {:?}", from.elapsed()));
            assert!(
                status == wanted && from.elapsed() < Duration::from_secs(3),
                "{went:?}"
            );
        };
        one("sign-out", 204, &|| sign_out(service, &terminal).status);
        one("token", 204, &|| sign_out(service, &token).status);
        one("reuse", 401, &|| {
            refresh(service, &text(&used, "refreshToken")).status
        });
        one("browser", 200, &|| browser_leaves(service, &browser));
        one("demotion", 200, &|| {
            put_member(service, alice, "p-a", BOB, "reviewer").status
        });
        one("removal", 204, &|| {
            remove(service, alice, "p-a", BOB).status
        });
        assert!(connections(service) <= 37, "{}", connections(service));
    });
    for (ended, status) in [
        (&terminal, 401),
        (&token, 401),
        (&text(&next, "accessToken"), 401),
    ] {
        assert_eq!(refs(service, ended, "p-a"), status);
    }
    assert_eq!(home(), 401);
}

fn minted_with(service: &Service, token: &str, role: &str) -> Reply {
    service.post("/v1/p/p-a/tokens", Some(token), json!({"role": role}))
}

/// W16 M2: revoking a token ends every token made with it, and with those, by two
/// rows. A sibling stays, and what has expired ends nothing of what it made.
#[test]
fn revoking_a_token_ends_what_was_made_with_it() {
    let (service, alice, _) = &owner_and_member();
    let first = &mint(service, alice, "p-a", "owner");
    let second = &mint(service, first, "p-a", "owner");
    let third = &mint(service, second, "p-a", "owner");
    let sibling = &mint(service, alice, "p-a", "owner");
    let of_sibling = &mint(service, sibling, "p-a", "owner");
    let expired = format!(
        "update grants set expires_at = now() where hash = '{}'",
        napl_sync_api::envelope::sha256_hex(sibling.as_bytes())
    );
    execute(service, &expired);
    assert!(operator(&service.infra, &["gc"]).0);
    assert_eq!(refs(service, of_sibling, "p-a"), 200);
    let rows = || {
        let sql = "select (select count(*) from grants) + (select count(*) from grant_branches)";
        count(service, sql)
    };
    let before = rows();
    assert_eq!(sign_out(service, first).status, 204);
    assert_eq!(before - rows(), 2);
    for ended in [first, second, third] {
        assert_eq!(refs(service, ended, "p-a"), 401);
        assert_eq!(minted_with(service, ended, "ci").status, 401);
    }
    assert_eq!(refs(service, of_sibling, "p-a"), 200);
    assert_eq!(minted_with(service, of_sibling, "ci").status, 200);
    assert!(operator(&service.infra, &["gc"]).0);
    let branches_of_nothing = "select count(*) from grant_branches b where not exists \
         (select 1 from grants g where g.branch = b.id or b.id = any(g.lineage))";
    assert_eq!(count(service, branches_of_nothing), 0);
    let dead = "select count(*) from grants g where cardinality(g.lineage) <> \
         (select count(*) from grant_branches b where b.id = any(g.lineage))";
    assert_eq!(count(service, dead), 0);
    assert_eq!(refs(service, of_sibling, "p-a"), 200);
}

/// W16 M2: a token made beside the revocation of the one it is made with, or of
/// one before that, is born ended.
#[test]
fn a_token_made_beside_a_revocation_is_born_ended() {
    let (service, alice, _) = &owner_and_member();
    for round in 0..5 {
        let first = &mint(service, alice, "p-a", "owner");
        let made = &Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(move || {
                    let mut with = first.clone();
                    for _ in 0..6 {
                        let reply = minted_with(service, &with, "owner");
                        if reply.status != 200 {
                            assert_eq!(reply.status, 401, "{}", reply.text());
                            break;
                        }
                        with = text(&reply.json(), "token");
                        made.lock().expect("made").push(with.clone());
                    }
                });
            }
            std::thread::sleep(Duration::from_millis(20 * round));
            assert_eq!(sign_out(service, first).status, 204);
        });
        for token in made.lock().expect("made").iter() {
            assert_eq!(refs(service, token, "p-a"), 401);
        }
    }
}

#[test]
fn a_row_of_tokens_made_with_one_another_is_at_most_a_hundred_long() {
    let (service, alice, _) = &owner_and_member();
    let mut last = mint(service, alice, "p-a", "owner");
    for _ in 1..100 {
        last = mint(service, &last, "p-a", "owner");
    }
    minted_with(service, &last, "ci").refused(413, "resource-limit");
    assert_eq!(refs(service, &last, "p-a"), 200);
}

/// A connection of the test's own, so that what it holds lasts until it lets go.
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

fn said(service: &Service, client: &tokio_postgres::Client, sql: &str) {
    let done = service.runtime.block_on(client.batch_execute(sql));
    done.expect("runs");
}

/// A test process may open only some files as it ships.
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

/// Connections that begin a request and say no more, the oldest first.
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

/// W16 M1: who waits for an ending keeps only so many of the server's places. Of
/// 150 removals that wait in one org at most 64 are not closed for a new
/// connection when the server is full (those that have their turn), and everybody
/// else's requests find a place.
#[test]
fn who_waits_for_an_ending_keeps_only_so_many_places() {
    more_files(8192);
    let (service, alice, _) = &owner_and_member();
    service.provision("org-9", "p-m", DAVE);
    let dave = &service.token(DAVE);
    put_member(service, dave, "p-m", CAROL, "owner").expect(200);
    let carol = &service.token(CAROL);
    let token = &mint(service, dave, "p-m", "owner");
    let http = &reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .expect("a client");
    let ask = |method: reqwest::Method, path: String, token: &str| -> u16 {
        service.runtime.block_on(async {
            let request = http.request(method, format!("{}{path}", service.base));
            let answer = request.bearer_auth(token).send().await;
            answer.map_or(0, |answer| answer.status().as_u16())
        })
    };
    let holder = &admin(service);
    said(
        service,
        holder,
        &format!("begin; select pg_advisory_xact_lock(8, {})", number("p-m")),
    );
    let (answers, answered) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        for by in [dave, carol, token] {
            for turn in 0..51 {
                let (answers, ask) = (answers.clone(), &ask);
                scope.spawn(move || {
                    let path = format!("/v1/p/p-m/members/no{turn}@example.org");
                    let _ = answers.send(ask(reqwest::Method::DELETE, path, by));
                });
            }
        }
        drop(answers);
        for _ in 0..3 {
            let refused = answered.recv_timeout(Duration::from_secs(10));
            assert_eq!(refused, Ok(503), "a line holds 50");
        }
        let mut silent = half_heads(service, 4600);
        let first = &mut silent[0];
        first
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("a timeout");
        let closed = first.read(&mut [0]);
        assert!(
            !matches!(&closed, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "the server never was full"
        );
        for (method, path, wanted) in [
            (reqwest::Method::GET, "/v1/p/p-a/refs".to_string(), 200),
            (
                reqwest::Method::DELETE,
                format!("/v1/p/p-a/members/{BOB}"),
                204,
            ),
        ] {
            let from = Instant::now();
            assert_eq!(ask(method, path.clone(), alice), wanted, "{path}");
            assert!(from.elapsed() < Duration::from_secs(3), "{path}");
        }
        said(service, holder, "commit");
        let kept = answered.iter().filter(|status| *status != 0).count();
        assert!((1..=64).contains(&kept), "{kept} kept their places");
    });
}

/// A28: what was prepared to be committed later has a lock and no process.
#[test]
fn an_ending_passes_over_a_lock_without_a_process() {
    let (service, alice, _) = &owner_and_member();
    execute(
        service,
        &format!(
            "create view public.pg_locks as select * from pg_catalog.pg_locks union all \
             select 'advisory', (select oid from pg_database where datname = current_database()), null, null, null, \
             null, null, 3, ({}::bigint & 4294967295)::text::oid, 2, '-1/7', null, 'ShareLock', true, false, null; \
             grant select on public.pg_locks to napl_sync_service; \
             alter role napl_sync_service set search_path = public, pg_catalog; \
             select pg_terminate_backend(pid) from pg_stat_activity where usename = 'napl_sync_service'",
            number(BOB)
        ),
    );
    std::thread::sleep(Duration::from_millis(200));
    remove(service, alice, "p-a", BOB).expect(204);
}

/// A28: a name is added again while the last step of its erasure runs.
#[test]
fn a_member_added_beside_the_end_of_an_erasure_is_known() {
    let (service, _, _) = owner_and_member();
    service.provision("org-1", "p-c", ALICE);
    let service = &service;
    std::thread::scope(|scope| {
        let adding = scope.spawn(move || {
            execute(
                service,
                "begin; insert into members (org, project, principal, role) values ('org-1', 'p-c', 'bob@example.org', 'reviewer'); \
                 select pg_sleep(3); commit",
            );
        });
        std::thread::sleep(Duration::from_millis(300));
        let (ok, said) = operator(&service.infra, &["erase", "--principal", BOB]);
        assert!(ok, "{said}");
        adding.join().expect("added");
    });
    for (table, column) in [
        ("members", "principal"),
        ("principals", "id"),
        ("org_people", "principal"),
    ] {
        let rows = format!("select count(*) from {table} where {column} = '{BOB}'");
        assert_eq!(count(service, &rows), 1, "{table}");
    }
    assert_eq!(count(service, "select count(*) from erasures"), 0);
}
