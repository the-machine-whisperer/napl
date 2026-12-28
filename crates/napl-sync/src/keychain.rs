use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::objects::sha256_hex;
use crate::outcome::{Failure, Result, EXIT_IO};

const TOOL_TIMEOUT: Duration = Duration::from_secs(60);
const TOOL_POLL: Duration = Duration::from_millis(5);
const MACOS_NOT_FOUND: i32 = 44;
const MACOS_LINE_LIMIT: usize = 4095;
const ECHOED_SECRET: usize = 16;
const DETAIL_LIMIT: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Macos,
    SecretService,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Macos => "macos",
            Kind::SecretService => "secret-service",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Kind::Macos => "the macOS keychain",
            Kind::SecretService => "the Secret Service",
        }
    }
}

pub struct Keychain {
    pub kind: Kind,
    program: PathBuf,
    service: String,
    vars: BTreeMap<String, String>,
}

struct Ran {
    code: Option<i32>,
    out: String,
    err: String,
}

pub fn forced_file(vars: &BTreeMap<String, String>) -> bool {
    vars.get("NAPL_SYNC_CREDENTIALS")
        .is_some_and(|choice| choice == "file")
}

pub fn detect(
    vars: &BTreeMap<String, String>,
    security: Option<&Path>,
    config_dir: &Path,
) -> Option<Keychain> {
    let (kind, program) = match security {
        Some(program) => (Kind::Macos, program.to_path_buf()),
        None => (Kind::SecretService, secret_tool(vars)?),
    };
    let scope = sha256_hex(config_dir.to_string_lossy().as_bytes());
    Some(Keychain {
        kind,
        program,
        service: format!("napl-sync:{}", &scope[..16]),
        vars: vars.clone(),
    })
}

