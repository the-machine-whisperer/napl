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

fn stopped_after(area: &Path, prompt: &str) {
    let made = ulid::millis_of(prompt).unwrap() + 1;
    let (id, changes) = (ulid::encode(made, 8), ulid::encode(made, 9));
    let stop =
        json!({"v": 1, "harness": "claude-code", "event": "stop", "session": "old", "at": "t"});
    let bytes = [
        record::event(&id, stop),
        record::changes(&changes, prompt, &["a.rs".to_string()], "t"),
    ]
    .iter()
    .flat_map(record::frame)
    .collect::<Vec<u8>>();
    let path = area.join("segments").join(format!("{id}-{DEAD}.jsonl"));
    std::fs::write(&path, bytes).unwrap();
    set_back(&path, now_millis() - made);
}

fn old_prompt_by(area: &Path, writer: &str, text: &str, days: u64) -> String {
    let made = now_millis() - days * DAY_MILLIS;
    let id = ulid::encode(made, 7);
    let event = json!({"v": 1, "harness": "claude-code", "event": "prompt", "session": "old", "prompt": text, "at": "t"});
    let path = area.join("segments").join(format!("{id}-{writer}.jsonl"));
    std::fs::write(&path, record::frame(&record::event(&id, event))).unwrap();
    set_back(&path, days * DAY_MILLIS);
    id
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
fn a_gone_folders_settings_and_imports_stay_and_its_prompts_go() {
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
    assert!(areas[0].join("config.json").exists());
    assert!(areas[0].join("checkout.json").exists());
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

struct Running(std::process::Child);

impl Running {
    fn new() -> Running {
        Running(
            std::process::Command::new("sleep")
                .arg("600")
                .spawn()
                .unwrap(),
        )
    }

    fn pid(&self) -> String {
        self.0.id().to_string()
    }

    fn end(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop();
    }
}

fn mode(path: &Path, bits: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits)).unwrap();
}

impl Machine {
    fn principal(&self, ws: &Path) -> String {
        let output = self.napl(ws, &["config", "principal"], "");
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        reply["principal"].as_str().unwrap().to_string()
    }

    fn configured(&self, ws: &Path) {
        let output = self.napl(ws, &["config", "principal", "ann@example.org"], "");
        assert!(output.status.success());
    }

    fn drafted(&self, ws: &Path, asked: &str, sentence: &str) {
        self.tool(
            ws,
            "napl_propose",
            json!({"promptEventIds": [asked], "disposition": "amended", "module": "pricing",
                "ops": [{"op": "add-sentence", "section": "shipping", "text": sentence}]}),
        );
    }

    fn held(&self, text: &str) -> bool {
        !self.holding(text).is_empty()
    }
}

#[test]
fn a_record_that_leads_elsewhere_holds_its_own_days() {
    let machine = Machine::new("due-elsewhere");
    let main = machine.repository("main");
    let parent = machine.plain("parent");
    let joined = machine.outside_git("parent/joined");
    let linked = machine.outside_git("linked");
    let mut areas = Vec::new();
    for (folder, text) in [
        (&joined, "Weigh the moved marten"),
        (&linked, "Weigh the linked marten"),
    ] {
        keep_for(folder, 365);
        machine.session_start(folder);
        areas.push(machine.asked(folder, text));
    }
    std::fs::rename(joined.join(".napl"), parent.join(".napl")).unwrap();
    let moved = machine.scratch.root.join("bigdisk");
    std::fs::rename(&linked, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &linked).unwrap();
    let all: Vec<&Path> = areas.iter().map(PathBuf::as_path).collect();
    let left = || ["moved marten", "linked marten"].map(|text| machine.held(text));

    machine.long_ago(&all, 100);
    machine.sessions(&main, 3);
    assert_eq!(left(), [true; 2]);

    machine.long_ago(&all, 266);
    machine.sessions(&main, 3);
    assert_eq!(left(), [false; 2]);
}

#[test]
fn a_folder_without_a_record_is_swept_by_the_days_its_events_lead_to() {
    let machine = Machine::new("due-events");
    let main = machine.repository("main");
    let old = machine.outside_git("old");
    let denied = machine.outside_git("denied");
    let vanished = machine.outside_git("vanished");
    let mut areas = Vec::new();
    for (folder, text) in [
        (&old, "Count the upgraded shrew"),
        (&denied, "Count the denied shrew"),
        (&vanished, "Count the vanished shrew"),
    ] {
        keep_for(folder, 365);
        areas.push(machine.asked(folder, text));
    }
    std::fs::remove_dir_all(&vanished).unwrap();
    write(&areas[1].join("checkout.json"), "{}");
    let all: Vec<&Path> = areas.iter().map(PathBuf::as_path).collect();
    machine.long_ago(&all, 100);
    mode(&areas[1].join("checkout.json"), 0o000);
    let left =
        || ["upgraded shrew", "denied shrew", "vanished shrew"].map(|text| machine.held(text));

    machine.sessions(&main, 3);
    assert_eq!(left(), [true, true, false]);

    mode(&areas[1].join("checkout.json"), 0o600);
    machine.long_ago(&all[..2], 266);
    mode(&areas[1].join("checkout.json"), 0o000);
    machine.sessions(&main, 3);
    assert_eq!(left(), [false; 3]);
}

#[test]
fn a_checkout_whose_repository_id_cannot_be_written_gets_a_folder_record() {
    let machine = Machine::new("due-shut");
    let main = machine.repository("main");
    let shut = machine.repository("shut");
    keep_for(&shut, 365);
    mode(&shut.join(".git"), 0o555);
    machine.session_start(&shut);
    let area = machine.asked(&shut, "Count the shut shrew");
    mode(&shut.join(".git"), 0o755);
    assert!(!shut.join(".git/napl-repository").exists());

    machine.long_ago(&[&area], 100);
    machine.sessions(&main, 3);
    assert!(machine.held("shut shrew"));
    let record: Value =
        serde_json::from_slice(&std::fs::read(area.join("checkout.json")).unwrap()).unwrap();
    assert_eq!(record["folder"], true, "{record}");
    assert_eq!(record["days"], 365, "{record}");

    std::fs::remove_dir_all(&shut).unwrap();
    machine.sessions(&main, 3);
    assert!(machine.held("shut shrew"));

    machine.long_ago(&[&area], 266);
    machine.sessions(&main, 3);
    assert!(!machine.held("shut shrew"));
}

