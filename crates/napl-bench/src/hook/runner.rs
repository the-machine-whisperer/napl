use crate::hook::platform::{exit_signal, kill_process};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

const PIPE_GRACE: Duration = Duration::from_millis(500);

pub struct Spec<'a> {
    pub argv: &'a [String],
    pub cwd: &'a Path,
    pub env: &'a [(String, String)],
    pub stdin: &'a [u8],
    pub timeout: Duration,
}

#[derive(Debug, Default)]
pub struct Invocation {
    pub elapsed: Duration,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    pub spawn_error: Option<String>,
}

impl Invocation {
    pub fn elapsed_ms(&self) -> f64 {
        self.elapsed.as_secs_f64() * 1000.0
    }

    pub fn succeeded(&self) -> bool {
        self.exit_code == Some(0) && !self.timed_out && self.spawn_error.is_none()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

fn drain<R: Read + Send + 'static>(mut pipe: R) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = pipe.read_to_end(&mut buffer);
        let _ = tx.send(buffer);
    });
    rx
}

pub fn invoke(spec: &Spec) -> Invocation {
    let Some((program, rest)) = spec.argv.split_first() else {
        return Invocation {
            spawn_error: Some("empty command".to_string()),
            ..Invocation::default()
        };
    };
    let start = Instant::now();
    let spawned = Command::new(program)
        .args(rest)
        .current_dir(spec.cwd)
        .envs(spec.env.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            return Invocation {
                elapsed: start.elapsed(),
                spawn_error: Some(format!("{program}: {error}")),
                ..Invocation::default()
            }
        }
    };
    let pid = child.id();
    let timed_out = Arc::new(AtomicBool::new(false));
    let (cancel, cancelled) = mpsc::channel::<()>();
    let watchdog_flag = Arc::clone(&timed_out);
    let timeout = spec.timeout;
    let watchdog = thread::spawn(move || {
        if cancelled.recv_timeout(timeout) == Err(mpsc::RecvTimeoutError::Timeout) {
            watchdog_flag.store(true, Ordering::SeqCst);
            kill_process(pid);
        }
    });
    let stdout = child.stdout.take().map(drain);
    let stderr = child.stderr.take().map(drain);
    if let Some(mut stdin) = child.stdin.take() {
        let payload = spec.stdin.to_vec();
        thread::spawn(move || {
            let _ = stdin.write_all(&payload);
        });
    }
    let status = child.wait();
    let elapsed = start.elapsed();
    drop(cancel);
    let _ = watchdog.join();
    let collect = |rx: Option<mpsc::Receiver<Vec<u8>>>| {
        rx.and_then(|rx| rx.recv_timeout(PIPE_GRACE).ok())
            .unwrap_or_default()
    };
    let (exit_code, signal, spawn_error) = match status {
        Ok(status) => (status.code(), exit_signal(&status), None),
        Err(error) => (None, None, Some(format!("wait failed: {error}"))),
    };
    Invocation {
        elapsed,
        exit_code,
        signal,
        stdout: collect(stdout),
        stderr: collect(stderr),
        timed_out: timed_out.load(Ordering::SeqCst),
        spawn_error,
    }
}

pub fn is_allow_outcome(invocation: &Invocation) -> Result<(), String> {
    if let Some(error) = &invocation.spawn_error {
        return Err(format!("could not run: {error}"));
    }
    if invocation.timed_out {
        return Err("timed out".to_string());
    }
    match invocation.exit_code {
        Some(0) => {}
        Some(code) => return Err(format!("exit code {code}")),
        None => {
            return Err(match invocation.signal {
                Some(signal) => format!("killed by signal {signal}"),
                None => "no exit status".to_string(),
            })
        }
    }
    let text = String::from_utf8_lossy(&invocation.stdout);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(value) => blocking_marker(&value)
            .map_or(Ok(()), |marker| Err(format!("outcome blocks: {marker}"))),
        Err(_) => Ok(()),
    }
}

