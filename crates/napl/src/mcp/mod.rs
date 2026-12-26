mod drafts;
mod propose;
mod protocol;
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
        summary: "serve the napl_state and napl_propose tools over MCP on stdio",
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
    let mut session = Session::new(workspace);
    let started = clock::now_millis();
    let mut input = std::io::stdin().lock();
    let mut stdout = std::io::stdout();
    let mut line: Vec<u8> = Vec::new();
    loop {
        line.clear();
        let read = input
            .read_until(b'\n', &mut line)
            .map_err(|err| error(OutcomeCode::IoError, format!("stdin is unreadable: {err}")))?;
        if read == 0 {
            break;
        }
        if let Some(reply) = handle_bytes(&mut session, &line) {
            stdout
                .write_all(&canonical_bytes(&reply))
                .and_then(|()| stdout.flush())
                .map_err(|err| {
                    error(OutcomeCode::IoError, format!("stdout is unwritable: {err}"))
                })?;
        }
    }
    note_uncaptured_session(&session, started);
    Ok(CliResult {
        stdout: Vec::new(),
        exit_code: 0,
    })
}

fn note_uncaptured_session(session: &Session, started: u64) {
    let Some(workspace) = session
        .workspace
        .as_deref()
        .filter(|_| session.served_tool_call)
        .filter(|workspace| find_workspace_root(workspace).is_some())
    else {
        return;
    };
    if let Err(err) = links::record_uncaptured_server(workspace, started) {
        let _ = writeln!(
            std::io::stderr(),
            "napl mcp: cannot record the capture gap: {err}"
        );
    }
}
