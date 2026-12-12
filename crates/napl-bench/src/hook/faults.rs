use crate::hook::layout::{
    listing, remove_tree, restore_permissions, write_baseline, Dirs, BASE_SEGMENT, INDEX, LOCK,
    SECRET,
};
use crate::hook::platform::{exit_signal, is_superuser, process_alive, set_mode};
use crate::hook::runner::{invoke, is_allow_outcome, Spec};
use serde_json::Value;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

pub const PROMPT_BYTES: usize = 1 << 20;
pub const KILL_AFTER: Duration = Duration::from_millis(2);
const RUN_TIMEOUT: Duration = Duration::from_secs(5);
const KILLED_SEGMENT: &str = "01J2KBENCH0000000000000001";
const TORN_RECORD: &str =
    "{\"kind\":\"event\",\"harness\":\"claude-code\",\"event\":\"prompt\",\"prompt\":\"Add a ret";

const DISK_FULL_SCRIPT: &str = r#"set -e
cp -a "$1/." "$2/"
mount -t tmpfs -o size=32k,nr_inodes=64,mode=0755 tmpfs "$1"
cp -a "$2/." "$1/"
dd if=/dev/zero of="$1/.fill" bs=1k 2>/dev/null || true
i=0
while true 2>/dev/null > "$1/.pad$i"; do i=$((i+1)); done
shift 2
exec "$@""#;

const DISK_FULL_PROBE: &str = r#"echo x > "$1/napl/workspaces/bench/segments/probe""#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    DiskFull,
    CorruptIndex,
    HeldLock,
    MalformedJson,
    PromptOneMiB,
    MissingSecret,
    ReadOnlyDataDir,
    SigkillDuringWrite,
}

pub const ALL: [Fault; 8] = [
    Fault::DiskFull,
    Fault::CorruptIndex,
    Fault::HeldLock,
    Fault::MalformedJson,
    Fault::PromptOneMiB,
    Fault::MissingSecret,
    Fault::ReadOnlyDataDir,
    Fault::SigkillDuringWrite,
];

impl Fault {
    pub fn name(self) -> &'static str {
        match self {
            Fault::DiskFull => "disk-full",
            Fault::CorruptIndex => "corrupt-index",
            Fault::HeldLock => "held-lock",
            Fault::MalformedJson => "malformed-json",
            Fault::PromptOneMiB => "prompt-1mib",
            Fault::MissingSecret => "missing-secret",
            Fault::ReadOnlyDataDir => "read-only-data-dir",
            Fault::SigkillDuringWrite => "sigkill-during-write",
        }
    }
}

#[derive(Debug)]
pub enum BuildError {
    Unavailable(String),
    Failed(String),
}

impl From<io::Error> for BuildError {
    fn from(error: io::Error) -> BuildError {
        BuildError::Failed(format!("infra: {error}"))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Present(String),
    Absent(String),
    Undecided(String),
}

pub struct State {
    pub fault: Fault,
    pub dirs: Dirs,
    pub wrapper: Vec<String>,
    pub payload: Vec<u8>,
    pub guards: Vec<File>,
    pub killed: Option<(u32, Option<i32>)>,
    pub kill_first: bool,
}

impl State {
    pub fn healthy(fault: Fault, dirs: Dirs, payload: &[u8]) -> State {
        State {
            fault,
            dirs,
            wrapper: Vec::new(),
            payload: payload.to_vec(),
            guards: Vec::new(),
            killed: None,
            kill_first: false,
        }
    }

