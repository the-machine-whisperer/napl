use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub struct Outcome {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub elapsed: Duration,
    pub wchar: Option<u64>,
    pub cpu_ms: Option<f64>,
    pub timed_out: bool,
}

impl Outcome {
    pub fn ok(&self) -> bool {
        self.code == Some(0) && !self.timed_out
    }

    pub fn json(&self) -> Option<Value> {
        serde_json::from_slice(&self.stdout).ok()
    }

    pub fn failure(&self, what: &str) -> String {
        let tail: String = self.stderr.chars().take(300).collect();
        let head: String = String::from_utf8_lossy(&self.stdout)
            .chars()
            .take(300)
            .collect();
        format!(
            "{what}: exit {:?}{} stdout `{head}` stderr `{tail}`",
            self.code,
            if self.timed_out { " (timed out)" } else { "" }
        )
    }
}

pub struct Napl {
    bin: PathBuf,
    dir: PathBuf,
    timeout: Duration,
}

pub const CLOCK_TICK_MS: f64 = 10.0;

pub fn parse_wchar(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix("wchar:"))
        .and_then(|value| value.trim().parse().ok())
}

pub fn parse_stat(text: &str) -> Option<(char, u64)> {
    let after = &text[text.rfind(')')? + 1..];
    let fields: Vec<&str> = after.split_whitespace().collect();
    let state = fields.first()?.chars().next()?;
    let ticks = [11, 12, 13, 14]
        .iter()
        .map(|index| {
            fields
                .get(*index)
                .and_then(|field| field.parse::<u64>().ok())
        })
        .sum::<Option<u64>>()?;
    Some((state, ticks))
}

#[derive(Clone, Copy, Default)]
struct Sample {
    zombie: bool,
    wchar: Option<u64>,
    ticks: Option<u64>,
}

fn sample(pid: u32) -> Option<Sample> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (state, ticks) = parse_stat(&stat)?;
    let wchar = std::fs::read_to_string(format!("/proc/{pid}/io"))
        .ok()
        .and_then(|text| parse_wchar(&text));
    Some(Sample {
        zombie: state == 'Z',
        wchar,
        ticks: Some(ticks),
    })
}

fn drain<R: Read + Send + 'static>(stream: Option<R>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut stream) = stream {
            let _ = stream.read_to_end(&mut bytes);
        }
        bytes
    })
}

pub fn execute(
    program: &Path,
    args: &[&str],
    dir: &Path,
    timeout: Duration,
) -> Result<Outcome, String> {
    let started = Instant::now();
    let mut child = Command::new(program)
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot start {}: {error}", program.display()))?;
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let pid = child.id();
    let mut last = Sample::default();
    let mut timed_out = false;
    loop {
        match sample(pid) {
            Some(found) => {
                last = Sample {
                    zombie: found.zombie,
                    wchar: found.wchar.or(last.wchar),
                    ticks: found.ticks.or(last.ticks),
                };
                if found.zombie {
                    break;
                }
            }
            None => match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {}
                Err(error) => return Err(format!("cannot poll the child: {error}")),
            },
        }
        if !timed_out && started.elapsed() > timeout {
            timed_out = true;
            let _ = child.kill();
        }
        thread::sleep(Duration::from_micros(200));
    }
    let elapsed = started.elapsed();
    let status = child
        .wait()
        .map_err(|error| format!("cannot reap the child: {error}"))?;
    let stdout = out.join().unwrap_or_default();
    let stderr = String::from_utf8_lossy(&err.join().unwrap_or_default()).into_owned();
    Ok(Outcome {
        code: status.code(),
        stdout,
        stderr,
        elapsed,
        wchar: last.wchar,
        cpu_ms: last.ticks.map(|ticks| ticks as f64 * CLOCK_TICK_MS),
        timed_out,
    })
}

impl Napl {
    pub fn new(bin: &Path, dir: &Path, timeout: Duration) -> Napl {
        Napl {
            bin: bin.to_path_buf(),
            dir: dir.to_path_buf(),
            timeout,
        }
    }

