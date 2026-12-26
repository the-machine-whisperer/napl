mod approval;
mod bundle;
mod check;
mod common;
mod context;
mod drafts;
mod existing;
mod note;
mod prompts;
mod propose;
mod protocol;
mod resources;
mod silence;
mod state;
mod tools;
mod unclaimed;

use std::io::{BufRead as _, Write as _};
use std::path::Path;

use crate::canon::canonical_bytes;
use crate::cli::CommandSpec;
use crate::cli::{flag, CliResult, FlagSpec, WORKSPACE_FLAG};
use crate::error::{error, OutcomeCode, Result};
use crate::event_store::{clock, links};
use crate::workspace::find_workspace_root;

pub use protocol::{handle_bytes, handle_line, Session, PROTOCOL_VERSIONS};
pub use tools::tool_definitions;

const MCP_FLAGS: &[FlagSpec] = &[WORKSPACE_FLAG];

pub fn commands() -> &'static [CommandSpec] {
    &[CommandSpec {
        name: "mcp",
        example: "napl mcp",
        summary: "serve the napl tools, resources and reconcile prompt over MCP on stdio",
        usage: "napl mcp [--workspace <path>]",
        flags: MCP_FLAGS,
        passthrough: false,
        run: run_mcp,
    }]
}

fn run_mcp(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = match flag(args, "--workspace")? {
        Some(explicit) => Some(cwd.join(explicit)),
        None => find_workspace_root(cwd),
    };
    let started = clock::now_millis();
    let mut session = Session::new(workspace.clone());
    let mut input = std::io::stdin().lock();
    let mut stdout = std::io::stdout();
    let mut line: Vec<u8> = Vec::new();
    let mut counted = false;
    loop {
        line.clear();
        let read = input
            .read_until(b'\n', &mut line)
            .map_err(|err| error(OutcomeCode::IoError, format!("stdin is unreadable: {err}")))?;
        if read == 0 {
            break;
        }
        let reply = handle_bytes(&mut session, &line);
        if let (false, Some(workspace), Some(revision)) = (counted, &workspace, &session.protocol) {
            counted = true;
            if let Err(err) = links::record_mcp_session(workspace, revision) {
                let _ = writeln!(
                    std::io::stderr(),
                    "napl mcp: the session is not counted: {err}"
                );
            }
        }
        if let Some(reply) = reply {
            stdout
                .write_all(&canonical_bytes(&reply))
                .and_then(|()| stdout.flush())
                .map_err(|err| {
                    error(OutcomeCode::IoError, format!("stdout is unwritable: {err}"))
                })?;
        }
    }
    if let (Some(workspace), calls @ 1..) = (&workspace, session.tool_calls) {
        if let Err(err) = silence::note_silence(workspace, started, calls) {
            let _ = writeln!(
                std::io::stderr(),
                "napl mcp: the capture gap is not writable: {err}"
            );
        }
    }
    Ok(CliResult {
        stdout: Vec::new(),
        exit_code: 0,
    })
}