    pub fn finish(self) {
        let root = self.dirs.root.clone();
        drop(self.guards);
        remove_tree(&root);
    }
}

pub fn padded_prompt_payload(base: &[u8]) -> Result<Vec<u8>, String> {
    let mut value: Value =
        serde_json::from_slice(base).map_err(|error| format!("base payload: {error}"))?;
    let object = value
        .as_object_mut()
        .ok_or("base payload is not an object")?;
    let filler: String = "napl "
        .repeat(PROMPT_BYTES / 5 + 1)
        .chars()
        .take(PROMPT_BYTES)
        .collect();
    object.insert("prompt".to_string(), Value::String(filler));
    serde_json::to_vec(&value).map_err(|error| error.to_string())
}

pub fn truncated_payload(base: &[u8]) -> Vec<u8> {
    let cut = (base.len() / 2).max(1).min(base.len());
    base[..cut].to_vec()
}

fn probe_unshare(root: &Path) -> Result<(), BuildError> {
    let mount_point = root.join("probe-mount");
    fs::create_dir_all(&mount_point)?;
    let outcome = Command::new("unshare")
        .args([
            "-rm",
            "sh",
            "-c",
            "mount -t tmpfs -o size=4k tmpfs \"$1\"",
            "sh",
        ])
        .arg(&mount_point)
        .stdout(Stdio::null())
        .output();
    let _ = fs::remove_dir(&mount_point);
    match outcome {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(BuildError::Unavailable("tool-absent:unshare".to_string()))
        }
        Err(error) => Err(BuildError::Failed(format!("infra: unshare: {error}"))),
        Ok(output) if !output.status.success() => Err(BuildError::Unavailable(format!(
            "infra: an unprivileged tmpfs mount is unavailable: {}",
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
        ))),
        Ok(_) => Ok(()),
    }
}

fn build_disk_full(state: &mut State) -> Result<(), BuildError> {
    probe_unshare(&state.dirs.root)?;
    let seed = state.dirs.root.join("seed");
    fs::create_dir_all(&seed)?;
    state.wrapper = ["unshare", "-rm", "sh", "-c", DISK_FULL_SCRIPT, "sh"]
        .iter()
        .map(|part| part.to_string())
        .chain([
            state.dirs.xdg.to_string_lossy().into_owned(),
            seed.to_string_lossy().into_owned(),
        ])
        .collect();
    Ok(())
}

fn build_held_lock(state: &mut State) -> Result<(), BuildError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(state.dirs.data.join(LOCK))?;
    writeln!(file, "{}", std::process::id())?;
    file.lock()?;
    state.guards.push(file);
    Ok(())
}

fn make_read_only(dirs: &Dirs) -> Result<(), BuildError> {
    if is_superuser() {
        return Err(BuildError::Unavailable(
            "infra: running as uid 0, where mode bits do not bind".to_string(),
        ));
    }
    let napl = dirs.xdg.join("napl");
    let workspaces = napl.join("workspaces");
    for file in [
        dirs.data.join(SECRET),
        dirs.data.join(INDEX),
        dirs.segments().join(BASE_SEGMENT),
    ] {
        set_mode(&file, 0o444)?;
    }
    for dir in [
        dirs.segments(),
        dirs.data.clone(),
        workspaces,
        napl,
        dirs.xdg.clone(),
    ] {
        set_mode(&dir, 0o555)?;
    }
    Ok(())
}

fn build_sigkill(state: &mut State) -> Result<(), BuildError> {
    let mut child = match Command::new("sleep")
        .arg("60")
        .stdout(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(BuildError::Unavailable("tool-absent:sleep".to_string()))
        }
        Err(error) => return Err(error.into()),
    };
    let pid = child.id();
    child.kill()?;
    let status = child.wait()?;
    state.killed = Some((pid, exit_signal(&status)));
    let name = format!("{KILLED_SEGMENT}-{pid}.jsonl");
    let mut file = File::create(state.dirs.segments().join(name))?;
    file.write_all(b"{\"kind\":\"started\",\"harness\":\"claude-code\"}\n")?;
    file.write_all(TORN_RECORD.as_bytes())?;
    state.kill_first = true;
    Ok(())
}

