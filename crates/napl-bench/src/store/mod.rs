mod args;
mod content;
mod fsx;
mod generate;
mod git;
mod linemap;
mod model;
mod objects;
pub mod reference;
mod report;
mod rng;
mod runner;
mod script;
mod session;
mod stats;

use crate::summary::{usage_error, Summary};
pub use args::rev_from_name;
use args::{Config, Mode};
pub use rng::Rng;
use std::fs;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

pub fn run(args: &[String]) -> ExitCode {
    dispatch(Mode::Store, args)
}

pub fn run_history(args: &[String]) -> ExitCode {
    dispatch(Mode::History, args)
}

fn dispatch(mode: Mode, args: &[String]) -> ExitCode {
    match args::parse(mode, args) {
        Ok(config) => measure(&config).emit(),
        Err(message) => usage_error(&message),
    }
}

fn runnable(bin: &Path) -> Result<(), String> {
    if !bin.is_file() {
        return Err(format!("sut-absent: {} is not a file", bin.display()));
    }
    let here = fsx::rigs_root();
    fs::create_dir_all(&here)
        .map_err(|error| format!("infra: cannot create {}: {error}", here.display()))?;
    let outcome = runner::execute(bin, &["--help"], &here, Duration::from_secs(60))
        .map_err(|error| format!("sut-absent: {error}"))?;
    match outcome.json() {
        Some(document) if outcome.ok() && document.get("contractVersion").is_some() => Ok(()),
        _ => Err(format!(
            "sut-absent: {} did not answer --help like napl",
            bin.display()
        )),
    }
}

fn tidy(config: &Config, run_dir: &Path) {
    if !config.keep {
        let _ = fs::remove_dir_all(run_dir.join("ws"));
        let _ = fs::remove_dir_all(run_dir.join("attr"));
    }
}

fn measure(config: &Config) -> Summary {
    if config.generate_only {
        return match session::generate_only(config) {
            Ok((generated, run_dir)) => {
                tidy(config, &run_dir);
                report::generated_only(config, &generated)
            }
            Err(error) => report::cannot_decide(config, None, &format!("infra: {error}")),
        };
    }
    let Some(bin) = config.napl.as_deref() else {
        return report::cannot_decide(config, None, "sut-absent: --napl <bin> was not given");
    };
    if let Err(reason) = runnable(bin) {
        return report::cannot_decide(config, Some(bin), &reason);
    }
    match session::run(config, bin) {
        Ok(finished) => {
            let summary = report::summarize(config, bin, &finished);
            tidy(config, &finished.run_dir);
            summary
        }
        Err(error) => report::cannot_decide(config, Some(bin), &format!("sut-error: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::summary::Status;

    fn config(line: &str) -> Config {
        let words: Vec<String> = line.split_whitespace().map(str::to_string).collect();
        args::parse(Mode::Store, &words).unwrap()
    }

    #[test]
    fn without_a_napl_binary_the_rig_cannot_decide_with_sut_absent() {
        let summary = measure(&config(""));
        assert_eq!(summary.status, Status::CannotDecide);
        assert!(summary.reason.unwrap().starts_with("sut-absent"));
    }

    #[test]
    fn a_path_that_is_not_a_file_or_not_napl_is_sut_absent() {
        let missing = measure(&config("--napl /nonexistent/napl-4cda05c"));
        assert_eq!(missing.status, Status::CannotDecide);
        assert!(missing
            .reason
            .unwrap()
            .starts_with("sut-absent: /nonexistent/napl-4cda05c is not a file"));
        let impostor = measure(&config("--napl /bin/sh"));
        assert!(impostor
            .reason
            .unwrap()
            .contains("did not answer --help like napl"));
    }

    #[test]
    fn generate_only_prints_digests_and_leaves_no_tree_unless_kept() {
        let name = format!("unit-mod-{}", std::process::id());
        let summary = measure(&config(&format!(
            "--modules 2 --covered-lines 200 --transitions 5 --generate-only --name {name}"
        )));
        assert_eq!(summary.status, Status::CannotDecide);
        assert!(summary.metrics.contains_key("tree_sha256"));
        let dir = fsx::rigs_root().join(&name);
        assert!(!dir.join("ws").exists());
        assert!(!dir.join("attr").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
