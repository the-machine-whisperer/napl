#![cfg(unix)]

mod common;
#[path = "common/repo.rs"]
mod repo;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use common::{injected_event_id, scratch, write, Scratch};
use napl::event_store::{layout, record, ulid};
use repo::{git, run, workspace, NAPL};
use serde_json::{json, Value};

const DAY_MILLIS: u64 = 24 * 60 * 60 * 1000;
const DEAD: &str = "2147483646";
const HELD_FOR: Duration = Duration::from_millis(2500);

struct Machine {
    scratch: Scratch,
    data: PathBuf,
}

impl Machine {
    fn new(label: &str) -> Machine {
        let scratch = scratch(label);
        let data = scratch.root.join("data");
        Machine { scratch, data }
    }

    fn repository(&self, name: &str) -> PathBuf {
        workspace(&self.scratch.root.join(name), "")
    }

    fn area(&self, ws: &Path) -> PathBuf {
        let root = std::fs::canonicalize(ws).unwrap_or_else(|_| ws.to_path_buf());
        layout::workspace_dir(&self.data, &layout::workspace_id(&root))
    }

    fn napl(&self, ws: &Path, args: &[&str], input: &str) -> std::process::Output {
        let data = self.data.to_string_lossy().into_owned();
        run(ws, NAPL, args, &[("XDG_DATA_HOME", &data)], input)
    }

    fn hook(&self, ws: &Path, event: &str, extra: Value) -> String {
        let mut payload = json!({"session_id": "s1", "cwd": ws});
        for (key, value) in extra.as_object().into_iter().flatten() {
            payload[key] = value.clone();
        }
        let output = self.napl(ws, &["hook", "claude-code", event], &payload.to_string());
        assert!(output.status.success());
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
        reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    fn session_start(&self, ws: &Path) -> String {
        self.hook(ws, "session-start", json!({}))
    }

    fn prompt(&self, ws: &Path, text: &str) -> String {
        injected_event_id(&self.hook(ws, "prompt", json!({"prompt": text})))
    }

    fn tool(&self, ws: &Path, name: &str, arguments: Value) -> Value {
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
        let output = self.napl(ws, &["mcp"], &format!("{line}\n"));
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        reply["result"]["structuredContent"].clone()
    }

    fn settle(&self, ws: &Path, event: &str, disposition: &str) {
        self.tool(
            ws,
            "napl_propose",
            json!({"promptEventIds": [event], "disposition": disposition, "reason": "for a later day"}),
        );
    }

    fn gaps(&self, ws: &Path, reason: &str) -> Vec<String> {
        let output = self.napl(ws, &["status"], "");
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        status["captureGaps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|gap| gap["reason"] == reason)
            .map(|gap| gap["detail"].as_str().unwrap().to_string())
            .collect()
    }

    fn holding(&self, text: &str) -> Vec<PathBuf> {
        files_under(&self.data)
            .into_iter()
            .filter(|path| {
                std::fs::read(path)
                    .is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains(text))
            })
            .collect()
    }

    fn later(&self, areas: &[&Path], days: u64) {
        let shift = days * DAY_MILLIS;
        let mut renamed = BTreeMap::new();
        let mut serial = 0;
        let mut aged = |id: &str| {
            renamed
                .entry(id.to_string())
                .or_insert_with(|| {
                    serial += 1;
                    let made = ulid::millis_of(id).unwrap() - shift;
                    ulid::encode(made, serial)
                })
                .clone()
        };
        let segments: Vec<(PathBuf, Vec<Value>)> = areas
            .iter()
            .flat_map(|area| files_under(&area.join("segments")))
            .map(|path| {
                let records = std::fs::read(&path)
                    .unwrap()
                    .split(|byte| *byte == b'\n')
                    .filter(|line| !line.is_empty())
                    .map(|line| record::parse_line(line).unwrap())
                    .collect();
                (path, records)
            })
            .collect();
        for (_, records) in &segments {
            for value in records {
                aged(value["id"].as_str().unwrap());
            }
        }
        for (path, mut records) in segments {
            for value in &mut records {
                value["id"] = json!(aged(value["id"].as_str().unwrap()));
                let answered = value["event"].as_str().filter(|held| ulid::is_valid(held));
                if let Some(target) = answered.map(&mut aged) {
                    value["event"] = json!(target);
                }
                if let Some(events) = value
                    .get_mut("quotes")
                    .and_then(|quotes| quotes["events"].as_array_mut())
                {
                    for event in events {
                        *event = json!(aged(event.as_str().unwrap()));
                    }
                }
            }
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let (made, writer) = name.split_at(ulid::LENGTH);
            let bytes: Vec<u8> = records.iter().flat_map(record::frame).collect();
            std::fs::remove_file(&path).unwrap();
            std::fs::write(
                path.with_file_name(format!("{}{writer}", aged(made))),
                bytes,
            )
            .unwrap();
        }
        for area in areas {
            for below in ["snapshots", "proposals", "proposal-status", "decisions"] {
                for path in files_under(&area.join(below)) {
                    set_back(&path, shift);
                }
            }
            let record = area.join("checkout.json");
            if let Ok(bytes) = std::fs::read(&record) {
                let mut value: Value = serde_json::from_slice(&bytes).unwrap();
                if let Some(due) = value["due"].as_u64() {
                    value["due"] = json!(due.saturating_sub(shift));
                    std::fs::write(&record, value.to_string()).unwrap();
                }
            }
        }
    }
}

fn set_back(path: &Path, millis: u64) {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    let held: SystemTime = file.metadata().unwrap().modified().unwrap();
    file.set_modified(held - Duration::from_millis(millis))
        .unwrap();
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .flat_map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                files_under(&path)
            } else {
                vec![path]
            }
        })
        .collect()
}

fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    files_under(dir)
        .into_iter()
        .map(|path| {
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect()
}

fn keep_for(ws: &Path, days: u64) {
    write(
        &ws.join(".napl/policy.json"),
        &json!({"v": 1, "localRetentionDays": days}).to_string(),
    );
}

fn linked_worktree(main: &Path, path: &Path, branch: &str) -> PathBuf {
    git(
        main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            branch,
            path.to_str().unwrap(),
        ],
    );
    path.to_path_buf()
}

fn remove_worktree(main: &Path, path: &Path) {
    git(
        main,
        &["worktree", "remove", "--force", path.to_str().unwrap()],
    );
}

#[test]
fn a_removed_worktree_keeps_each_prompt_until_its_own_day() {
    let machine = Machine::new("gone-days");
    let main = machine.repository("main");
    let linked = linked_worktree(&main, &machine.scratch.root.join("linked"), "linked");
    keep_for(&main, 3650);
    keep_for(&linked, 7);
    machine.session_start(&linked);
    machine.prompt(&linked, "Wrap the walrus gift");
    let deferred = machine.prompt(&linked, "Paint the heron blue");
    machine.settle(&linked, &deferred, "deferred");
    let decided = machine.prompt(&linked, "What does the badger eat");
    machine.settle(&linked, &decided, "transient");
    let area = machine.area(&linked);
    let own = machine.area(&main);
    remove_worktree(&main, &linked);

    let pass = |days: u64| {
        machine.later(&[&area, &own], days);
        machine.session_start(&main);
        [
            "Wrap the walrus gift",
            "Paint the heron blue",
            "What does the badger eat",
        ]
        .map(|text| !machine.holding(text).is_empty())
    };

    assert_eq!(pass(6), [true, true, true]);
    assert_eq!(pass(2), [true, true, false]);
    assert!(machine.gaps(&main, "prompt-expired").is_empty());
    assert_eq!(pass(81), [true, true, false]);
    assert_eq!(pass(2), [false, false, false]);
    let expired = machine.gaps(&main, "prompt-expired");
    assert_eq!(expired.len(), 2, "{expired:?}");
    for how in ["had no disposition", "was set aside"] {
        assert_eq!(
            expired.iter().filter(|gap| gap.contains(how)).count(),
            1,
            "{expired:?}"
        );
    }
    assert!(expired
        .iter()
        .all(|gap| !gap.contains("walrus") && !gap.contains("heron") && !gap.contains("badger")));
    assert!(!area.exists(), "{:?}", files_under(&area));
}

#[test]
fn a_removed_repository_is_swept_by_a_session_anywhere_without_a_gap() {
    let machine = Machine::new("gone-repository");
    let lost = machine.repository("lost");
    machine.session_start(&lost);
    machine.prompt(&lost, "Feed the lost pelican");
    let asked = machine.prompt(&lost, "Ship the pelican for free");
    machine.tool(
        &lost,
        "napl_propose",
        json!({"promptEventIds": [asked], "disposition": "amended", "module": "pricing",
            "ops": [{"op": "add-sentence", "section": "shipping", "text": "Pelicans ship free."}]}),
    );
    let area = machine.area(&lost);
    std::fs::remove_dir_all(&lost).unwrap();
    let other = machine.repository("other");
    let plain = machine.scratch.root.join("plain");
    std::fs::create_dir_all(&plain).unwrap();

    machine.later(&[&area], 89);
    machine.session_start(&plain);
    assert!(!machine.holding("Feed the lost pelican").is_empty());
    assert!(!files_under(&area.join("proposals")).is_empty());

    machine.later(&[&area], 2);
    machine.session_start(&other);
    assert_eq!(
        machine.holding("Feed the lost pelican"),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        machine.holding("Pelicans ship free."),
        Vec::<PathBuf>::new()
    );
    assert!(machine.gaps(&other, "prompt-expired").is_empty());
    assert!(machine.gaps(&other, "draft-expired").is_empty());
    assert!(!area.exists(), "{:?}", files_under(&area));
}

