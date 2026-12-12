mod args;
mod command;
mod corpus;
mod faults;
mod inject;
mod layout;
mod net;
mod platform;
mod replay;
mod runner;
mod stats;
mod stub;

use crate::summary::usage_error;
use args::Mode;
use std::process::ExitCode;

pub fn run(args: &[String]) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("stub") => return stub::run(&args[1..]),
        Some("probe-socket") => return stub::probe_socket(),
        Some("probe-resolve") => return stub::probe_resolve(),
        _ => {}
    }
    match args::parse(args) {
        Ok(options) => match options.mode {
            Mode::Replay => replay::run(&options),
            Mode::Faults => inject::run(&options),
            Mode::FaultsSelfTest => inject::run_self_test(&options),
            Mode::CheckFixtures => replay::run_check_fixtures(&options),
        },
        Err(message) => usage_error(&message),
    }
}

#[cfg(test)]
pub mod test_support {
    use std::fs;
    use std::path::PathBuf;

    pub fn scratch(label: &str) -> PathBuf {
        let exe = std::env::current_exe().expect("test binary path");
        let base = exe
            .parent()
            .and_then(|deps| deps.parent())
            .expect("target profile dir")
            .join("napl-bench-hook-tests");
        let dir = base.join(format!("{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create test scratch");
        dir
    }
}