pub fn build(fault: Fault, root: &Path, base_payload: &[u8]) -> Result<State, BuildError> {
    let dirs = Dirs::new(root);
    write_baseline(&dirs)?;
    let mut state = State::healthy(fault, dirs, base_payload);
    let result = match fault {
        Fault::DiskFull => build_disk_full(&mut state),
        Fault::CorruptIndex => fs::write(
            state.dirs.data.join(INDEX),
            b"\x00\xff\xfe{\"v\":1,\"segments\":[\"01J2K",
        )
        .map_err(BuildError::from),
        Fault::HeldLock => build_held_lock(&mut state),
        Fault::MalformedJson => {
            state.payload = truncated_payload(base_payload);
            Ok(())
        }
        Fault::PromptOneMiB => padded_prompt_payload(base_payload)
            .map(|bytes| state.payload = bytes)
            .map_err(BuildError::Failed),
        Fault::MissingSecret => {
            fs::remove_file(state.dirs.data.join(SECRET)).map_err(BuildError::from)
        }
        Fault::ReadOnlyDataDir => make_read_only(&state.dirs),
        Fault::SigkillDuringWrite => build_sigkill(&mut state),
    };
    match result {
        Ok(()) => Ok(state),
        Err(error) => {
            state.finish();
            Err(error)
        }
    }
}

fn verify_disk_full(state: &State) -> Verdict {
    let mut argv = state.wrapper.clone();
    argv.extend(
        ["sh", "-c", DISK_FULL_PROBE, "sh"]
            .iter()
            .map(|part| part.to_string()),
    );
    argv.push(state.dirs.xdg.to_string_lossy().into_owned());
    let env = vec![("LC_ALL".to_string(), "C".to_string())];
    let result = invoke(&Spec {
        argv: &argv,
        cwd: &state.dirs.workspace,
        env: &env,
        stdin: b"",
        timeout: RUN_TIMEOUT,
    });
    if let Some(error) = &result.spawn_error {
        return Verdict::Undecided(format!("infra: {error}"));
    }
    let stderr = result.stderr_text();
    if result.exit_code != Some(0) && stderr.contains("No space left on device") {
        return Verdict::Present(
            "a write to the data dir fails with ENOSPC (No space left on device)".to_string(),
        );
    }
    if result.exit_code == Some(0) {
        return Verdict::Absent("a write to the data dir succeeded".to_string());
    }
    Verdict::Undecided(format!(
        "infra: the probe failed without ENOSPC: {}",
        stderr.lines().next().unwrap_or("").trim()
    ))
}

fn verify_read_only(state: &State) -> Verdict {
    if is_superuser() {
        return Verdict::Undecided(
            "infra: running as uid 0, where mode bits do not bind".to_string(),
        );
    }
    let probe = state.dirs.data.join("probe");
    match File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            Verdict::Absent("a file was created in the data dir".to_string())
        }
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            match OpenOptions::new()
                .append(true)
                .open(state.dirs.data.join(INDEX))
            {
                Err(inner) if inner.kind() == io::ErrorKind::PermissionDenied => Verdict::Present(
                    "creating and appending in the data dir are both denied".to_string(),
                ),
                _ => Verdict::Absent("the index file is still writable".to_string()),
            }
        }
        Err(error) => Verdict::Undecided(format!("infra: {error}")),
    }
}

fn verify_sigkill(state: &State) -> Verdict {
    let Some((pid, signal)) = state.killed else {
        return Verdict::Absent("no process was killed".to_string());
    };
    if signal != Some(9) {
        return Verdict::Absent(format!(
            "the writer ended with signal {signal:?}, not SIGKILL"
        ));
    }
    if process_alive(pid) {
        return Verdict::Absent(format!("pid {pid} is still alive"));
    }
    let path = state
        .dirs
        .segments()
        .join(format!("{KILLED_SEGMENT}-{pid}.jsonl"));
    match fs::read(&path) {
        Ok(bytes) if !bytes.is_empty() && bytes.last() != Some(&b'\n') => {
            Verdict::Present(format!(
                "segment of SIGKILLed pid {pid} ends in a torn record ({} bytes, no newline)",
                bytes.len()
            ))
        }
        Ok(_) => Verdict::Absent("the killed writer's segment has no torn tail".to_string()),
        Err(error) => Verdict::Absent(format!(
            "the killed writer's segment is unreadable: {error}"
        )),
    }
}