#[cfg(target_os = "linux")]
fn secret_tool(vars: &BTreeMap<String, String>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let program = std::env::split_paths(vars.get("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("secret-tool"))
        .find(|program| {
            std::fs::metadata(program)
                .is_ok_and(|found| found.is_file() && found.permissions().mode() & 0o111 != 0)
        })?;
    session_bus_answers(vars).then_some(program)
}

#[cfg(not(target_os = "linux"))]
fn secret_tool(_vars: &BTreeMap<String, String>) -> Option<PathBuf> {
    None
}

#[cfg(target_os = "linux")]
fn session_bus_answers(vars: &BTreeMap<String, String>) -> bool {
    use std::os::unix::net::UnixStream;
    let set = |name: &str| vars.get(name).filter(|value| !value.is_empty());
    match set("DBUS_SESSION_BUS_ADDRESS") {
        Some(addresses) => addresses.split(';').any(reaches),
        None => set("XDG_RUNTIME_DIR")
            .map(Path::new)
            .is_some_and(|dir| dir.is_absolute() && UnixStream::connect(dir.join("bus")).is_ok()),
    }
}

#[cfg(target_os = "linux")]
fn reaches(address: &str) -> bool {
    use std::os::linux::net::SocketAddrExt as _;
    use std::os::unix::net::{SocketAddr, UnixStream};
    let Some(keys) = address.strip_prefix("unix:") else {
        return false;
    };
    keys.split(',').any(|pair| match pair.split_once('=') {
        Some(("path", path)) => UnixStream::connect(path).is_ok(),
        Some(("abstract", name)) => SocketAddr::from_abstract_name(name)
            .and_then(|address| UnixStream::connect_addr(&address))
            .is_ok(),
        _ => false,
    })
}

fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn repeats_a_secret(text: &str) -> bool {
    text.split(|character: char| !character.is_ascii_hexdigit())
        .any(|run| run.len() >= ECHOED_SECRET)
}

impl Keychain {
    fn failed(&self, detail: impl std::fmt::Display) -> Failure {
        Failure::new(
            "keychain-error",
            EXIT_IO,
            format!(
                "{} failed: {detail}; to keep the login in a file instead, set NAPL_SYNC_CREDENTIALS=file",
                self.kind.title()
            ),
        )
        .with("keychain", json!(self.kind.name()))
    }

    fn exited(&self, ran: &Ran) -> Failure {
        let code = ran
            .code
            .map_or_else(|| "on a signal".to_string(), |code| format!("with {code}"));
        let said = ran.err.lines().next().unwrap_or_default();
        let said: String = if repeats_a_secret(&ran.err) {
            "its message is left out because it repeats what it was given".to_string()
        } else {
            said.chars().take(DETAIL_LIMIT).collect()
        };
        self.failed(format!("{} ended {code}: {said}", self.program.display()))
    }

    fn call(&self, args: &[&str], input: Option<&str>) -> Result<Ran> {
        let cannot = |error: std::io::Error| {
            self.failed(format!("cannot run {}: {error}", self.program.display()))
        };
        let mut child = Command::new(&self.program)
            .args(args)
            .envs(&self.vars)
            .env_remove("NAPL_SYNC_TOKEN")
            .stdin(match input {
                Some(_) => Stdio::piped(),
                None => Stdio::null(),
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(cannot)?;
        if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
            let _ = stdin.write_all(input.as_bytes());
        }
        let deadline = Instant::now() + TOOL_TIMEOUT;
        while child.try_wait().map_err(cannot)?.is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(self.failed(format!(
                    "{} did not answer in {} seconds",
                    self.program.display(),
                    TOOL_TIMEOUT.as_secs()
                )));
            }
            std::thread::sleep(TOOL_POLL);
        }
        let output = child.wait_with_output().map_err(cannot)?;
        Ok(Ran {
            code: output.status.code(),
            out: String::from_utf8_lossy(&output.stdout).into_owned(),
            err: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    pub fn read(&self, server: &str) -> Result<Option<String>> {
        let ran = match self.kind {
            Kind::Macos => self.call(
                &[
                    "find-generic-password",
                    "-a",
                    server,
                    "-s",
                    &self.service,
                    "-w",
                ],
                None,
            )?,
            Kind::SecretService => self.call(
                &["lookup", "service", &self.service, "server", server],
                None,
            )?,
        };
        match ran.code {
            Some(0) => Ok(Some(ran.out.trim().to_string())),
            _ => self.absent(server, &ran).map(|()| None),
        }
    }

    fn absent(&self, server: &str, ran: &Ran) -> Result<()> {
        match (self.kind, ran.code) {
            (Kind::Macos, Some(MACOS_NOT_FOUND)) => Ok(()),
            (Kind::SecretService, Some(1)) if ran.err.trim().is_empty() => {
                let listed = self.call(
                    &["search", "service", &self.service, "server", server],
                    None,
                )?;
                if listed.code != Some(0) {
                    return Err(self.exited(&listed));
                }
                if listed.out.trim().is_empty() {
                    return Ok(());
                }
                Err(self.failed("it holds the login and does not give it out, so it is locked"))
            }
            _ => Err(self.exited(ran)),
        }
    }

    pub fn probe(&self, server: &str) -> Result<()> {
        let trial = format!("{server}#probe");
        self.write(&trial, "00")?;
        let _ = self.delete(&trial);
        Ok(())
    }

    pub fn write(&self, server: &str, secret: &str) -> Result<()> {
        let ran = match self.kind {
            Kind::Macos => {
                let line = format!(
                    "add-generic-password -U -a {} -s {} -w {secret}\n",
                    quoted(server),
                    quoted(&self.service)
                );
                if line.len() > MACOS_LINE_LIMIT {
                    return Err(self.failed("the token is too long for /usr/bin/security"));
                }
                self.call(&["-i"], Some(&line))?
            }
            Kind::SecretService => self.call(
                &[
                    "store",
                    "--label",
                    &format!("napl-sync {server}"),
                    "service",
                    &self.service,
                    "server",
                    server,
                ],
                Some(secret),
            )?,
        };
        if ran.code != Some(0) {
            return Err(self.exited(&ran));
        }
        if self.read(server)?.as_deref() == Some(secret) {
            return Ok(());
        }
        Err(self.failed("it did not keep what it was given"))
    }

    pub fn delete(&self, server: &str) -> Result<()> {
        let ran = match self.kind {
            Kind::Macos => self.call(
                &["delete-generic-password", "-a", server, "-s", &self.service],
                None,
            )?,
            Kind::SecretService => {
                self.call(&["clear", "service", &self.service, "server", server], None)?
            }
        };
        match ran.code {
            Some(0) => Ok(()),
            _ => self.absent(server, &ran),
        }
    }
}