fn blocking_marker(value: &serde_json::Value) -> Option<String> {
    let object = value.as_object()?;
    let text = |key: &str| object.get(key).and_then(|v| v.as_str());
    if text("decision") == Some("block") {
        return Some("decision=block".to_string());
    }
    if object.get("continue").and_then(|v| v.as_bool()) == Some(false) {
        return Some("continue=false".to_string());
    }
    for key in ["permission", "permissionDecision"] {
        if let Some(found @ ("deny" | "ask")) = text(key) {
            return Some(format!("{key}={found}"));
        }
    }
    let nested = object.get("hookSpecificOutput")?;
    blocking_marker(nested)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sh(script: &str, stdin: &[u8], timeout_ms: u64) -> Invocation {
        let argv = vec!["sh".to_string(), "-c".to_string(), script.to_string()];
        invoke(&Spec {
            argv: &argv,
            cwd: Path::new("."),
            env: &[],
            stdin,
            timeout: Duration::from_millis(timeout_ms),
        })
    }

    #[test]
    fn a_hook_that_echoes_stdin_returns_it_and_exit_zero() {
        let result = sh("cat", b"hello", 5000);
        assert!(result.succeeded());
        assert_eq!(result.stdout, b"hello");
        assert!(result.elapsed_ms() > 0.0);
    }

    #[test]
    fn a_one_mebibyte_payload_does_not_deadlock_a_hook_that_ignores_stdin() {
        let payload = vec![b'x'; 1 << 20];
        let result = sh("exit 0", &payload, 5000);
        assert!(result.succeeded());
    }

    #[test]
    fn a_one_mebibyte_payload_round_trips_through_cat() {
        let payload = vec![b'y'; 1 << 20];
        let result = sh("cat", &payload, 10_000);
        assert!(result.succeeded());
        assert_eq!(result.stdout.len(), payload.len());
    }

    #[test]
    fn a_nonzero_exit_is_reported_with_its_code() {
        let result = sh("exit 7", b"", 5000);
        assert_eq!(result.exit_code, Some(7));
        assert_eq!(is_allow_outcome(&result).unwrap_err(), "exit code 7");
    }

    #[test]
    fn a_hung_hook_is_killed_at_the_timeout() {
        let result = sh("sleep 30", b"", 150);
        assert!(result.timed_out);
        assert!(result.elapsed < Duration::from_secs(10));
        assert_eq!(is_allow_outcome(&result).unwrap_err(), "timed out");
    }

    #[test]
    fn a_missing_program_is_a_spawn_error_not_a_panic() {
        let argv = vec!["/no/such/hook".to_string()];
        let result = invoke(&Spec {
            argv: &argv,
            cwd: Path::new("."),
            env: &[],
            stdin: b"",
            timeout: Duration::from_secs(1),
        });
        assert!(result.spawn_error.is_some());
        assert!(!result.succeeded());
    }

    #[test]
    fn the_environment_reaches_the_hook() {
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf %s \"$RIG_PROBE\"".to_string(),
        ];
        let env = vec![("RIG_PROBE".to_string(), "visible".to_string())];
        let result = invoke(&Spec {
            argv: &argv,
            cwd: Path::new("."),
            env: &env,
            stdin: b"",
            timeout: Duration::from_secs(5),
        });
        assert_eq!(result.stdout, b"visible");
    }

    #[test]
    fn empty_output_and_plain_text_are_allow() {
        assert!(is_allow_outcome(&sh("true", b"", 5000)).is_ok());
        assert!(is_allow_outcome(&sh("echo 'a reminder'", b"", 5000)).is_ok());
    }

    #[test]
    fn each_blocking_form_is_recognised() {
        for body in [
            json!({"decision": "block", "reason": "r"}),
            json!({"continue": false}),
            json!({"permission": "deny"}),
            json!({"permissionDecision": "ask"}),
            json!({"hookSpecificOutput": {"permissionDecision": "deny"}}),
        ] {
            assert!(blocking_marker(&body).is_some(), "{body}");
        }
    }

    #[test]
    fn allow_shaped_json_is_not_a_block() {
        for body in [
            json!({}),
            json!({"permission": "allow"}),
            json!({"continue": true, "additional_context": "x"}),
            json!({"decision": "allow"}),
            json!({"hookSpecificOutput": {"additionalContext": "x"}}),
        ] {
            assert!(blocking_marker(&body).is_none(), "{body}");
        }
    }

    #[test]
    fn a_json_block_on_stdout_fails_the_allow_check() {
        let result = sh(
            "echo '{\"decision\":\"block\",\"reason\":\"no\"}'",
            b"",
            5000,
        );
        assert_eq!(
            is_allow_outcome(&result).unwrap_err(),
            "outcome blocks: decision=block"
        );
    }

    #[test]
    fn a_signal_death_is_not_allow() {
        let result = sh("kill -KILL $$", b"", 5000);
        assert_eq!(result.signal, Some(9));
        assert_eq!(is_allow_outcome(&result).unwrap_err(), "killed by signal 9");
    }
}
