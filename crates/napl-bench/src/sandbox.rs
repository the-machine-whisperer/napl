use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub struct Sandbox {
    pub root: PathBuf,
    pub home: PathBuf,
}

pub struct Ran {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Ran {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.stdout).unwrap_or(Value::Null)
    }

    pub fn failure(&self, what: &str) -> String {
        let out: String = String::from_utf8_lossy(&self.stdout)
            .chars()
            .take(200)
            .collect();
        let err: String = self.stderr.chars().take(200).collect();
        format!("{what}: exit {:?} stdout `{out}` stderr `{err}`", self.code)
    }
}

pub fn scratch(label: &str) -> Result<PathBuf, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let dir =
        std::env::temp_dir().join(format!("napl-bench-{label}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir)
        .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    fs::canonicalize(&dir).map_err(|error| error.to_string())
}

impl Sandbox {
    pub fn new(root: &Path, home: &Path) -> Result<Sandbox, String> {
        for dir in [home.join("data"), home.join("config"), home.join("tmp")] {
            fs::create_dir_all(&dir)
                .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
        }
        Ok(Sandbox {
            root: root.to_path_buf(),
            home: home.to_path_buf(),
        })
    }

    pub fn command(&self, program: &Path, args: &[&str], cwd: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("XDG_DATA_HOME", self.home.join("data"))
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("TMPDIR", self.home.join("tmp"));
        command
    }

    pub fn run(
        &self,
        program: &Path,
        args: &[&str],
        cwd: &Path,
        input: &[u8],
    ) -> Result<Ran, String> {
        execute(
            self.command(program, args, cwd),
            input,
            Duration::from_secs(600),
        )
    }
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

fn execute(mut command: Command, input: &[u8], timeout: Duration) -> Result<Ran, String> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot start {:?}: {error}", command.get_program()))?;
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input);
    }
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < timeout => thread::sleep(Duration::from_millis(2)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{:?} ran past {}s",
                    command.get_program(),
                    timeout.as_secs()
                ));
            }
            Err(error) => return Err(format!("cannot poll the child: {error}")),
        }
    };
    Ok(Ran {
        code: status.code(),
        stdout: out.join().unwrap_or_default(),
        stderr: String::from_utf8_lossy(&err.join().unwrap_or_default()).into_owned(),
    })
}

pub fn binary(flag: Option<PathBuf>) -> Result<PathBuf, String> {
    let bin = flag
        .or_else(|| std::env::var_os("NAPL_BIN").map(PathBuf::from))
        .ok_or_else(|| "sut-absent: neither --napl-bin nor NAPL_BIN was given".to_string())?;
    if !bin.is_file() {
        return Err(format!("sut-absent: {} is not a file", bin.display()));
    }
    fs::canonicalize(&bin).map_err(|error| format!("sut-absent: {error}"))
}

pub fn answers_like_napl(sandbox: &Sandbox, bin: &Path) -> Result<(), String> {
    let ran = sandbox
        .run(bin, &["--help"], &sandbox.root, b"")
        .map_err(|error| format!("sut-absent: {error}"))?;
    if ran.code == Some(0) && ran.json().get("contractVersion").is_some() {
        Ok(())
    } else {
        Err(format!(
            "sut-absent: {} did not answer --help like napl",
            bin.display()
        ))
    }
}