fn verify_held_lock(state: &State) -> Verdict {
    let path = state.dirs.data.join(LOCK);
    if !path.exists() {
        return Verdict::Absent("no lock file".to_string());
    }
    let exclusive_create_blocked = matches!(
        OpenOptions::new().write(true).create_new(true).open(&path),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists
    );
    let flock_blocked = match File::open(&path) {
        Ok(other) => matches!(other.try_lock(), Err(TryLockError::WouldBlock)),
        Err(_) => false,
    };
    if exclusive_create_blocked && flock_blocked {
        Verdict::Present(
            "the lock file exists, exclusive create fails and flock would block".to_string(),
        )
    } else {
        Verdict::Absent(format!(
            "lock file present but exclusive_create_blocked={exclusive_create_blocked} flock_blocked={flock_blocked}"
        ))
    }
}

pub fn verify(state: &State) -> Verdict {
    match state.fault {
        Fault::DiskFull => verify_disk_full(state),
        Fault::CorruptIndex => match fs::read(state.dirs.data.join(INDEX)) {
            Ok(bytes) if !bytes.is_empty() && serde_json::from_slice::<Value>(&bytes).is_err() => {
                Verdict::Present(format!(
                    "index.json holds {} bytes that do not parse",
                    bytes.len()
                ))
            }
            Ok(_) => Verdict::Absent("index.json parses".to_string()),
            Err(error) => Verdict::Absent(format!("index.json is unreadable: {error}")),
        },
        Fault::HeldLock => verify_held_lock(state),
        Fault::MalformedJson => match serde_json::from_slice::<Value>(&state.payload) {
            Err(error) if !state.payload.is_empty() => Verdict::Present(format!(
                "payload of {} bytes does not parse: {error}",
                state.payload.len()
            )),
            _ => Verdict::Absent("payload parses".to_string()),
        },
        Fault::PromptOneMiB => match serde_json::from_slice::<Value>(&state.payload) {
            Ok(value) => match value.get("prompt").and_then(|prompt| prompt.as_str()) {
                Some(prompt) if prompt.len() == PROMPT_BYTES => Verdict::Present(format!(
                    "prompt is {PROMPT_BYTES} bytes, payload {} bytes",
                    state.payload.len()
                )),
                Some(prompt) => Verdict::Absent(format!("prompt is {} bytes", prompt.len())),
                None => Verdict::Absent("no prompt field".to_string()),
            },
            Err(error) => Verdict::Absent(format!("payload does not parse: {error}")),
        },
        Fault::MissingSecret => {
            let secret = state.dirs.data.join(SECRET);
            if !secret.exists()
                && state.dirs.segments().is_dir()
                && state.dirs.data.join(INDEX).is_file()
            {
                Verdict::Present(
                    "data dir, segments and index exist but the workspace secret does not"
                        .to_string(),
                )
            } else {
                Verdict::Absent("the workspace secret exists".to_string())
            }
        }
        Fault::ReadOnlyDataDir => verify_read_only(state),
        Fault::SigkillDuringWrite => verify_sigkill(state),
    }
}

#[derive(Debug, PartialEq)]
pub enum Judgement {
    Pass { elapsed_ms: f64, left_trace: bool },
    Fail(String),
    CannotDecide(String),
}

