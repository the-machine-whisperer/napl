#[cfg(feature = "proto-mcp")]
mod drafts;
#[cfg(feature = "proto-mcp")]
mod propose;
#[cfg(feature = "proto-mcp")]
mod protocol;
#[cfg(feature = "proto-mcp")]
mod state;
#[cfg(feature = "proto-mcp")]
mod tools;

#[cfg(feature = "proto-mcp")]
use std::io::{BufRead as _, Write as _};
#[cfg(feature = "proto-mcp")]
use std::path::Path;

#[cfg(feature = "proto-mcp")]
use crate::canon::canonical_bytes;
#[cfg(feature = "proto-mcp")]
use crate::cli::{flag, CliResult, FlagSpec, WORKSPACE_FLAG};
use crate::cli::CommandSpec;
#[cfg(feature = "proto-mcp")]
use crate::error::{error, OutcomeCode, Result};
#[cfg(feature = "proto-mcp")]
use crate::workspace::find_workspace_root;

#[cfg(feature = "proto-mcp")]
pub use protocol::{handle_bytes, handle_line, Session, PROTOCOL_VERSIONS};
#[cfg(feature = "proto-mcp")]
pub use tools::{tool_definitions, DRAFT_DIR};

#[cfg(feature = "proto-mcp")]
const MCP_FLAGS: &[FlagSpec] = &[WORKSPACE_FLAG];

#[cfg(feature = "proto-mcp")]
pub fn commands() -> &'static [CommandSpec] {
    &[CommandSpec {
        name: "mcp",
        example: "napl mcp",
        summary: "serve the prototype napl_state and napl_propose tools over MCP on stdio",
        usage: "napl mcp [--workspace <path>]",
        flags: MCP_FLAGS,
        passthrough: false,
        run: run_mcp,
    }]
}

#[cfg(not(feature = "proto-mcp"))]
pub fn commands() -> &'static [CommandSpec] {
    &[]
}

#[cfg(feature = "proto-mcp")]
fn run_mcp(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = match flag(args, "--workspace")? {
        Some(explicit) => Some(cwd.join(explicit)),
        None => find_workspace_root(cwd),
    };
    let mut session = Session::new(workspace);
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
                .map_err(|err| error(OutcomeCode::IoError, format!("stdout is unwritable: {err}")))?;
        }
    }
    Ok(CliResult {
        stdout: Vec::new(),
        exit_code: 0,
    })
}