#[test]
fn the_preview_in_the_main_checkout_ends_with_the_prompts_day() {
    let machine = Machine::new("gone-preview");
    let main = machine.repository("main");
    let linked = linked_worktree(&main, &machine.scratch.root.join("linked"), "linked");
    keep_for(&main, 3650);
    machine.session_start(&linked);
    machine.prompt(&linked, "Count the otter parcels");
    let area = machine.area(&linked);
    let own = machine.area(&main);
    remove_worktree(&main, &linked);

    let digest = machine.session_start(&main);
    assert!(digest.contains("1 prompt(s) left open"), "{digest}");
    assert!(digest.contains("Count the otter parcels"), "{digest}");
    let listed = machine.gaps(&main, "checkout-gone");
    assert!(
        listed[0].contains("; open: \"Count the otter parcels\""),
        "{listed:?}"
    );
    let state = machine.tool(&main, "napl_state", json!({})).to_string();
    assert!(state.contains("Count the otter parcels"), "{state}");
    assert!(!state.contains("quotes"), "{state}");
    for path in machine.holding("Count the otter parcels") {
        assert!(path.starts_with(&area), "{}", path.display());
    }

    machine.later(&[&area, &own], 91);
    let listed = machine.gaps(&main, "checkout-gone");
    assert_eq!(listed.len(), 1);
    assert!(!listed[0].contains("otter"), "{listed:?}");
    let digest = machine.session_start(&main);
    assert!(!digest.contains("otter"), "{digest}");
    assert_eq!(
        machine.holding("Count the otter parcels"),
        Vec::<PathBuf>::new()
    );
}

#[test]
fn only_a_gone_checkout_is_touched() {
    let machine = Machine::new("gone-only");
    let top = machine.scratch.root.join("main");
    let main = workspace(&top, "app");
    let beside = linked_worktree(&main, &machine.scratch.root.join("beside"), "beside");
    let branch = linked_worktree(&main, &machine.scratch.root.join("branch"), "branch");
    let locked = machine.scratch.root.join("locked");
    let hidden = linked_worktree(&main, &locked.join("hidden"), "hidden");
    let removed = linked_worktree(&main, &machine.scratch.root.join("removed"), "removed");
    let mut areas = Vec::new();
    for (checkout, text) in [
        (&beside, "Keep the beaver"),
        (&branch, "Keep the branch beaver"),
        (&hidden, "Keep the hidden beaver"),
        (&removed, "Drop the beaver"),
    ] {
        let ws = checkout.join("app");
        machine.session_start(&ws);
        machine.prompt(&ws, text);
        areas.push(machine.area(&ws));
    }
    std::fs::remove_dir_all(branch.join("app")).unwrap();
    let record = areas[0].join("checkout.json");
    let mut misfiled: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    misfiled["root"] = json!(machine.scratch.root.join("never-there").join("app"));
    std::fs::write(&record, misfiled.to_string()).unwrap();
    remove_worktree(&top, &removed);
    for area in &areas {
        machine.later(&[area], 200);
    }
    let before: Vec<_> = areas[..3].iter().map(|area| tree(area)).collect();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

    machine.session_start(&main);

    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    let after: Vec<_> = areas[..3].iter().map(|area| tree(area)).collect();
    assert_eq!(before, after);
    assert_eq!(machine.holding("Drop the beaver"), Vec::<PathBuf>::new());
    assert!(!areas[3].exists());
}

#[test]
fn an_interrupted_sweep_is_finished_by_the_next_and_a_held_one_is_left() {
    let machine = Machine::new("gone-interrupted");
    let main = machine.repository("main");
    let linked = linked_worktree(&main, &machine.scratch.root.join("linked"), "linked");
    machine.session_start(&linked);
    machine.prompt(&linked, "Tag the stale marmot");
    let area = machine.area(&linked);
    remove_worktree(&main, &linked);
    machine.later(&[&area], 200);
    let staged = area
        .join("segments")
        .join(format!("{}-{DEAD}.jsonl.tmp-{DEAD}", ulid::encode(0, 1)));
    std::fs::write(&staged, "Tag the stale marmot, half rewritten").unwrap();
    let lock = area.join("index.lock");
    std::fs::write(&lock, format!("{}\n", std::process::id())).unwrap();
    let before = tree(&area);

    machine.session_start(&main);
    assert_eq!(tree(&area), before);

    std::fs::write(&lock, format!("{DEAD}\n")).unwrap();
    machine.session_start(&main);
    assert_eq!(
        machine.holding("Tag the stale marmot"),
        Vec::<PathBuf>::new()
    );
    assert_eq!(machine.gaps(&main, "prompt-expired").len(), 1);
    assert!(!area.exists(), "{:?}", files_under(&area));
}