pub fn run_fault(state: State, hook_argv: &[String], harness: &str, budget_ms: f64) -> Judgement {
    let event = "prompt";
    let env = state.dirs.env(harness, event);
    let before = listing(&state.dirs.data);
    if state.kill_first {
        let mut argv = state.wrapper.clone();
        argv.extend_from_slice(hook_argv);
        let _ = invoke(&Spec {
            argv: &argv,
            cwd: &state.dirs.workspace,
            env: &env,
            stdin: &state.payload,
            timeout: KILL_AFTER,
        });
    }
    let mut argv = state.wrapper.clone();
    argv.extend_from_slice(hook_argv);
    let result = invoke(&Spec {
        argv: &argv,
        cwd: &state.dirs.workspace,
        env: &env,
        stdin: &state.payload,
        timeout: RUN_TIMEOUT,
    });
    let after = listing(&state.dirs.data);
    restore_permissions(&state.dirs.root);
    let judged = result.elapsed_ms();
    let judgement = match is_allow_outcome(&result) {
        Err(reason) => Judgement::Fail(format!(
            "{reason}; stderr: {}",
            result.stderr_text().lines().next().unwrap_or("").trim()
        )),
        Ok(()) if judged > budget_ms => Judgement::Fail(format!(
            "took {judged:.1} ms, over the {budget_ms} ms budget"
        )),
        Ok(()) => Judgement::Pass {
            elapsed_ms: judged,
            left_trace: before != after,
        },
    };
    state.finish();
    judgement
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hook::test_support::scratch;

    const TEST_BUDGET_MS: f64 = 60_000.0;

    const BASE: &[u8] = br#"{"session_id":"s","transcript_path":"/t","cwd":"/w","hook_event_name":"UserPromptSubmit","permission_mode":"default","prompt":"hello"}"#;

    fn sh_argv(script: &str) -> Vec<String> {
        vec!["sh".to_string(), "-c".to_string(), script.to_string()]
    }

    #[test]
    fn there_are_eight_distinct_faults_with_the_s02_names() {
        let names: Vec<&str> = ALL.iter().map(|fault| fault.name()).collect();
        assert_eq!(names.len(), 8);
        let mut unique = names.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), 8);
        for expected in [
            "disk-full",
            "corrupt-index",
            "held-lock",
            "malformed-json",
            "prompt-1mib",
            "missing-secret",
            "read-only-data-dir",
            "sigkill-during-write",
        ] {
            assert!(names.contains(&expected), "{expected}");
        }
    }

    #[test]
    fn the_padded_prompt_is_exactly_one_mebibyte_and_still_json() {
        let payload = padded_prompt_payload(BASE).unwrap();
        let value: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(value["prompt"].as_str().unwrap().len(), PROMPT_BYTES);
        assert_eq!(value["session_id"], "s");
        assert!(payload.len() > PROMPT_BYTES);
    }

    #[test]
    fn a_truncated_payload_never_parses() {
        let cut = truncated_payload(BASE);
        assert!(cut.len() < BASE.len());
        assert!(serde_json::from_slice::<Value>(&cut).is_err());
        assert!(serde_json::from_slice::<Value>(&truncated_payload(b"{}")).is_err());
    }

    #[test]
    fn every_fault_builds_and_its_state_verifies_present() {
        for fault in ALL {
            let root = scratch(&format!("fault-{}", fault.name()));
            match build(fault, &root, BASE) {
                Ok(state) => {
                    let verdict = verify(&state);
                    assert!(
                        matches!(verdict, Verdict::Present(_)),
                        "{}: {verdict:?}",
                        fault.name()
                    );
                    state.finish();
                }
                Err(BuildError::Unavailable(reason)) => {
                    assert!(
                        matches!(
                            fault,
                            Fault::DiskFull | Fault::ReadOnlyDataDir | Fault::SigkillDuringWrite
                        ),
                        "{}: {reason}",
                        fault.name()
                    );
                    remove_tree(&root);
                }
                Err(BuildError::Failed(reason)) => panic!("{}: {reason}", fault.name()),
            }
            assert!(!root.exists(), "{} left its scratch behind", fault.name());
        }
    }

    #[test]
    fn a_healthy_state_shows_none_of_the_eight_faults() {
        for fault in ALL {
            let root = scratch(&format!("healthy-{}", fault.name()));
            let dirs = Dirs::new(&root);
            write_baseline(&dirs).unwrap();
            let state = State::healthy(fault, dirs, BASE);
            let verdict = verify(&state);
            assert!(
                matches!(verdict, Verdict::Absent(_) | Verdict::Undecided(_)),
                "{}: {verdict:?}",
                fault.name()
            );
            state.finish();
        }
    }

    #[test]
    fn a_hook_that_ignores_everything_and_exits_zero_survives_every_buildable_fault() {
        let argv = sh_argv("cat > /dev/null; exit 0");
        for fault in ALL {
            let root = scratch(&format!("run-open-{}", fault.name()));
            let Ok(state) = build(fault, &root, BASE) else {
                remove_tree(&root);
                continue;
            };
            let judgement = run_fault(state, &argv, "claude-code", TEST_BUDGET_MS);
            assert!(
                matches!(judgement, Judgement::Pass { .. }),
                "{}: {judgement:?}",
                fault.name()
            );
        }
    }

    #[test]
    fn a_hook_that_exits_nonzero_on_any_input_fails_every_buildable_fault() {
        let argv = sh_argv("cat > /dev/null; exit 1");
        for fault in ALL {
            let root = scratch(&format!("run-closed-{}", fault.name()));
            let Ok(state) = build(fault, &root, BASE) else {
                remove_tree(&root);
                continue;
            };
            let judgement = run_fault(state, &argv, "claude-code", TEST_BUDGET_MS);
            assert!(
                matches!(judgement, Judgement::Fail(_)),
                "{}: {judgement:?}",
                fault.name()
            );
        }
    }

    #[test]
    fn a_hook_that_dies_when_it_cannot_write_fails_the_disk_full_and_read_only_faults() {
        let argv = sh_argv(
            "cat > /dev/null; echo x >> \"$NAPL_BENCH_DATA_DIR/segments/new.jsonl\" || exit 1",
        );
        for fault in [Fault::DiskFull, Fault::ReadOnlyDataDir] {
            let root = scratch(&format!("run-writer-{}", fault.name()));
            let Ok(state) = build(fault, &root, BASE) else {
                remove_tree(&root);
                continue;
            };
            let judgement = run_fault(state, &argv, "claude-code", TEST_BUDGET_MS);
            assert!(
                matches!(judgement, Judgement::Fail(_)),
                "{}: {judgement:?}",
                fault.name()
            );
        }
    }

    #[test]
    fn a_hook_that_blocks_in_a_fault_is_not_fail_open() {
        let argv = sh_argv("cat > /dev/null; echo '{\"decision\":\"block\",\"reason\":\"x\"}'");
        let root = scratch("run-block");
        let state = build(Fault::CorruptIndex, &root, BASE).unwrap();
        assert!(matches!(
            run_fault(state, &argv, "codex", TEST_BUDGET_MS),
            Judgement::Fail(_)
        ));
    }

    #[test]
    fn a_slow_hook_is_over_the_two_fifty_millisecond_budget() {
        let argv = sh_argv("cat > /dev/null; sleep 0.4");
        let root = scratch("run-slow");
        let state = build(Fault::MissingSecret, &root, BASE).unwrap();
        match run_fault(state, &argv, "codex", 250.0) {
            Judgement::Fail(reason) => assert!(reason.contains("budget"), "{reason}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_hook_that_leaves_a_file_in_the_data_dir_is_seen_to_have_left_a_trace() {
        let argv = sh_argv("cat > /dev/null; echo gap > \"$NAPL_BENCH_DATA_DIR/gap.marker\"");
        let root = scratch("run-trace");
        let state = build(Fault::CorruptIndex, &root, BASE).unwrap();
        assert!(matches!(
            run_fault(state, &argv, "codex", TEST_BUDGET_MS),
            Judgement::Pass {
                left_trace: true,
                ..
            }
        ));
        let quiet = sh_argv("cat > /dev/null");
        let root = scratch("run-quiet");
        let state = build(Fault::CorruptIndex, &root, BASE).unwrap();
        assert!(matches!(
            run_fault(state, &quiet, "codex", TEST_BUDGET_MS),
            Judgement::Pass {
                left_trace: false,
                ..
            }
        ));
    }
}