#[test]
fn a_checkout_below_the_top_without_an_id_is_not_gone_on_another_branch() {
    let machine = Machine::new("due-shut-branch");
    let main = machine.repository("main");
    let top = machine.scratch.root.join("mono");
    let app = workspace(&top, "app");
    mode(&top.join(".git"), 0o555);
    machine.session_start(&app);
    let area = machine.asked(&app, "Count the branch shrew");
    mode(&top.join(".git"), 0o755);
    std::fs::remove_dir_all(&app).unwrap();
    machine.long_ago(&[&area], 200);
    let before = tree(&area);

    machine.sessions(&main, 3);
    assert!(machine.held("branch shrew"));
    assert_eq!(tree(&area), before);

    std::fs::remove_dir_all(&top).unwrap();
    machine.sessions(&main, 3);
    assert!(!machine.held("branch shrew"));
}

#[test]
fn the_days_of_a_named_folder_hold_after_its_events_have_gone() {
    let machine = Machine::new("due-remembered");
    let main = machine.repository("main");
    let folder = machine.outside_git("folder");
    keep_for(&folder, 365);
    let area = machine.asked(&folder, "Count the remembered raccoon");
    machine.long_ago(&[&area], 366);
    let decision = area.join("decisions/d1.json");
    write(&decision, r#"{"id":"d1"}"#);
    set_written(
        &decision,
        SystemTime::now() - Duration::from_millis(200 * DAY_MILLIS),
    );

    machine.sessions(&main, 3);
    assert!(!machine.held("remembered raccoon"));
    assert!(decision.exists());

    machine.long_ago(&[&area], 91);
    machine.sessions(&main, 3);
    assert!(decision.exists());

    machine.long_ago(&[&area], 75);
    machine.sessions(&main, 3);
    assert!(!decision.exists());
}

#[test]
fn what_a_live_writer_holds_goes_at_the_next_session_after_it_ends() {
    let machine = Machine::new("due-live");
    let main = machine.repository("main");
    let area = machine.asked(&machine.plain("folder"), "Ask the undecided eagle");
    let writer = Running::new();
    let lingering = old_prompt_by(&area, &writer.pid(), "Ask the lingering eagle", 120);
    stopped_after(&area, &lingering);
    machine.long_ago(&[&area], 91);

    machine.sessions(&main, 2);
    assert!(!machine.held("undecided eagle"));
    assert!(machine.held("lingering eagle"));
    assert_eq!(expired_in(&area), 1);

    writer.end();
    machine.session_start(&main);
    assert!(!machine.held("lingering eagle"));
    assert_eq!(expired_in(&area), 2);
}

#[test]
fn what_one_sweep_cannot_take_goes_at_the_next_session() {
    let machine = Machine::new("due-limit");
    let main = machine.repository("main");
    let area = machine.asked(&machine.plain("folder"), "Ask the crowd crow");
    let made = now_millis() - 120 * DAY_MILLIS;
    for serial in 0..4300_u64 {
        let id = ulid::encode(made + serial, 7);
        let event = json!({"v": 1, "harness": "claude-code", "event": "prompt", "session": "old", "prompt": "Ask the crowd crow", "at": "t"});
        let path = area.join("segments").join(format!("{id}-{DEAD}.jsonl"));
        std::fs::write(&path, record::frame(&record::event(&id, event))).unwrap();
        set_back(&path, 120 * DAY_MILLIS);
    }
    machine.long_ago(&[&area], 91);

    machine.session_start(&main);
    let left = machine.holding("Ask the crowd crow").len();
    assert!((1..=4301 - 4096).contains(&left), "{left}");

    machine.session_start(&main);
    assert!(!machine.held("Ask the crowd crow"));
}

#[test]
fn a_draft_that_cannot_be_removed_is_reported_in_one_gap_file() {
    let machine = Machine::new("due-stuck-draft");
    let main = machine.repository("main");
    let folder = machine.repository("folder");
    machine.session_start(&folder);
    let asked = machine.prompt(&folder, "Ask the draft goose");
    machine.drafted(&folder, &asked, "Geese ship free.");
    let area = machine.area(&folder);
    std::fs::remove_file(area.join("checkout.json")).unwrap();
    machine.long_ago(&[&area], 91);
    mode(&area.join("proposals"), 0o500);

    let segments: Vec<usize> = (0..6)
        .map(|_| {
            machine.session_start(&main);
            files_under(&area.join("segments")).len()
        })
        .collect();

    mode(&area.join("proposals"), 0o700);
    assert_eq!(segments, [1; 6]);
    assert!(machine.held("Geese ship free."));
    machine.session_start(&main);
    assert!(!machine.held("Geese ship free."));
}

#[test]
fn a_gone_checkout_that_cannot_be_emptied_is_reported_once_to_its_heir() {
    let machine = Machine::new("due-stuck-gone");
    let main = machine.repository("main");
    let linked = linked_worktree(&main, &machine.scratch.root.join("linked"), "linked");
    machine.session_start(&linked);
    machine.prompt(&linked, "Ask the stuck stork");
    let area = machine.area(&linked);
    remove_worktree(&main, &linked);
    machine.long_ago(&[&area], 93);
    mode(&area.join("segments"), 0o500);

    machine.sessions(&main, 4);
    let told = machine.gaps(&main, "prompt-expired").len();
    mode(&area.join("segments"), 0o700);
    assert_eq!(told, 1);
    machine.session_start(&main);
    assert!(!machine.held("Ask the stuck stork"));
    assert_eq!(machine.gaps(&main, "prompt-expired").len(), 1);
}

#[test]
fn a_takeover_that_cannot_move_a_draft_says_so_once_and_again_for_a_new_use() {
    let machine = Machine::new("due-stuck-takeover");
    let main = machine.repository("main");
    machine.session_start(&main);
    let path = machine.scratch.root.join("linked");
    let linked = linked_worktree(&main, &path, "one");
    machine.session_start(&linked);
    let asked = machine.prompt(&linked, "Ask the stuck swan");
    machine.drafted(&linked, &asked, "Swans ship free.");
    let area = machine.area(&linked);
    remove_worktree(&main, &linked);
    mode(&area.join("proposals"), 0o500);

    machine.sessions(&main, 4);
    let told = machine.gaps(&main, "checkout-gone").len();
    mode(&area.join("proposals"), 0o700);
    assert_eq!(told, 1);
    let again = linked_worktree(&main, &path, "two");
    machine.session_start(&again);
    remove_worktree(&main, &again);
    mode(&area.join("proposals"), 0o500);
    machine.sessions(&main, 4);
    mode(&area.join("proposals"), 0o700);
    assert_eq!(machine.gaps(&main, "checkout-gone").len(), 2);
}

#[test]
fn the_settings_of_a_checkout_on_a_missing_drive_stay_and_its_prompts_go() {
    let machine = Machine::new("due-drive");
    let main = machine.repository("main");
    let drive = machine.plain("drive");
    let project = workspace(&drive.join("project"), "");
    machine.configured(&project);
    machine.session_start(&project);
    let area = machine.asked(&project, "Ask the drive dolphin");
    let away = machine.scratch.root.join("drive-away");
    std::fs::rename(&drive, &away).unwrap();
    machine.long_ago(&[&area], 91);

    machine.sessions(&main, 3);
    std::fs::rename(&away, &drive).unwrap();

    assert_eq!(machine.principal(&project), "ann@example.org");
    assert!(area.join("checkout.json").exists());
    assert_eq!(machine.holding("drive dolphin"), Vec::<PathBuf>::new());
}

#[test]
fn the_settings_of_a_directory_without_a_record_stay() {
    let machine = Machine::new("due-settings");
    let main = machine.repository("main");
    let folder = machine.outside_git("folder");
    machine.configured(&folder);
    let area = machine.asked(&folder, "Ask the settled stoat");

    for _ in 0..3 {
        machine.long_ago(&[&area], 91);
        machine.sessions(&main, 3);
    }

    assert!(!machine.held("settled stoat"));
    assert_eq!(files_under(&area.join("segments")), Vec::<PathBuf>::new());
    assert_eq!(machine.principal(&folder), "ann@example.org");
}

#[test]
fn a_file_napl_does_not_know_keeps_the_record_of_a_gone_folder() {
    let machine = Machine::new("due-unknown");
    let main = machine.repository("main");
    let gone = machine.plain("gone");
    machine.session_start(&gone);
    let area = machine.asked(&gone, "Ask the unknown urchin");
    write(&area.join("notes.txt"), "not napl's");
    std::fs::remove_dir_all(&gone).unwrap();
    machine.long_ago(&[&area], 91);

    machine.sessions(&main, 3);

    assert!(!machine.held("unknown urchin"));
    assert!(area.join("checkout.json").exists());
    assert!(area.join("notes.txt").exists());
}

#[test]
fn a_folder_that_cannot_be_read_is_not_taken_for_one_a_parent_swallowed() {
    let machine = Machine::new("due-unreadable");
    let main = machine.repository("main");
    let below = machine.outside_git("parent/below");
    machine.session_start(&below);
    let area = machine.asked(&below, "Ask the unreadable urial");
    assert!(machine
        .napl(&machine.plain("parent"), &["init"], "")
        .status
        .success());
    machine.long_ago(&[&area], 91);
    let before = tree(&area);
    mode(&below, 0o000);

    machine.sessions(&main, 3);

    mode(&below, 0o700);
    assert_eq!(tree(&area), before);
}

#[test]
fn snapshots_and_decisions_of_a_gone_checkout_go_at_their_own_days() {
    let machine = Machine::new("due-aged");
    let main = machine.repository("main");
    let other = machine.repository("other");
    let linked = linked_worktree(&main, &machine.scratch.root.join("linked"), "linked");
    keep_for(&linked, 7);
    machine.session_start(&linked);
    machine.prompt(&linked, "Ask the aged alpaca");
    let area = machine.area(&linked);
    std::fs::remove_file(area.join("snapshots/latest")).unwrap();
    let decision = area.join("decisions/d1.json");
    write(&decision, r#"{"id":"d1"}"#);
    remove_worktree(&main, &linked);
    let left = || {
        [
            !files_under(&area.join("snapshots")).is_empty(),
            decision.exists(),
        ]
    };
    assert_eq!(left(), [true; 2]);

    for (days, expected) in [
        (6, [true, true]),
        (2, [false, true]),
        (81, [false, true]),
        (2, [false, false]),
    ] {
        machine.later(&[&area], days);
        machine.session_start(&other);
        assert_eq!(left(), expected, "after {days} more days");
    }
}

#[test]
fn directories_that_cannot_be_locked_or_marked_block_no_other() {
    let cases = [
        ("h8-lock", 8, false, false),
        ("h20-lock", 20, false, false),
        ("h8-shut", 8, true, false),
        ("h20-shut", 20, true, false),
        ("h8-gone", 8, true, true),
        ("h20-gone", 20, true, true),
    ];
    let found = cases.map(|(label, blocked, read_only, recorded)| {
        let machine = Machine::new(label);
        let main = machine.repository("main");
        let used = |name: &str, text: &str| {
            let folder = machine.plain(name);
            if recorded {
                machine.session_start(&folder);
            }
            let area = machine.asked(&folder, text);
            if recorded {
                std::fs::remove_dir_all(&folder).unwrap();
            }
            area
        };
        let shut: Vec<PathBuf> = (0..blocked)
            .map(|number| used(&format!("shut-{number}"), "Ask the shut heron"))
            .collect();
        let last = shut.iter().max().unwrap();
        let name = (0..)
            .map(|number| format!("open-{number}"))
            .find(|name| &machine.area(&machine.plain(name)) > last)
            .unwrap();
        let open = used(&name, "Ask the open heron");
        let mut all: Vec<&Path> = shut.iter().map(PathBuf::as_path).collect();
        all.push(&open);
        if recorded {
            machine.sessions(&main, 4);
        }
        machine.long_ago(&all, 91);
        for area in &shut {
            if read_only {
                mode(area, 0o500);
            } else {
                write(&area.join("index.lock"), "");
            }
        }

        machine.sessions(&main, 3);

        let open_left = machine.held("open heron");
        let shut_left = machine.holding("shut heron").len();
        for area in &shut {
            mode(area, 0o700);
        }
        (label, open_left, shut_left)
    });

    assert_eq!(
        found,
        cases.map(|(label, blocked, _, _)| (label, false, blocked))
    );
}

#[test]
fn a_staged_file_goes_once_its_writer_has_ended() {
    let machine = Machine::new("due-staged");
    let main = machine.repository("main");
    let quiet = machine.asked(&machine.plain("quiet"), "Ask the quiet finch");
    let gone_folder = machine.plain("gone");
    machine.session_start(&gone_folder);
    let gone = machine.asked(&gone_folder, "Ask the gone finch");
    std::fs::remove_dir_all(&gone_folder).unwrap();
    machine.long_ago(&[&quiet, &gone], 91);
    let writer = Running::new();
    let staged = [&quiet, &gone].map(|area| {
        let made = now_millis() - 92 * DAY_MILLIS;
        let name = format!(
            "{}-compact.jsonl.tmp-{}",
            ulid::encode(made, 5),
            writer.pid()
        );
        let path = area.join("segments").join(name);
        std::fs::write(&path, "Ask the staged finch").unwrap();
        set_written(&path, SystemTime::UNIX_EPOCH + Duration::from_millis(made));
        path
    });

    machine.sessions(&main, 3);
    assert_eq!(staged.each_ref().map(|path| path.exists()), [true; 2]);

    writer.end();
    machine.sessions(&main, 2);
    assert_eq!(staged.each_ref().map(|path| path.exists()), [false; 2]);
}

#[test]
fn a_path_used_again_is_swept_although_its_record_said_never() {
    for (label, with_session_start) in [("again-session", true), ("again-prompt", false)] {
        let machine = Machine::new(label);
        let main = machine.repository("main");
        let path = machine.scratch.root.join("linked");
        let linked = linked_worktree(&main, &path, "one");
        machine.session_start(&linked);
        let note = "src/a.py\n  abcd1234 1-4\n---\n{\"schema_version\":\"authorship/3.0.0\",\"prompts\":{}}";
        assert!(machine
            .napl(
                &linked,
                &["import", "git-ai", "--commit", "abcd1234", "-"],
                note
            )
            .status
            .success());
        let area = machine.asked(&linked, "Ask the first ocelot");
        remove_worktree(&main, &linked);
        machine.long_ago(&[&area], 91);
        machine.sessions(&main, 3);
        assert!(!machine.held("first ocelot"), "{label}");
        let record: Value =
            serde_json::from_slice(&std::fs::read(area.join("checkout.json")).unwrap()).unwrap();
        assert!(
            record["due"].as_u64().unwrap() > now_millis() * 100,
            "{record}"
        );

        let again = linked_worktree(&main, &path, "two");
        std::fs::remove_dir_all(again.join(".napl")).unwrap();
        if with_session_start {
            machine.session_start(&again);
        }
        machine.asked(&again, "Ask the second ocelot");
        remove_worktree(&main, &again);
        machine.long_ago(&[&area], 200);
        machine.sessions(&main, 3);
        assert!(!machine.held("second ocelot"), "{label}");
    }
}

impl Machine {
    fn record(&self, area: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(area.join("checkout.json")).unwrap()).unwrap()
    }

    fn year(&self, name: &str) -> PathBuf {
        let folder = self.outside_git(name);
        keep_for(&folder, 365);
        folder
    }

    fn turn(&self) -> PathBuf {
        self.data.join("napl/folder-records/turn")
    }

    fn crowd(&self, count: usize) -> Vec<PathBuf> {
        (0..count)
            .map(|number| {
                let folder = self.plain(&format!("stands-{number}"));
                self.session_start(&folder);
                folder
            })
            .collect()
    }

    fn last_of(&self, folders: &[PathBuf]) -> PathBuf {
        folders
            .iter()
            .max_by_key(|folder| self.area(folder))
            .unwrap()
            .clone()
    }
}

#[test]
fn a_session_on_a_branch_without_napl_keeps_the_days_its_record_names() {
    let machine = Machine::new("days-branch");
    let repo = machine.repository("repo");
    keep_for(&repo, 365);
    machine.session_start(&repo);
    let area = machine.asked(&repo, "Ask the switched serval");
    std::fs::remove_dir_all(repo.join(".napl")).unwrap();

    machine.long_ago(&[&area], 100);
    machine.session_start(&repo);
    assert!(machine.held("switched serval"));
    assert_eq!(machine.record(&area)["days"], 365);

    machine.long_ago(&[&area], 266);
    machine.session_start(&repo);
    assert!(!machine.held("switched serval"));
}

#[test]
fn a_policy_that_does_not_read_or_is_missing_shortens_nothing() {
    for (label, torn) in [("days-torn", true), ("days-absent", false)] {
        let machine = Machine::new(label);
        let repo = machine.repository("repo");
        keep_for(&repo, 365);
        machine.session_start(&repo);
        let area = machine.asked(&repo, "Ask the conflicted serval");
        let asked = machine.prompt(&repo, "Ask the drafted serval");
        machine.drafted(&repo, &asked, "Servals ship free.");
        let policy = repo.join(".napl/policy.json");
        match torn {
            true => write(&policy, "<<<<<<< HEAD\n{\"v\":1}\n======="),
            false => std::fs::remove_file(&policy).unwrap(),
        }

        machine.long_ago(&[&area], 100);
        machine.session_start(&repo);
        assert!(machine.held("conflicted serval"), "{label}");
        assert!(!files_under(&area.join("proposals")).is_empty(), "{label}");
        assert_eq!(machine.record(&area)["days"], 365, "{label}");

        machine.long_ago(&[&area], 266);
        machine.session_start(&repo);
        assert!(!machine.held("conflicted serval"), "{label}");
        assert!(files_under(&area.join("proposals")).is_empty(), "{label}");
    }
}

#[test]
fn a_folder_record_rewritten_while_napl_is_away_keeps_its_days() {
    let machine = Machine::new("days-away");
    let main = machine.repository("main");
    let folder = machine.year("folder");
    machine.session_start(&folder);
    let area = machine.asked(&folder, "Ask the away serval");
    std::fs::rename(folder.join(".napl"), folder.join("napl-away")).unwrap();
    machine.session_start(&folder);
    assert_eq!(machine.record(&area)["days"], 365);
    std::fs::remove_dir_all(&folder).unwrap();

    machine.long_ago(&[&area], 100);
    machine.sessions(&main, 3);
    assert!(machine.held("away serval"));

    machine.long_ago(&[&area], 266);
    machine.sessions(&main, 3);
    assert!(!machine.held("away serval"));
}

#[test]
fn a_lowered_policy_is_followed_by_the_next_session_in_its_folder() {
    let machine = Machine::new("days-lowered");
    let folder = machine.year("folder");
    machine.session_start(&folder);
    let asked = machine.prompt(&folder, "Ask the lowered serval");
    machine.settle(&folder, &asked, "transient");
    let area = machine.area(&folder);
    machine.long_ago(&[&area], 40);
    machine.session_start(&folder);
    assert!(machine.held("lowered serval"));

    keep_for(&folder, 30);
    machine.session_start(&folder);

    assert!(!machine.held("lowered serval"));
    assert_eq!(machine.record(&area)["days"], 30);
}

#[test]
fn the_days_read_with_a_folder_hold_while_it_cannot_be_reached() {
    let machine = Machine::new("days-drive");
    let main = machine.repository("main");
    machine.plain("drive");
    let folder = machine.year("drive/proj");
    let area = machine.asked(&folder, "Ask the seen serval");
    machine.long_ago(&[&area], 100);
    machine.sessions(&main, 3);
    std::fs::rename(
        machine.scratch.root.join("drive"),
        machine.scratch.root.join("off"),
    )
    .unwrap();

    machine.long_ago(&[&area], 91);
    machine.sessions(&main, 3);
    assert!(machine.held("seen serval"));

    machine.long_ago(&[&area], 175);
    machine.sessions(&main, 3);
    assert!(!machine.held("seen serval"));
}

#[test]
fn napls_own_notes_are_no_write_and_go_with_their_directory() {
    let machine = Machine::new("notes-own");
    let main = machine.repository("main");
    let notes = [
        "looked.tmp-2147483646",
        "reported.tmp-2147483646",
        "seen-folder.tmp-2147483646",
        "hooks-missing-claude-code",
        "hooks-missing-codex.tmp-2147483646",
    ];
    let quiet: Vec<PathBuf> = (0..notes.len())
        .map(|number| {
            machine.asked(
                &machine.plain(&format!("quiet-{number}")),
                "Ask the noted nyala",
            )
        })
        .collect();
    let gone = machine.plain("gone");
    machine.session_start(&gone);
    let removed = machine.asked(&gone, "Ask the marked nyala");
    std::fs::remove_dir_all(&gone).unwrap();
    let mut all: Vec<&Path> = quiet.iter().map(PathBuf::as_path).collect();
    all.push(&removed);
    machine.long_ago(&all, 91);
    for (area, note) in quiet.iter().zip(notes) {
        write(&area.join(note), "new");
    }
    for note in notes {
        write(&removed.join(note), "new");
    }

    machine.sessions(&main, 8);

    assert!(!machine.held("noted nyala"));
    assert!(!machine.held("marked nyala"));
    assert!(!removed.exists(), "{:?}", files_under(&removed));
}

#[test]
fn a_directory_whose_lock_cannot_be_had_is_not_looked_into() {
    let machine = Machine::new("locked-unwalked");
    let main = machine.repository("main");
    let area = machine.asked(&machine.plain("folder"), "Ask the locked lynx");
    write(&area.join("index.lock"), "");

    machine.sessions(&main, 2);
    assert!(!area.join("looked").exists());

    std::fs::remove_file(area.join("index.lock")).unwrap();
    machine.session_start(&main);
    assert!(area.join("looked").exists());
}

#[test]
fn a_blocked_takeover_leaves_one_gap_for_the_same_work() {
    let machine = Machine::new("takeover-once");
    let main = machine.repository("main");
    machine.session_start(&main);
    let path = machine.scratch.root.join("linked");
    let linked = linked_worktree(&main, &path, "one");
    machine.session_start(&linked);
    machine.prompt(&linked, "Ask the waiting wombat");
    let area = machine.area(&linked);
    remove_worktree(&main, &linked);
    let told = || machine.gaps(&main, "checkout-gone").len();

    mode(&area, 0o500);
    machine.sessions(&main, 6);
    mode(&area, 0o700);
    assert_eq!(told(), 1);
    machine.session_start(&main);
    assert_eq!(told(), 2);

    let again = linked_worktree(&main, &path, "two");
    machine.session_start(&again);
    machine.prompt(&again, "Ask the second wombat");
    remove_worktree(&main, &again);
    mode(&area, 0o500);
    machine.sessions(&main, 3);
    mode(&area, 0o700);
    assert_eq!(told(), 3);
}

#[test]
fn folder_records_beyond_one_sessions_share_are_read_in_turn() {
    let machine = Machine::new("turn-share");
    let main = machine.repository("main");
    let folders = machine.crowd(40);
    let gone = machine.last_of(&folders);
    let area = machine.asked(&gone, "Ask the crowded caracal");
    std::fs::remove_dir_all(&gone).unwrap();
    machine.long_ago(&[&area], 91);
    let _ = std::fs::remove_file(machine.turn());

    machine.session_start(&main);
    assert!(machine.held("crowded caracal"));

    machine.sessions(&main, 2);
    assert!(!machine.held("crowded caracal"));
    assert!(!area.exists(), "{:?}", files_under(&area));
}

#[test]
fn what_is_left_due_in_a_gone_folder_is_taken_up_by_the_next_session() {
    let machine = Machine::new("turn-pending");
    let main = machine.repository("main");
    let folders = machine.crowd(40);
    let gone = machine.last_of(&folders);
    let area = machine.asked(&gone, "Ask the undecided civet");
    std::fs::remove_dir_all(&gone).unwrap();
    let writer = Running::new();
    let lingering = old_prompt_by(&area, &writer.pid(), "Ask the lingering civet", 120);
    stopped_after(&area, &lingering);
    machine.long_ago(&[&area], 91);
    machine.sessions(&main, 3);
    assert!(!machine.held("undecided civet"));
    assert!(machine.held("lingering civet"));

    writer.end();
    let mut turn: Value = serde_json::from_slice(&std::fs::read(machine.turn()).unwrap()).unwrap();
    turn["after"] = json!("");
    std::fs::write(machine.turn(), turn.to_string()).unwrap();
    machine.session_start(&main);
    assert!(!machine.held("lingering civet"));
}

fn unrecorded_year(label: &str) -> (Machine, PathBuf, PathBuf) {
    let machine = Machine::new(label);
    let main = machine.repository("main");
    let folder = machine.year("folder");
    (machine, main, folder)
}

fn kept_for_a_year(machine: &Machine, main: &Path, area: &Path) {
    machine.long_ago(&[area], 100);
    machine.sessions(main, 3);
    assert!(machine.held("year serval"));
}

#[test]
fn a_folder_the_events_name_counts_only_when_it_is_this_directorys() {
    let (machine, main, folder) = unrecorded_year("stop-id");
    let other = machine.plain("other");
    write(
        &other.join(".napl/policy.json"),
        &json!({"v": 1, "localRetentionDays": 90}).to_string(),
    );
    let area = machine.asked(&folder, "Ask the year serval");
    machine.hook(
        &folder,
        "post-tool",
        json!({"cwd": other, "tool_name": "Bash"}),
    );
    kept_for_a_year(&machine, &main, &area);
}

#[test]
fn the_newest_events_name_the_folder() {
    let (machine, main, folder) = unrecorded_year("stop-newest");
    let other = machine.plain("other");
    for _ in 0..16 {
        machine.hook(
            &folder,
            "post-tool",
            json!({"cwd": other, "tool_name": "Bash"}),
        );
    }
    let area = machine.asked(&folder, "Ask the year serval");
    kept_for_a_year(&machine, &main, &area);
}

#[test]
fn more_than_the_newest_event_is_asked_for_the_folder() {
    let (machine, main, folder) = unrecorded_year("stop-events");
    let other = machine.plain("other");
    let area = machine.asked(&folder, "Ask the year serval");
    for _ in 0..15 {
        machine.hook(
            &folder,
            "post-tool",
            json!({"cwd": other, "tool_name": "Bash"}),
        );
    }
    kept_for_a_year(&machine, &main, &area);
}

#[test]
fn more_than_the_newest_segment_is_read_for_the_folder() {
    let (machine, main, folder) = unrecorded_year("stop-segments");
    let area = machine.asked(&folder, "Ask the year serval");
    for serial in 0..255_u64 {
        let id = ulid::encode(now_millis() + 1000 + serial, 7);
        let value =
            record::disposition(&id, &ulid::encode(now_millis(), 3), "transient", None, "t");
        let path = area.join("segments").join(format!("{id}-{DEAD}.jsonl"));
        std::fs::write(path, record::frame(&value)).unwrap();
    }
    kept_for_a_year(&machine, &main, &area);
}

fn linked_with_a_draft(label: &str) -> (Machine, PathBuf, PathBuf, PathBuf) {
    let machine = Machine::new(label);
    let main = machine.repository("main");
    let linked = linked_worktree(&main, &machine.scratch.root.join("linked"), "linked");
    machine.session_start(&linked);
    let asked = machine.prompt(&linked, "Ask the kept kudu");
    machine.drafted(&linked, &asked, "Kudus ship free.");
    let identity = main.join(".git/napl-repository");
    (machine, main, linked, identity)
}

#[test]
fn a_checkout_whose_repository_id_can_no_longer_be_had_keeps_its_record() {
    let (machine, main, linked, identity) = linked_with_a_draft("stop-stays");
    mode(&identity, 0o000);
    machine.session_start(&linked);
    mode(&identity, 0o600);
    remove_worktree(&main, &linked);

    machine.session_start(&main);

    let gaps = machine.gaps(&main, "checkout-gone");
    assert!(
        gaps.iter()
            .any(|gap| gap.contains("1 waiting draft(s) taken over")),
        "{gaps:?}"
    );
}

#[test]
fn the_days_follow_the_workspace_while_the_repository_id_cannot_be_had() {
    let (machine, _, linked, identity) = linked_with_a_draft("stop-follows");
    let area = machine.area(&linked);
    mode(&identity, 0o000);
    keep_for(&linked, 365);
    machine.session_start(&linked);
    mode(&identity, 0o600);

    assert_eq!(machine.record(&area)["days"], 365);
    assert!(machine.record(&area)["folder"].is_null());
}

#[test]
fn a_record_keeps_its_days_on_a_branch_without_napl() {
    let machine = Machine::new("stop-branch");
    let main = machine.repository("main");
    let linked = linked_worktree(&main, &machine.scratch.root.join("linked"), "linked");
    keep_for(&linked, 365);
    machine.session_start(&linked);
    let area = machine.asked(&linked, "Ask the year serval");
    std::fs::remove_dir_all(linked.join(".napl")).unwrap();
    machine.session_start(&linked);
    assert_eq!(machine.record(&area)["days"], 365);
    remove_worktree(&main, &linked);

    machine.long_ago(&[&area], 100);
    machine.sessions(&main, 3);
    assert!(machine.held("year serval"));
}

#[test]
fn a_swept_folder_is_looked_at_again_within_ninety_days() {
    let (machine, main, folder) = unrecorded_year("stop-wake");
    let area = machine.asked(&folder, "Ask the year serval");
    kept_for_a_year(&machine, &main, &area);
    keep_for(&folder, 90);

    machine.long_ago(&[&area], 91);
    machine.sessions(&main, 3);

    assert!(!machine.held("year serval"));
}

#[test]
fn the_snapshots_of_a_directory_without_a_record_go_by_its_folders_days() {
    let (machine, main, folder) = unrecorded_year("stop-snapshots");
    let area = machine.asked(&folder, "Ask the year serval");
    assert!(!files_under(&area.join("snapshots")).is_empty());
    kept_for_a_year(&machine, &main, &area);
    assert!(!files_under(&area.join("snapshots")).is_empty());

    machine.long_ago(&[&area], 266);
    machine.sessions(&main, 3);
    assert!(files_under(&area.join("snapshots")).is_empty());
}

const SILENT_POLICY: &str = r#"{"v": 1}"#;

#[test]
fn a_policy_that_names_no_days_shortens_nothing() {
    let machine = Machine::new("days-silent");
    let main = machine.repository("main");
    let repo = machine.repository("repo");
    let removed = machine.year("removed");
    keep_for(&repo, 365);
    machine.session_start(&repo);
    let area = machine.asked(&repo, "Ask the silent serval");
    let asked = machine.prompt(&repo, "Ask the drafted serval");
    machine.drafted(&repo, &asked, "Servals ship free.");
    machine.session_start(&removed);
    let away = machine.asked(&removed, "Ask the departed serval");
    write(&repo.join(".napl/policy.json"), SILENT_POLICY);
    write(&removed.join(".napl/policy.json"), SILENT_POLICY);
    machine.session_start(&removed);
    std::fs::remove_dir_all(&removed).unwrap();

    machine.long_ago(&[&area, &away], 100);
    machine.session_start(&repo);
    machine.sessions(&main, 3);
    assert!(machine.held("silent serval"));
    assert!(machine.held("departed serval"));
    assert!(!files_under(&area.join("proposals")).is_empty());
    assert_eq!(machine.record(&area)["days"], 365);

    machine.long_ago(&[&area, &away], 266);
    machine.session_start(&repo);
    machine.sessions(&main, 3);
    assert!(!machine.held("silent serval"));
    assert!(!machine.held("departed serval"));
    assert!(files_under(&area.join("proposals")).is_empty());

    let later = machine.prompt(&repo, "Ask the shorter serval");
    machine.settle(&repo, &later, "transient");
    machine.long_ago(&[&area], 40);
    machine.session_start(&repo);
    assert!(machine.held("shorter serval"));
    keep_for(&repo, 30);
    machine.session_start(&repo);
    assert!(!machine.held("shorter serval"));
    assert_eq!(machine.record(&area)["days"], 30);

    write(&repo.join(".napl/policy.json"), SILENT_POLICY);
    machine.session_start(&repo);
    assert_eq!(machine.record(&area)["days"], 90);

    let never = machine.outside_git("never");
    write(&never.join(".napl/policy.json"), SILENT_POLICY);
    machine.session_start(&never);
    let unread = machine.asked(&never, "Ask the unread serval");
    machine.long_ago(&[&unread], 89);
    machine.session_start(&never);
    assert!(machine.held("unread serval"));
    machine.long_ago(&[&unread], 2);
    machine.session_start(&never);
    assert!(!machine.held("unread serval"));
}

fn drafts_of(area: &Path) -> usize {
    files_under(&area.join("proposals")).len()
}

struct Takeover {
    machine: Machine,
    main: PathBuf,
    own: PathBuf,
}

impl Takeover {
    fn new(label: &str) -> Takeover {
        let machine = Machine::new(label);
        let main = machine.repository("main");
        let own = machine.area(&main);
        Takeover { machine, main, own }
    }

    fn worktree(&self, name: &str, days: Option<u64>) -> PathBuf {
        let linked = linked_worktree(&self.main, &self.machine.scratch.root.join(name), name);
        if let Some(days) = days {
            keep_for(&linked, days);
        }
        self.machine.session_start(&linked);
        linked
    }

    fn draft_in(&self, ws: &Path, sentence: &str) -> PathBuf {
        let asked = self.machine.prompt(ws, &format!("Ask this: {sentence}"));
        self.machine.drafted(ws, &asked, sentence);
        self.machine.area(ws)
    }

    fn after(&self, days: u64) -> String {
        self.machine.long_ago(&[&self.own], days);
        self.machine.session_start(&self.main)
    }
}

#[test]
fn what_is_taken_over_keeps_the_longer_days() {
    let case = Takeover::new("taken-longer");
    let linked = case.worktree("linked", Some(365));
    let from = case.draft_in(&linked, "Pumas ship free.");
    write(&from.join("decisions/d1.json"), r#"{"id":"d1"}"#);
    case.machine.session_start(&case.main);
    case.draft_in(&case.main, "Lynxes ship free.");
    remove_worktree(&case.main, &linked);
    case.machine.long_ago(&[&from, &case.own], 100);

    let digest = case.machine.session_start(&case.main);

    assert_eq!(drafts_of(&case.own), 1, "only its own draft went");
    assert!(case.own.join("decisions/d1.json").exists());
    assert!(!digest.contains("draft "), "{digest}");
    let near = case.after(264);
    assert!(near.contains("draft "), "{near}");
    assert_eq!(drafts_of(&case.own), 1);
    assert!(case.own.join("decisions/d1.json").exists());
    case.after(2);
    assert_eq!(drafts_of(&case.own), 0);
    assert!(!case.own.join("decisions/d1.json").exists());
    let gaps = case.machine.gaps(&case.main, "draft-expired");
    assert!(
        gaps.iter().any(|gap| gap.contains("after 365 days")),
        "{gaps:?}"
    );
    assert!(files_under(&case.own.join("taken-days")).is_empty());

    let case = Takeover::new("taken-twice");
    let first = case.worktree("first", Some(365));
    case.draft_in(&first, "Okapis ship free.");
    let second = case.worktree("second", None);
    remove_worktree(&case.main, &first);
    case.machine.session_start(&second);
    assert_eq!(drafts_of(&case.machine.area(&second)), 1);
    let from = case.machine.area(&second);
    remove_worktree(&case.main, &second);
    case.machine.long_ago(&[&from], 100);
    case.machine.session_start(&case.main);
    assert_eq!(drafts_of(&case.own), 1);
    keep_for(&case.main, 30);
    case.after(264);
    assert_eq!(drafts_of(&case.own), 1);
    case.after(2);
    assert_eq!(drafts_of(&case.own), 0);

    let case = Takeover::new("taken-by-longer");
    let linked = case.worktree("linked", Some(30));
    let from = case.draft_in(&linked, "Tapirs ship free.");
    keep_for(&case.main, 365);
    remove_worktree(&case.main, &linked);
    case.machine.session_start(&case.main);
    assert_eq!(drafts_of(&from), 0);
    case.after(364);
    assert_eq!(drafts_of(&case.own), 1);
    case.after(2);
    assert_eq!(drafts_of(&case.own), 0);

    let case = Takeover::new("taken-gone");
    let elsewhere = case.machine.repository("elsewhere");
    let first = case.worktree("first", Some(365));
    let begun = case.draft_in(&first, "Civets ship free.");
    write(&begun.join("decisions/d1.json"), r#"{"id":"d1"}"#);
    let second = case.worktree("second", None);
    remove_worktree(&case.main, &first);
    case.machine.session_start(&second);
    let from = case.machine.area(&second);
    remove_worktree(&case.main, &second);
    case.machine.long_ago(&[&from], 100);
    case.machine.sessions(&elsewhere, 2);
    assert_eq!(drafts_of(&from), 1);
    assert!(from.join("decisions/d1.json").exists());
    case.machine.long_ago(&[&from], 266);
    case.machine.sessions(&elsewhere, 2);
    assert!(!from.exists(), "{:?}", files_under(&from));

    let case = Takeover::new("taken-torn");
    let linked = case.worktree("linked", Some(365));
    case.draft_in(&linked, "Genets ship free.");
    remove_worktree(&case.main, &linked);
    case.machine.session_start(&case.main);
    let notes = files_under(&case.own.join("taken-days"));
    assert_eq!(notes.len(), 1);
    write(&notes[0], "torn");
    case.after(400);
    assert_eq!(drafts_of(&case.own), 1);
}

const TORN_POLICY: &str = "<<<<<<< HEAD\n{\"v\":1}";

#[test]
fn a_folder_removed_while_no_number_is_read_is_kept_ninety_days() {
    for (label, torn) in [("ninety-torn", true), ("ninety-away", false)] {
        let machine = Machine::new(label);
        let elsewhere = machine.repository("elsewhere");
        let main = machine.repository("main");
        let folder = machine.outside_git("folder");
        let linked = linked_worktree(&main, &machine.scratch.root.join("linked"), "linked");
        let mut areas = Vec::new();
        for (ws, text) in [
            (&folder, "Ask the plain stork"),
            (&linked, "Ask the linked stork"),
        ] {
            keep_for(ws, 30);
            machine.session_start(ws);
            let asked = machine.prompt(ws, text);
            machine.settle(ws, &asked, "transient");
            areas.push(machine.area(ws));
        }
        let wanted = machine.prompt(&linked, "Ask the drafted stork");
        machine.drafted(&linked, &wanted, "Storks ship free.");
        for ws in [&folder, &linked] {
            match torn {
                true => write(&ws.join(".napl/policy.json"), TORN_POLICY),
                false => std::fs::rename(ws.join(".napl"), ws.join("away")).unwrap(),
            }
            machine.session_start(ws);
        }
        std::fs::remove_dir_all(&folder).unwrap();
        remove_worktree(&main, &linked);
        let all: Vec<&Path> = areas.iter().map(PathBuf::as_path).collect();
        let left = || {
            (
                machine.held("plain stork"),
                machine.held("linked stork"),
                drafts_of(&areas[1]),
            )
        };

        machine.long_ago(&all, 40);
        machine.sessions(&elsewhere, 3);
        assert_eq!(left(), (true, true, 1), "{label}");

        machine.long_ago(&all, 51);
        machine.sessions(&elsewhere, 3);
        assert_eq!(left(), (false, false, 0), "{label}");
    }
}

#[test]
fn the_days_of_a_record_count_for_no_other_repository() {
    let machine = Machine::new("days-reused");
    let main = machine.repository("main");
    let used = machine.repository("used");
    keep_for(&used, 3650);
    machine.session_start(&used);
    std::fs::remove_dir_all(&used).unwrap();
    let used = machine.repository("used");
    machine.session_start(&used);
    let area = machine.asked(&used, "Ask the reused stork");
    assert_eq!(machine.record(&area)["days"], 90);
    machine.long_ago(&[&area], 91);
    machine.session_start(&used);
    assert!(!machine.held("reused stork"));

    let moved = machine.repository("moved");
    keep_for(&moved, 3650);
    machine.session_start(&moved);
    let back = machine.asked(&moved, "Ask the returning stork");
    let nameless = machine.repository("nameless");
    keep_for(&nameless, 3650);
    machine.session_start(&nameless);
    let bare = machine.asked(&nameless, "Ask the nameless stork");
    let outside = machine.outside_git("outside");
    keep_for(&outside, 3650);
    machine.session_start(&outside);
    let late = machine.asked(&outside, "Ask the outside stork");
    for ws in [&moved, &nameless, &outside] {
        write(&ws.join(".napl/policy.json"), SILENT_POLICY);
    }
    let aside = machine.scratch.root.join("aside");
    std::fs::rename(&moved, &aside).unwrap();
    machine.sessions(&main, 3);
    std::fs::rename(&aside, &moved).unwrap();
    std::fs::remove_dir_all(nameless.join(".git")).unwrap();
    git(&outside, &["init", "--quiet"]);

    machine.long_ago(&[&back, &bare, &late], 91);
    for (ws, kept, text) in [
        (&moved, &back, "returning stork"),
        (&nameless, &bare, "nameless stork"),
        (&outside, &late, "outside stork"),
    ] {
        machine.session_start(ws);
        assert!(machine.held(text), "{text}");
        assert_eq!(machine.record(kept)["days"], 3650, "{text}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_takeover_syncs_its_notes_once_before_the_first_draft_moves() {
    if std::process::Command::new("strace")
        .arg("-V")
        .output()
        .is_err()
    {
        eprintln!("CANNOT-DECIDE: strace is not installed, no sync was counted");
        return;
    }
    let case = Takeover::new("taken-syncs");
    let linked = case.worktree("linked", Some(365));
    let from = case.machine.area(&linked);
    for number in 0..100 {
        let draft = json!({"id": format!("p-{number}"), "module": "pricing"});
        write(
            &from.join(format!("proposals/p-{number}.json")),
            &draft.to_string(),
        );
    }
    case.machine.session_start(&case.main);
    remove_worktree(&case.main, &linked);
    let log = case.machine.scratch.root.join("syncs");
    let output = run(
        &case.main,
        "strace",
        &[
            "-f",
            "-qq",
            "-y",
            "-e",
            "trace=fsync,fdatasync,rename,renameat,renameat2",
            "-o",
            log.to_str().unwrap(),
            NAPL,
            "hook",
            "claude-code",
            "session-start",
        ],
        &[("XDG_DATA_HOME", case.machine.data.to_str().unwrap())],
        &json!({"session_id": "s1", "cwd": case.main}).to_string(),
    );
    assert!(output.status.success());
    let traced = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = traced.lines().collect();
    let synced: Vec<usize> = (0..lines.len())
        .filter(|at| lines[*at].contains("sync("))
        .collect();
    let first_move = lines
        .iter()
        .position(|line| line.contains("rename") && line.contains("/proposals/p-"))
        .unwrap();
    let of_notes: Vec<&usize> = synced
        .iter()
        .filter(|at| lines[**at].contains("taken-days"))
        .collect();

    assert_eq!(drafts_of(&case.own), 100);
    assert_eq!(files_under(&case.own.join("taken-days")).len(), 100);
    assert!(synced.len() <= 6, "{} syncs", synced.len());
    assert_eq!(of_notes.len(), 1, "{of_notes:?}");
    assert!(*of_notes[0] < first_move);
    assert!(lines[*of_notes[0]].contains("taken-days>"));
}

#[test]
fn a_record_that_cannot_be_rewritten_shortens_nothing_in_its_own_sweep() {
    let machine = Machine::new("stop-floor");
    let folder = machine.outside_git("folder");
    keep_for(&folder, 30);
    machine.session_start(&folder);
    let asked = machine.prompt(&folder, "Ask the floored serval");
    machine.settle(&folder, &asked, "transient");
    let area = machine.area(&folder);
    write(&folder.join(".napl/policy.json"), TORN_POLICY);
    machine.long_ago(&[&area], 40);

    mode(&area, 0o500);
    machine.session_start(&folder);
    mode(&area, 0o700);

    assert_eq!(machine.record(&area)["days"], 30);
    assert!(machine.held("floored serval"));
}

fn silent_after_a_year(label: &str) -> (Machine, PathBuf, PathBuf, PathBuf) {
    let (machine, main, folder) = unrecorded_year(label);
    let area = machine.asked(&folder, "Ask the year serval");
    kept_for_a_year(&machine, &main, &area);
    write(&folder.join(".napl/policy.json"), SILENT_POLICY);
    machine.long_ago(&[&area], 100);
    (machine, main, folder, area)
}

#[test]
fn the_seen_days_hold_for_a_standing_folder_that_names_none() {
    let (machine, main, _, _) = silent_after_a_year("stop-standing");

    machine.sessions(&main, 3);

    assert!(machine.held("year serval"));
}

#[test]
fn a_folder_without_a_record_takes_the_seen_days_into_its_own_session() {
    let (machine, _, folder, area) = silent_after_a_year("stop-own");

    machine.session_start(&folder);

    assert!(machine.held("year serval"));
    assert_eq!(machine.record(&area)["days"], 365);
}
