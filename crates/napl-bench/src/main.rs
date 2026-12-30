mod drift;
mod envelope;
mod hook;
mod mcp;
mod redaction;
mod sandbox;
mod store;
mod summary;
mod telemetry;

use napl_store as _;
use sha2 as _;
use std::env;
use std::process::ExitCode;
use summary::usage_error;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.split_first() {
        Some((subcommand, rest)) => match subcommand.as_str() {
            "store" => store::run(rest),
            "history" => store::run_history(rest),
            "hook" => hook::run(rest),
            "redaction" => redaction::run(rest),
            "drift" => drift::run(rest),
            "envelope" => envelope::run(rest),
            "mcp" => mcp::run(rest),
            "telemetry-schema" => telemetry::run(rest),
            other => usage_error(&format!("unknown subcommand `{other}`")),
        },
        None => usage_error("missing subcommand"),
    }
}