    pub fn run(&self, args: &[&str]) -> Result<Outcome, String> {
        execute(&self.bin, args, &self.dir, self.timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn here() -> PathBuf {
        let dir = crate::store::fsx::rigs_root();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn wchar_is_read_from_a_proc_io_listing() {
        let text = "rchar: 10\nwchar: 4096\nsyscr: 1\nsyscw: 2\nread_bytes: 0\nwrite_bytes: 8192\n";
        assert_eq!(parse_wchar(text), Some(4096));
        assert_eq!(parse_wchar("rchar: 1\n"), None);
        assert_eq!(parse_wchar("wchar: nope\n"), None);
    }

    #[test]
    fn a_finished_command_reports_code_output_and_time() {
        let dir = here();
        let outcome = execute(
            Path::new("sh"),
            &["-c", "printf '{\"a\":1}'; printf oops >&2"],
            &dir,
            Duration::from_secs(20),
        )
        .unwrap();
        assert!(outcome.ok());
        assert_eq!(outcome.json(), Some(serde_json::json!({"a": 1})));
        assert_eq!(outcome.stderr, "oops");
        assert!(!outcome.timed_out);
    }

    #[test]
    fn a_failing_command_keeps_its_exit_code_and_a_bounded_failure_text() {
        let dir = here();
        let outcome = execute(
            Path::new("sh"),
            &["-c", "echo no >&2; exit 7"],
            &dir,
            Duration::from_secs(20),
        )
        .unwrap();
        assert!(!outcome.ok());
        assert_eq!(outcome.code, Some(7));
        assert!(outcome.failure("probe").contains("exit Some(7)"));
        assert!(outcome.failure("probe").contains("no"));
    }

    #[test]
    fn a_command_past_its_timeout_is_killed_and_flagged() {
        let dir = here();
        let outcome = execute(
            Path::new("sh"),
            &["-c", "sleep 30"],
            &dir,
            Duration::from_millis(100),
        )
        .unwrap();
        assert!(outcome.timed_out);
        assert!(!outcome.ok());
        assert!(outcome.elapsed < Duration::from_secs(10));
    }

    #[test]
    fn a_missing_program_is_an_error_not_a_panic() {
        let dir = here();
        assert!(execute(
            Path::new("/nonexistent/napl"),
            &[],
            &dir,
            Duration::from_secs(1)
        )
        .is_err());
    }

    #[test]
    fn a_writer_that_lingers_after_its_last_write_is_counted_exactly() {
        if !Path::new("/proc/self/io").exists() {
            return;
        }
        let line = "x".repeat(64);
        let script = format!(
            "i=0; while [ $i -lt 3000 ]; do printf '{line}\\n'; i=$((i+1)); done; sleep 0.3"
        );
        let outcome = execute(
            Path::new("sh"),
            &["-c", &script],
            &here(),
            Duration::from_secs(60),
        )
        .unwrap();
        assert!(outcome.ok());
        let written = outcome.wchar.unwrap();
        assert!((195_000..196_000).contains(&written), "{written}");
    }

    #[test]
    fn a_busy_command_reports_the_cpu_it_burned() {
        if !Path::new("/proc/self/stat").exists() {
            return;
        }
        let script = "i=0; while [ $i -lt 300000 ]; do i=$((i+1)); done";
        let outcome = execute(
            Path::new("sh"),
            &["-c", script],
            &here(),
            Duration::from_secs(60),
        )
        .unwrap();
        assert!(outcome.ok());
        assert!(outcome.cpu_ms.unwrap() >= 20.0, "{:?}", outcome.cpu_ms);
    }

    #[test]
    fn a_stat_line_yields_its_state_and_the_four_cpu_counters_even_with_parens_in_the_name() {
        let line = "4242 (my (odd) cmd) S 1 2 3 4 5 6 7 8 9 10 100 20 3 4 15 0 1 0 5 99 99";
        assert_eq!(parse_stat(line), Some(('S', 127)));
        assert_eq!(
            parse_stat("4242 (x) Z 1 2 3 4 5 6 7 8 9 10 0 0 0 0"),
            Some(('Z', 0))
        );
        assert_eq!(parse_stat("garbage"), None);
        assert_eq!(parse_stat("1 (x) S 1 2"), None);
    }
}