#[test]
fn two_sessions_at_once_do_not_both_sweep_a_checkout() {
    let machine = Machine::new("gone-twice");
    let main = machine.repository("main");
    let linked = linked_worktree(&main, &machine.scratch.root.join("linked"), "linked");
    machine.session_start(&linked);
    for number in 0..6 {
        machine.prompt(&linked, &format!("Stack the lemur crate {number}"));
    }
    let area = machine.area(&linked);
    remove_worktree(&main, &linked);
    machine.later(&[&area], 200);

    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| machine.session_start(&main));
        }
    });
    machine.session_start(&main);

    let expired = machine.gaps(&main, "prompt-expired");
    assert_eq!(expired.len(), 6, "{expired:?}");
    assert_eq!(
        machine.holding("Stack the lemur crate"),
        Vec::<PathBuf>::new()
    );
    assert!(!area.exists(), "{:?}", files_under(&area));
}

#[test]
fn one_session_start_works_through_a_few_gone_checkouts_and_the_next_ones_the_rest() {
    let machine = Machine::new("gone-bound");
    let main = machine.repository("main");
    let areas: Vec<PathBuf> = (0..10)
        .map(|number| {
            let name = format!("linked-{number}");
            let linked = linked_worktree(&main, &machine.scratch.root.join(&name), &name);
            machine.session_start(&linked);
            machine.prompt(&linked, "Sort the gecko bin");
            let area = machine.area(&linked);
            remove_worktree(&main, &linked);
            area
        })
        .collect();
    for area in &areas {
        machine.later(&[area], 200);
    }
    let left = || areas.iter().filter(|area| area.exists()).count();

    machine.session_start(&main);
    let after_one = left();
    assert!((2..10).contains(&after_one), "{after_one}");
    for _ in 0..after_one {
        machine.session_start(&main);
    }
    assert_eq!(left(), 0);
}

fn gone_worktrees_with_a_prompt(machine: &Machine, main: &Path, count: usize) -> Vec<PathBuf> {
    let linked: Vec<PathBuf> = (0..count)
        .map(|number| {
            let name = format!("linked-{number}");
            linked_worktree(main, &machine.scratch.root.join(&name), &name)
        })
        .collect();
    for checkout in &linked {
        machine.session_start(checkout);
        machine.prompt(checkout, "Count the waiting tapirs");
    }
    linked
        .iter()
        .map(|checkout| {
            let area = machine.area(checkout);
            remove_worktree(main, checkout);
            area
        })
        .collect()
}

#[test]
fn the_first_session_waits_for_a_checkout_another_process_holds() {
    let machine = Machine::new("gone-held-a-moment");
    let main = machine.repository("main");
    let lock = gone_worktrees_with_a_prompt(&machine, &main, 1)[0].join("index.lock");
    std::fs::write(&lock, format!("{}\n", std::process::id())).unwrap();

    let digest = std::thread::scope(|scope| {
        let session = scope.spawn(|| machine.session_start(&main));
        let taken = Instant::now();
        while !session.is_finished() && taken.elapsed() < HELD_FOR {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::remove_file(&lock).unwrap();
        session.join().unwrap()
    });

    assert!(digest.contains("Count the waiting tapirs"), "{digest}");
    assert_eq!(machine.gaps(&main, "checkout-gone").len(), 1);
}

#[test]
fn a_checkout_that_stays_held_is_named_and_taken_over_later() {
    let machine = Machine::new("gone-held-on");
    let main = machine.repository("main");
    let lock = gone_worktrees_with_a_prompt(&machine, &main, 1)[0].join("index.lock");
    std::fs::write(&lock, format!("{}\n", std::process::id())).unwrap();

    let digest = machine.session_start(&main);
    assert!(
        digest.contains("not taken over in this session: 1,"),
        "{digest}"
    );
    assert!(!digest.contains("Count the waiting tapirs"), "{digest}");

    std::fs::remove_file(&lock).unwrap();
    let digest = machine.session_start(&main);
    assert!(digest.contains("Count the waiting tapirs"), "{digest}");
}

#[test]
fn the_first_session_takes_over_every_checkout_where_something_waits() {
    let machine = Machine::new("gone-many-waiting");
    let main = machine.repository("main");
    gone_worktrees_with_a_prompt(&machine, &main, 10);

    machine.session_start(&main);

    let gaps = machine.gaps(&main, "checkout-gone");
    assert_eq!(gaps.len(), 10, "{gaps:?}");
}
