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
            if let Some(mut value) = std::fs::read(&record)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            {
                if let Some(due) = value["due"].as_u64() {
                    value["due"] = json!(due.saturating_sub(shift));
                    std::fs::write(&record, value.to_string()).unwrap();
                }
            }
        }
    }
}

fn set_back(path: &Path, millis: u64) {
    let held: SystemTime = std::fs::metadata(path).unwrap().modified().unwrap();
    set_written(path, held - Duration::from_millis(millis));
}

fn set_written(path: &Path, at: SystemTime) {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(at).unwrap();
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

impl Machine {
    fn plain(&self, name: &str) -> PathBuf {
        let folder = self.scratch.root.join(name);
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn outside_git(&self, name: &str) -> PathBuf {
        let folder = self.plain(name);
        assert!(self.napl(&folder, &["init"], "").status.success());
        folder
    }

    fn asked(&self, folder: &Path, text: &str) -> PathBuf {
        self.hook(folder, "prompt", json!({"prompt": text}));
        self.area(folder)
    }

    fn sessions(&self, ws: &Path, count: usize) {
        for _ in 0..count {
            self.session_start(ws);
        }
    }

    fn long_ago(&self, areas: &[&Path], days: u64) {
        self.later(areas, days);
        let aged_already = ["snapshots", "proposals", "proposal-status", "decisions"];
        for area in areas {
            for path in files_under(area) {
                let below = path.strip_prefix(area).unwrap();
                if below.starts_with("segments") {
                    let name = path.file_name().unwrap().to_string_lossy();
                    let made = ulid::millis_of(&name[..ulid::LENGTH]).unwrap();
                    set_written(&path, SystemTime::UNIX_EPOCH + Duration::from_millis(made));
                } else if !aged_already.iter().any(|kept| below.starts_with(kept)) {
                    set_back(&path, days * DAY_MILLIS);
                }
            }
        }
    }
}

fn expired_in(area: &Path) -> usize {
    files_under(&area.join("segments"))
        .iter()
        .flat_map(|path| {
            std::fs::read(path)
                .unwrap()
                .split(|byte| *byte == b'\n')
                .filter(|line| !line.is_empty())
                .map(|line| record::parse_line(line).unwrap())
                .collect::<Vec<Value>>()
        })
        .filter(|value| value["reason"] == "prompt-expired")
        .count()
}

fn now_millis() -> u64 {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap();
    u64::try_from(now.as_millis()).unwrap()
}

fn old_prompt_by(area: &Path, writer: &str, text: &str, days: u64) {
    let made = now_millis() - days * DAY_MILLIS;
    let id = ulid::encode(made, 7);
    let event = json!({"v": 1, "harness": "claude-code", "event": "prompt", "session": "old", "prompt": text, "at": "t"});
    let path = area.join("segments").join(format!("{id}-{writer}.jsonl"));
    std::fs::write(&path, record::frame(&record::event(&id, event))).unwrap();
    set_back(&path, days * DAY_MILLIS);
}

fn copy_tree(from: &Path, into: &Path) {
    for path in files_under(from) {
        let target = into.join(path.strip_prefix(from).unwrap());
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::copy(&path, &target).unwrap();
        set_written(
            &target,
            std::fs::metadata(&path).unwrap().modified().unwrap(),
        );
    }
}

#[test]
fn a_gone_folder_outside_a_checkout_is_swept_by_its_own_retention() {
    let machine = Machine::new("loose-days");
    let top = machine.scratch.root.join("mono");
    let app = workspace(&top, "app");
    machine.session_start(&app);
    let outside = machine.outside_git("outside");
    keep_for(&outside, 7);
    machine.session_start(&outside);
    machine.prompt(&outside, "Count the outside herons");
    let decided = machine.prompt(&outside, "Ask about the outside walrus");
    machine.settle(&outside, &decided, "transient");
    let plain = machine.plain("plain");
    machine.hook(&plain, "session-end", json!({}));
    let bare = machine.plain("bare");
    git(&bare, &["init", "--quiet", "-b", "main"]);
    machine.session_start(&bare);
    let docs = top.join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    machine.session_start(&docs);
    let areas = [
        machine.area(&outside),
        machine.asked(&plain, "Feed the plain pelican"),
        machine.asked(&bare, "Paint the bare badger"),
        machine.asked(&docs, "Tag the docs marmot"),
    ];
    for folder in [&outside, &plain, &bare, &docs] {
        std::fs::remove_dir_all(folder).unwrap();
    }
    let all: Vec<&Path> = areas.iter().map(PathBuf::as_path).collect();
    let texts = [
        "Ask about the outside walrus",
        "Count the outside herons",
        "Feed the plain pelican",
        "Paint the bare badger",
        "Tag the docs marmot",
    ];
    let left = || texts.map(|text| !machine.holding(text).is_empty());

    machine.long_ago(&all, 8);
    machine.sessions(&app, 6);
    assert_eq!(left(), [false, true, true, true, true]);
    assert!(machine.gaps(&app, "prompt-expired").is_empty());

    machine.long_ago(&all, 83);
    machine.sessions(&app, 6);
    assert_eq!(left(), [false; 5]);
    for area in &areas {
        assert!(!area.exists(), "{:?}", files_under(area));
    }
    assert_eq!(machine.gaps(&app, "prompt-expired").len(), 1);
    assert!(machine.gaps(&app, "checkout-gone").is_empty());
}

#[test]
fn a_folder_that_stands_keeps_everything_while_a_gone_one_is_swept() {
    let machine = Machine::new("loose-stands");
    let main = machine.repository("main");
    let locked = machine.plain("locked");
    let hidden = machine.plain("locked/hidden");
    let outside = machine.outside_git("outside");
    let plain = machine.plain("plain");
    let gone = machine.plain("gone");
    let mut areas = Vec::new();
    for (folder, text) in [
        (&outside, "Keep the outside beaver"),
        (&plain, "Keep the plain beaver"),
        (&hidden, "Keep the hidden beaver"),
        (&gone, "Drop the gone beaver"),
    ] {
        machine.session_start(folder);
        areas.push(machine.asked(folder, text));
    }
    let workspaces = areas[0].parent().unwrap().to_path_buf();
    let renamed = workspaces.join("backup-of-the-gone-one");
    let away = machine.scratch.root.join("away");
    let link = workspaces.join("0123456789abcdef");
    copy_tree(&areas[3], &renamed);
    let _ = std::fs::remove_file(renamed.join("checkout.json"));
    copy_tree(&renamed, &away);
    std::os::unix::fs::symlink(&away, &link).unwrap();
    let starting = workspaces.join("fedcba9876543210");
    let abandoned = workspaces.join("00000000deadbeef");
    std::fs::create_dir_all(starting.join("segments")).unwrap();
    std::fs::create_dir_all(&abandoned).unwrap();
    let long_since = SystemTime::now() - Duration::from_millis(200 * DAY_MILLIS);
    std::fs::File::open(&abandoned)
        .unwrap()
        .set_modified(long_since)
        .unwrap();
    std::fs::remove_dir_all(&gone).unwrap();
    let mut aged: Vec<&Path> = areas.iter().map(PathBuf::as_path).collect();
    aged.extend([renamed.as_path(), away.as_path()]);
    machine.long_ago(&aged, 200);
    let kept = [&areas[0], &areas[1], &areas[2], &renamed, &away];
    let before = kept.map(|area| tree(area));
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

    machine.sessions(&main, 4);

    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(kept.map(|area| tree(area)), before);
    assert!(!areas[3].exists(), "{:?}", files_under(&areas[3]));
    assert!(starting.join("segments").exists());
    assert!(!abandoned.exists());
}

#[test]
fn a_held_lock_stops_the_sweep_of_every_kind() {
    let machine = Machine::new("loose-held");
    let main = machine.repository("main");
    let gone = machine.plain("gone");
    machine.session_start(&gone);
    let recorded = machine.asked(&gone, "Hold the recorded raven");
    let unrecorded = machine.asked(&machine.plain("standing"), "Hold the unrecorded raven");
    std::fs::remove_dir_all(&gone).unwrap();
    let areas = [recorded.as_path(), unrecorded.as_path()];
    machine.long_ago(&areas, 200);
    for area in areas {
        std::fs::write(area.join("index.lock"), format!("{}\n", std::process::id())).unwrap();
    }
    let before = areas.map(tree);

    machine.sessions(&main, 3);
    assert_eq!(areas.map(tree), before);

    for area in areas {
        std::fs::write(area.join("index.lock"), format!("{DEAD}\n")).unwrap();
    }
    machine.sessions(&main, 3);
    assert_eq!(machine.holding("raven"), Vec::<PathBuf>::new());
}

#[test]
fn a_directory_without_a_record_waits_ninety_quiet_days() {
    let machine = Machine::new("recordless-quiet");
    let main = machine.repository("main");
    let prompted = machine.plain("prompted");
    let busy = machine.plain("busy");
    let mut areas = vec![
        machine.asked(&prompted, "Count the prompted quokka"),
        machine.asked(&busy, "Count the busy quokka"),
    ];
    for (name, record) in [
        ("torn", Some(r#"{"v":1,"root":""#)),
        ("newer", Some(r#"{"v":2,"root":"/n","repository":""}"#)),
        ("legacy", None),
    ] {
        let linked = linked_worktree(&main, &machine.scratch.root.join(name), name);
        machine.session_start(&linked);
        machine.prompt(&linked, &format!("Count the {name} quokka"));
        let area = machine.area(&linked);
        match record {
            Some(record) => std::fs::write(area.join("checkout.json"), record).unwrap(),
            None => std::fs::remove_file(area.join("checkout.json")).unwrap(),
        }
        remove_worktree(&main, &linked);
        areas.push(area);
    }
    old_prompt_by(
        &areas[0],
        &std::process::id().to_string(),
        "Count the quokka still being written",
        200,
    );
    let all: Vec<&Path> = areas.iter().map(PathBuf::as_path).collect();
    let texts = [
        "Count the prompted quokka",
        "Count the busy quokka",
        "Count the torn quokka",
        "Count the newer quokka",
        "Count the legacy quokka",
        "Count the quokka still being written",
    ];
    let left = || texts.map(|text| !machine.holding(text).is_empty());

    machine.long_ago(&all, 89);
    machine.sessions(&main, 8);
    assert_eq!(left(), [true; 6]);
    assert!(areas.iter().all(|area| expired_in(area) == 0));

    machine.long_ago(&all, 2);
    machine.hook(&busy, "prompt", json!({"prompt": "Count the fresh quokka"}));
    let half_done = areas[2]
        .join("segments")
        .join(format!("{}-sweep.jsonl", ulid::encode(now_millis(), 3)));
    std::fs::write(&half_done, b"").unwrap();
    machine.sessions(&main, 8);
    assert_eq!(left(), [false, true, false, false, false, true]);
    for area in [&areas[0], &areas[2], &areas[3], &areas[4]] {
        assert_eq!(expired_in(area), 1, "{:?}", files_under(area));
    }
    assert!(machine.gaps(&main, "prompt-expired").is_empty());

    std::fs::remove_file(&half_done).unwrap();
    machine.long_ago(&all, 91);
    machine.sessions(&main, 8);
    for area in &areas[2..] {
        assert!(!area.exists(), "{:?}", files_under(area));
    }
    assert!(!left()[1]);
    assert_eq!(expired_in(&areas[1]), 2);

    machine.long_ago(&all, 91);
    machine.sessions(&main, 8);
    assert!(!areas[1].exists(), "{:?}", files_under(&areas[1]));
    assert!(left()[5]);
}

#[test]
fn a_gone_folders_settings_go_with_it_and_imports_stay() {
    let machine = Machine::new("loose-settings");
    let main = machine.repository("main");
    let note =
        "src/a.py\n  abcd1234 1-4\n---\n{\"schema_version\":\"authorship/3.0.0\",\"prompts\":{}}";
    let folders =
        ["settings", "importing", "unknown", "standing"].map(|name| machine.outside_git(name));
    let areas = folders.each_ref().map(|folder| {
        assert!(machine
            .napl(folder, &["config", "principal", "ann@example.org"], "")
            .status
            .success());
        machine.asked(folder, "Note the settled stoat")
    });
    for folder in &folders[..3] {
        machine.session_start(folder);
    }
    assert!(machine
        .napl(
            &folders[1],
            &["import", "git-ai", "--commit", "abcd1234", "-"],
            note
        )
        .status
        .success());
    write(&areas[2].join("notes.txt"), "not napl's");
    for folder in &folders[..3] {
        std::fs::remove_dir_all(folder).unwrap();
    }
    let all: Vec<&Path> = areas.iter().map(PathBuf::as_path).collect();
    machine.long_ago(&all, 91);

    machine.sessions(&main, 6);

    assert_eq!(
        machine.holding("Note the settled stoat"),
        Vec::<PathBuf>::new()
    );
    assert!(!areas[0].exists(), "{:?}", files_under(&areas[0]));
    assert!(areas[1].join("imports/git-ai/abcd1234.json").exists());
    assert!(areas[1].join("config.json").exists());
    assert!(areas[2].join("notes.txt").exists());
    assert!(areas[3].join("config.json").exists());
}

#[test]
fn a_folder_taken_into_a_parents_workspace_is_swept_like_one_without_a_record() {
    let machine = Machine::new("loose-joined");
    let main = machine.repository("main");
    let parent = machine.plain("parent");
    let below = machine.plain("parent/below");
    machine.session_start(&below);
    let area = machine.asked(&below, "Weigh the joined jackal");
    assert!(machine.napl(&parent, &["init"], "").status.success());
    machine.long_ago(&[&area], 89);
    machine.sessions(&main, 3);
    assert!(!machine.holding("Weigh the joined jackal").is_empty());

    machine.long_ago(&[&area], 2);
    machine.sessions(&main, 3);
    assert_eq!(
        machine.holding("Weigh the joined jackal"),
        Vec::<PathBuf>::new()
    );
}

#[test]
fn nothing_of_a_folder_without_napl_is_taken_over_or_listed() {
    let machine = Machine::new("loose-taken");
    let main = machine.repository("main");
    machine.session_start(&main);
    let linked = linked_worktree(&main, &machine.scratch.root.join("linked"), "linked");
    std::fs::remove_dir_all(linked.join(".napl")).unwrap();
    machine.session_start(&linked);
    let area = machine.asked(&linked, "Brush the unlisted lynx");
    let digest = machine.session_start(&main);
    assert!(!digest.contains("other checkouts"), "{digest}");
    std::fs::remove_dir_all(&linked).unwrap();

    machine.long_ago(&[&area], 10);
    let digest = machine.session_start(&main);
    assert!(!digest.contains("lynx"), "{digest}");
    assert!(machine.gaps(&main, "checkout-gone").is_empty());
    assert!(!machine.holding("Brush the unlisted lynx").is_empty());

    machine.long_ago(&[&area], 81);
    machine.sessions(&main, 3);
    assert_eq!(
        machine.holding("Brush the unlisted lynx"),
        Vec::<PathBuf>::new()
    );
    assert_eq!(machine.gaps(&main, "prompt-expired").len(), 1);
    assert!(!area.exists(), "{:?}", files_under(&area));
}

#[test]
fn a_backlog_of_directories_without_a_record_is_worked_off() {
    let machine = Machine::new("recordless-backlog");
    let main = machine.repository("main");
    let areas: Vec<PathBuf> = (0..12)
        .map(|number| {
            let folder = machine.plain(&format!("folder-{number}"));
            machine.asked(&folder, "Stack the backlog bison")
        })
        .collect();
    let all: Vec<&Path> = areas.iter().map(PathBuf::as_path).collect();
    machine.long_ago(&all, 91);

    machine.session_start(&main);
    let left = machine.holding("Stack the backlog bison").len();
    assert!((4..12).contains(&left), "{left}");
    machine.sessions(&main, left);
    assert_eq!(
        machine.holding("Stack the backlog bison"),
        Vec::<PathBuf>::new()
    );
}

#[test]
fn a_checkout_on_a_branch_without_napl_keeps_its_record() {
    let machine = Machine::new("loose-branch");
    let main = machine.repository("main");
    let linked = linked_worktree(&main, &machine.scratch.root.join("linked"), "linked");
    machine.session_start(&linked);
    let asked = machine.prompt(&linked, "Keep the branch drafts for the ibex");
    machine.tool(
        &linked,
        "napl_propose",
        json!({"promptEventIds": [asked], "disposition": "amended", "module": "pricing",
            "ops": [{"op": "add-sentence", "section": "shipping", "text": "Ibexes ship free."}]}),
    );
    std::fs::remove_dir_all(linked.join(".napl")).unwrap();
    machine.session_start(&linked);
    remove_worktree(&main, &linked);

    machine.session_start(&main);

    let gaps = machine.gaps(&main, "checkout-gone");
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert!(
        gaps[0].contains("1 waiting draft(s) taken over"),
        "{gaps:?}"
    );
}
