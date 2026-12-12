#[cfg(feature = "agent")]
use std::io::Write as _;
#[cfg(feature = "agent")]
use std::os::unix::process::CommandExt as _;
#[cfg(feature = "agent")]
use std::path::{Path, PathBuf};
#[cfg(feature = "agent")]
use std::process::Command;

#[cfg(feature = "agent")]
use serde_json::{json, Value};

#[cfg(feature = "agent")]
use crate::canon::canonical_bytes;
#[cfg(feature = "agent")]
use crate::cli::CliResult;
use crate::cli::CommandSpec;
#[cfg(feature = "agent")]
use crate::error::Result;

#[cfg(feature = "agent")]
pub const PROXY_BINARY: &str = "napl-usage-proxy";

/// The `agent` verb's grammar is the usage proxy's, not this binary's: every
/// argument after `agent` is forwarded verbatim, so the flag table is open and
/// strict parsing does not apply. Help is still answered here, ahead of the
/// forward, because help is the dispatch loop's to own.
#[cfg(feature = "agent")]
pub fn commands() -> &'static [CommandSpec] {
    &[CommandSpec {
        name: "agent",
            example: "napl agent -- --help",
        summary: "forward a session to the usage proxy, which records what it costs",
        usage: "napl agent [arguments forwarded verbatim to napl-usage-proxy agent]",
        flags: &[],
        passthrough: true,
        run: run_agent,
    }]
}

/// Without the `agent` cargo feature the verb is not registered at all: the
/// default binary lists no `agent` command and holds none of the forwarding
/// code below, so no process is ever replaced or spawned from it.
#[cfg(not(feature = "agent"))]
pub fn commands() -> &'static [CommandSpec] {
    &[]
}

#[cfg(feature = "agent")]
pub(crate) fn run_agent(_cwd: &Path, args: &[String]) -> Result<CliResult> {
    let forwarded: Vec<String> = std::iter::once(String::from("agent"))
        .chain(args.iter().skip(1).cloned())
        .collect();
    let sibling = sibling_proxy();
    if let Some(path) = sibling.as_ref() {
        if path.is_file() {
            let _ = Command::new(path).args(&forwarded).exec();
        }
    }
    let _ = Command::new(PROXY_BINARY).args(&forwarded).exec();
    Ok(unresolved(sibling.as_deref()))
}

#[cfg(feature = "agent")]
fn sibling_proxy() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join(PROXY_BINARY))
}

#[cfg(feature = "agent")]
fn unresolved(sibling: Option<&Path>) -> CliResult {
    let sibling_path = match sibling {
        Some(path) => Value::String(path.display().to_string()),
        None => Value::Null,
    };
    let detail = match sibling {
        Some(path) => format!(
            "napl agent found no {PROXY_BINARY} beside the running executable at {} and no {PROXY_BINARY} on PATH",
            path.display()
        ),
        None => format!(
            "napl agent could not locate the running executable and found no {PROXY_BINARY} on PATH"
        ),
    };
    let payload = json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "detail": detail,
        "error": "proxy-unresolved",
        "pathLookup": PROXY_BINARY,
        "siblingPath": sibling_path,
    });
    let mut stderr = std::io::stderr();
    let _ = stderr.write_all(&canonical_bytes(&payload));
    let _ = stderr.flush();
    CliResult {
        stdout: Vec::new(),
        exit_code: 2,
    }
}
