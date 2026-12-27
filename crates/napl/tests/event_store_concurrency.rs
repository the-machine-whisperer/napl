use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use napl::event_store::indexer::{self, IndexError};
use napl::event_store::reader::{self, Record, CORRUPT_RECORD, HOOK_INCOMPLETE, TORN_TAIL};
use napl::event_store::{clock, layout, record, usable, writer};
use serde_json::{json, Value};

const NAPL: &str = env!("CARGO_BIN_EXE_napl");
const SCRATCH: &str = env!("CARGO_TARGET_TMPDIR");
const HOOK_PROCESSES: usize = 32;
const WAVES_VARIABLE: &str = "NAPL_EVENT_STORE_WAVES";
const MCP_WORKSPACE_VARIABLE: &str = "NAPL_EVENT_STORE_MCP_WORKSPACE";
const MCP_STOP_VARIABLE: &str = "NAPL_EVENT_STORE_MCP_STOP";
const DEFAULT_WAVES: usize = 6;
const DEAD_WRITER: &str = "2147483646";
const HOOK_DEADLINE: Duration = Duration::from_secs(60);

struct Rig {
    root: PathBuf,
    xdg: PathBuf,
    home: PathBuf,
    project: PathBuf,
    workspace: PathBuf,
}

impl Rig {
    fn new(label: &str) -> Rig {
        let root = Path::new(SCRATCH).join(format!("event-store-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let project = root.join("project");
        fs::create_dir_all(project.join(".napl")).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        let xdg = root.join("xdg");
        let id = layout::workspace_id(&project);
        let workspace = layout::workspace_dir(&xdg, &id);
        Rig {
            home: root.join("home"),
            root,
            xdg,
            project,
            workspace,
        }
    }

    fn segments(&self) -> PathBuf {
        layout::segments_dir(&self.workspace)
    }

    fn command(&self, harness: &str, event: &str) -> Command {
        let mut command = Command::new(NAPL);
        command
            .args(["hook", harness, event])
            .current_dir(&self.project)
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_DATA_HOME", &self.xdg)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn spawn(&self, harness: &str, event: &str, payload: &[u8]) -> Child {
        let mut child = self.command(harness, event).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let bytes = payload.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
        child
    }

    fn run(&self, harness: &str, event: &str, payload: &[u8]) -> Output {
        self.spawn(harness, event, payload)
            .wait_with_output()
            .unwrap()
    }
}

fn prompt_payload(tag: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "session_id": "sess-v44",
        "transcript_path": "/home/dev/.claude/projects/p/sess-v44.jsonl",
        "cwd": "/home/dev/project",
        "hook_event_name": "UserPromptSubmit",
        "prompt": tag,
    }))
    .unwrap()
}

fn assert_allowed(output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    if output.stdout.is_empty() {
        return;
    }
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        reply.get("decision").is_none() && reply.get("continue").is_none(),
        "a hook never blocks here: {reply}"
    );
}

fn wait_within(mut child: Child, deadline: Duration) -> Output {
    let start = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if start.elapsed() > deadline {
            let _ = child.kill();
            panic!("a hook was still running after {deadline:?}: it waited on something");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn events_of(records: &[Record]) -> Vec<&Record> {
    records
        .iter()
        .filter(|found| record::kind_of(&found.value) == Some("event"))
        .collect()
}

fn count_from_env(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|text| text.parse().ok())
        .filter(|count| *count > 0)
        .unwrap_or(default)
}

fn spawn_mcp_writer(rig: &Rig, stop: &Path) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "mcp_writer_child", "--test-threads=1"])
        .env(MCP_WORKSPACE_VARIABLE, &rig.workspace)
        .env(MCP_STOP_VARIABLE, stop)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn mcp_writer_child() {
    let (Some(workspace), Some(stop)) = (
        std::env::var_os(MCP_WORKSPACE_VARIABLE),
        std::env::var_os(MCP_STOP_VARIABLE),
    ) else {
        return;
    };
    let workspace = PathBuf::from(workspace);
    let stop = PathBuf::from(stop);
    let segments = layout::segments_dir(&workspace);
    let mut segment = writer::create(&segments, &std::process::id().to_string()).unwrap();
    let own = segment.name().to_string();
    let mut complete: BTreeSet<String> = BTreeSet::new();
    let mut dispositioned: BTreeSet<String> = BTreeSet::new();
    loop {
        let stopping = stop.exists();
        let pending: Vec<String> = reader::list_segments(&segments)
            .unwrap()
            .into_iter()
            .filter(|name| *name != own && !complete.contains(name))
            .collect();
        let scanned = reader::scan_named(&segments, &pending);
        for found in events_of(&scanned.records) {
            if dispositioned.insert(found.id.clone()) {
                let id = segment.next_id();
                let at = clock::rfc3339(clock::now_millis());
                segment
                    .append(&record::disposition(&id, &found.id, "accepted", None, &at))
                    .unwrap();
            }
        }
        for summary in &scanned.segments {
            let finished = scanned.records.iter().any(|found| {
                found.segment == summary.name && record::kind_of(&found.value) == Some("event")
            });
            if finished {
                complete.insert(summary.name.clone());
            }
        }
        if stopping {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn thirty_two_hooks_and_one_mcp_writer_lose_duplicate_and_tear_nothing() {
    let waves = count_from_env(WAVES_VARIABLE, DEFAULT_WAVES);
    let rig = Rig::new("concurrency");
    let stop = rig.root.join("stop");
    let mcp = spawn_mcp_writer(&rig, &stop);
    let mut expected: BTreeSet<String> = BTreeSet::new();
    for wave in 0..waves {
        let mut running = Vec::new();
        for slot in 0..HOOK_PROCESSES {
            let tag = format!("w{wave:05}-p{slot:02}");
            running.push(rig.spawn("claude-code", "prompt", &prompt_payload(&tag)));
            expected.insert(tag);
        }
        for child in running {
            assert_allowed(&wait_within(child, HOOK_DEADLINE));
        }
    }
    fs::write(&stop, b"stop").unwrap();
    assert!(
        wait_within(mcp, HOOK_DEADLINE).status.success(),
        "the MCP writer process failed"
    );

    let scanned = reader::scan(&rig.segments()).unwrap();
    let events = events_of(&scanned.records);
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for found in &events {
        let tag = found.value["event"]["prompt"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        *seen.entry(tag).or_default() += 1;
    }
    let lost = expected
        .iter()
        .filter(|tag| !seen.contains_key(*tag))
        .count();
    let duplicated = seen.values().filter(|count| **count > 1).count() + scanned.records.len()
        - scanned
            .records
            .iter()
            .map(|found| found.id.as_str())
            .collect::<BTreeSet<_>>()
            .len();
    let torn = scanned
        .gaps
        .iter()
        .filter(|gap| gap.reason == TORN_TAIL || gap.reason == CORRUPT_RECORD)
        .count();
    let dispositions = reader::latest_dispositions(&scanned.records);
    let disposition_records = scanned
        .records
        .iter()
        .filter(|found| record::kind_of(&found.value) == Some("disposition"))
        .count();
    println!(
        "V-44 hook_processes={} concurrent_hook_processes={HOOK_PROCESSES} mcp_writer_processes=1 events={} dispositions={} lost={lost} duplicated={duplicated} torn={torn}",
        waves * HOOK_PROCESSES,
        events.len(),
        disposition_records
    );
    assert_eq!(lost, 0, "lost records");
    assert_eq!(duplicated, 0, "duplicated records");
    assert_eq!(torn, 0, "torn or corrupt records");
    assert!(scanned.gaps.is_empty(), "{:?}", scanned.gaps);
    assert_eq!(events.len(), waves * HOOK_PROCESSES);
    assert_eq!(scanned.segments.len(), waves * HOOK_PROCESSES + 1);
    assert_eq!(
        disposition_records,
        events.len(),
        "one disposition per event, none lost or repeated"
    );
    assert_eq!(
        dispositions.keys().cloned().collect::<BTreeSet<_>>(),
        events
            .iter()
            .map(|found| found.id.clone())
            .collect::<BTreeSet<_>>()
    );
    assert!(scanned
        .records
        .windows(2)
        .all(|pair| pair[0].id < pair[1].id));

    let index = indexer::rebuild(&rig.workspace).unwrap();
    assert_eq!(index["records"], scanned.records.len());
    assert_eq!(index["orderSha256"], reader::order_digest(&scanned.records));
    assert_eq!(
        index["segments"].as_array().unwrap().len(),
        scanned.segments.len()
    );
    let first = fs::read(rig.workspace.join(layout::INDEX)).unwrap();
    indexer::rebuild(&rig.workspace).unwrap();
    assert_eq!(
        first,
        fs::read(rig.workspace.join(layout::INDEX)).unwrap(),
        "the index is derived and rebuildable"
    );
}

#[test]
fn hooks_never_wait_on_the_index_lock() {
    let rig = Rig::new("lock");
    layout::make_dirs(&rig.workspace).unwrap();
    let held = indexer::acquire(&rig.workspace).unwrap();
    let flocked = fs::File::open(rig.workspace.join(layout::LOCK)).unwrap();
    flocked.lock().unwrap();
    let start = Instant::now();
    let running: Vec<Child> = (0..HOOK_PROCESSES)
        .map(|slot| {
            rig.spawn(
                "codex",
                "prompt",
                &prompt_payload(&format!("held-{slot:02}")),
            )
        })
        .collect();
    for child in running {
        assert_allowed(&wait_within(child, HOOK_DEADLINE));
    }
    println!(
        "V-44 held-lock wave of {HOOK_PROCESSES} hooks took {:?}",
        start.elapsed()
    );
    let scanned = reader::scan(&rig.segments()).unwrap();
    assert_eq!(events_of(&scanned.records).len(), HOOK_PROCESSES);
    assert!(matches!(
        indexer::rebuild(&rig.workspace),
        Err(IndexError::Locked { .. })
    ));
    drop(flocked);
    drop(held);
    assert!(indexer::rebuild(&rig.workspace).is_ok());
}

#[test]
fn a_torn_last_record_is_skipped_reported_and_kept_out_of_the_index() {
    let rig = Rig::new("torn");
    for slot in 0..3 {
        assert_allowed(&rig.run("codex", "prompt", &prompt_payload(&format!("real-{slot}"))));
    }
    let segments = rig.segments();
    let id = "7ZZZZZZZZZ0000000000000001";
    let torn_event = record::frame(&record::event(
        "7ZZZZZZZZZ0000000000000002",
        json!({"prompt": "cut here"}),
    ));
    let mut bytes = record::frame(&record::started(id, "codex", "prompt", "t", DEAD_WRITER));
    bytes.extend_from_slice(&torn_event[..torn_event.len() / 2]);
    let torn_name = format!("{id}-{DEAD_WRITER}.jsonl");
    fs::write(segments.join(&torn_name), bytes).unwrap();

    let scanned = reader::scan(&segments).unwrap();
    assert_eq!(
        events_of(&scanned.records).len(),
        3,
        "the torn event is skipped"
    );
    let reasons: Vec<&str> = scanned
        .gaps
        .iter()
        .filter(|gap| gap.segment == torn_name)
        .map(|gap| gap.reason)
        .collect();
    assert!(
        reasons.contains(&TORN_TAIL) && reasons.contains(&HOOK_INCOMPLETE),
        "{reasons:?}"
    );
    assert_eq!(
        scanned
            .gaps
            .iter()
            .filter(|gap| gap.segment != torn_name)
            .count(),
        0
    );

    let index = indexer::rebuild(&rig.workspace).unwrap();
    assert_eq!(index["records"], 7);
    assert!(index["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|gap| gap["reason"] == TORN_TAIL));
    assert_eq!(index["orderSha256"], reader::order_digest(&scanned.records));
}

#[test]
fn the_store_is_private_to_the_user() {
    let rig = Rig::new("modes");
    assert_allowed(&rig.run("cursor", "stop", &prompt_payload("modes")));
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&rig.segments()), 0o700);
    assert_eq!(mode(&rig.workspace), 0o700);
    assert_eq!(mode(&rig.xdg.join("napl")), 0o700);
    let names = reader::list_segments(&rig.segments()).unwrap();
    assert_eq!(names.len(), 1);
    assert_eq!(mode(&rig.segments().join(&names[0])), 0o600);
    indexer::rebuild(&rig.workspace).unwrap();
    for name in [layout::INDEX, layout::SECRET] {
        assert_eq!(mode(&rig.workspace.join(name)), 0o600, "{name}");
    }
    assert!(
        !rig.workspace.join(layout::LOCK).exists(),
        "the lock is held only while indexing"
    );
}

#[test]
fn a_hook_with_a_bad_payload_still_allows_and_leaves_a_capture_gap() {
    let rig = Rig::new("malformed");
    for payload in [&b"{\"prompt\":\"cut"[..], b"", b"[1,2,3]", b"\xff\xfe\x00"] {
        assert_allowed(&rig.run("claude-code", "prompt", payload));
    }
    let scanned = reader::scan(&rig.segments()).unwrap();
    let reasons: BTreeSet<String> = scanned
        .records
        .iter()
        .filter(|found| record::kind_of(&found.value) == Some("gap"))
        .filter_map(|found| found.value["reason"].as_str().map(str::to_string))
        .collect();
    assert_eq!(
        reasons,
        BTreeSet::from([
            "malformed-payload".to_string(),
            "payload-not-object".to_string()
        ])
    );
    assert_eq!(scanned.gaps.len(), 0);
}

#[test]
fn a_one_mebibyte_prompt_is_captured_whole() {
    let rig = Rig::new("large");
    let prompt = "napl ".repeat((1 << 20) / 5 + 1);
    let output = rig.run("codex", "prompt", &prompt_payload(&prompt));
    assert_allowed(&output);
    let scanned = reader::scan(&rig.segments()).unwrap();
    let events = events_of(&scanned.records);
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].value["event"]["prompt"].as_str().unwrap().len(),
        prompt.len()
    );
    assert!(scanned.gaps.is_empty());
}

#[test]
fn a_hook_allows_when_the_store_cannot_be_written() {
    let rig = Rig::new("unwritable");
    fs::create_dir_all(&rig.xdg).unwrap();
    fs::write(rig.xdg.join("napl"), b"a file where the data dir should be").unwrap();
    let output = rig.run("copilot", "stop", &prompt_payload("blocked"));
    assert_allowed(&output);
    assert!(String::from_utf8_lossy(&output.stderr).starts_with("napl hook: "));

    if unsafe { libc::geteuid() } != 0 {
        let rig = Rig::new("read-only");
        fs::create_dir_all(&rig.xdg).unwrap();
        fs::set_permissions(&rig.xdg, fs::Permissions::from_mode(0o555)).unwrap();
        let output = rig.run("copilot", "stop", &prompt_payload("blocked"));
        fs::set_permissions(&rig.xdg, fs::Permissions::from_mode(0o755)).unwrap();
        assert_allowed(&output);
    }
}

#[test]
fn a_hook_allows_without_any_data_home_or_arguments() {
    let rig = Rig::new("bare");
    let mut command = rig.command("codex", "stop");
    command.env_clear().args(Vec::<String>::new());
    let output = command.spawn().unwrap().wait_with_output().unwrap();
    assert_allowed(&output);

    let mut bare = Command::new(NAPL);
    bare.arg("hook")
        .current_dir(&rig.project)
        .env_clear()
        .env("HOME", &rig.home)
        .env("XDG_DATA_HOME", &rig.xdg)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    assert_allowed(&bare.output().unwrap());
    let scanned = reader::scan(&rig.segments()).unwrap();
    assert_eq!(scanned.records.len(), 2);
    assert_eq!(scanned.records[0].value["event"], "unknown");
    assert_eq!(scanned.records[0].value["harness"], "generic");
}

#[test]
fn the_hook_verb_is_listed_in_help() {
    let rig = Rig::new("help");
    let output = Command::new(NAPL)
        .args(["--help", "--json"])
        .current_dir(&rig.project)
        .output()
        .unwrap();
    let help: Value = serde_json::from_slice(&output.stdout).unwrap();
    let names: Vec<&str> = help["commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|command| command["name"].as_str())
        .collect();
    assert!(names.contains(&"hook"), "{names:?}");
}

#[test]
fn a_store_another_hook_is_creating_is_usable() {
    let rig = Rig::new("appearing");
    for round in 0..2000 {
        let target = rig
            .root
            .join(format!("fresh-{round}/napl/workspaces/id/segments"));
        let gate = std::sync::Barrier::new(2);
        let answer = std::thread::scope(|scope| {
            scope.spawn(|| {
                gate.wait();
                layout::make_dirs(&target).unwrap();
            });
            gate.wait();
            usable::writable(&target)
        });
        assert!(answer.is_ok(), "round {round}: {answer:?}");
    }
    let dangling = rig.root.join("dangling");
    std::os::unix::fs::symlink(rig.root.join("nowhere"), &dangling).unwrap();
    assert!(usable::writable(&dangling.join("segments")).is_err());
}
