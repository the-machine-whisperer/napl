use crate::hook::net::Method;
use crate::hook::replay::{P95_BUDGET_MS, P99_BUDGET_MS};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Replay,
    Faults,
    FaultsSelfTest,
    CheckFixtures,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub mode: Mode,
    pub n: usize,
    pub runs: usize,
    pub warmup: usize,
    pub hook_cmd: Option<String>,
    pub reference_stub: bool,
    pub net_assert: bool,
    pub net_method: Option<Method>,
    pub strace_bin: String,
    pub sandbox_exec_bin: String,
    pub fixtures: Option<PathBuf>,
    pub harnesses: Vec<String>,
    pub scratch: Option<PathBuf>,
    pub timeout_ms: u64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub keep_scratch: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            mode: Mode::Replay,
            n: 1000,
            runs: 1,
            warmup: 0,
            hook_cmd: None,
            reference_stub: false,
            net_assert: false,
            net_method: Method::for_host(),
            strace_bin: "strace".to_string(),
            sandbox_exec_bin: "sandbox-exec".to_string(),
            fixtures: None,
            harnesses: Vec::new(),
            scratch: None,
            timeout_ms: 5000,
            p95_ms: P95_BUDGET_MS,
            p99_ms: P99_BUDGET_MS,
            keep_scratch: false,
        }
    }
}

fn count(text: &str, flag: &str, minimum: usize) -> Result<usize, String> {
    match text.parse::<usize>() {
        Ok(value) if value >= minimum => Ok(value),
        _ => Err(format!(
            "{flag} needs an integer of at least {minimum}, got `{text}`"
        )),
    }
}

fn budget(text: &str, flag: &str) -> Result<f64, String> {
    match text.parse::<f64>() {
        Ok(value) if value.is_finite() && value > 0.0 => Ok(value),
        _ => Err(format!(
            "{flag} needs a positive number of milliseconds, got `{text}`"
        )),
    }
}

pub fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut faults = false;
    let mut self_test = false;
    let mut check_fixtures = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_string())),
            _ => (arg.as_str(), None),
        };
        let switch = matches!(
            flag,
            "--faults"
                | "--self-test"
                | "--check-fixtures"
                | "--net-assert"
                | "--reference-stub"
                | "--keep-scratch"
        );
        if switch && inline.is_some() {
            return Err(format!("{flag} takes no value"));
        }
        if switch {
            match flag {
                "--faults" => faults = true,
                "--self-test" => self_test = true,
                "--check-fixtures" => check_fixtures = true,
                "--net-assert" => options.net_assert = true,
                "--reference-stub" => options.reference_stub = true,
                _ => options.keep_scratch = true,
            }
            continue;
        }
        let value = match inline {
            Some(value) => value,
            None => iter
                .next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))?,
        };
        match flag {
            "--n" => options.n = count(&value, flag, 1)?,
            "--runs" => options.runs = count(&value, flag, 1)?,
            "--warmup" => options.warmup = count(&value, flag, 0)?,
            "--timeout-ms" => options.timeout_ms = count(&value, flag, 1)? as u64,
            "--p95-ms" => options.p95_ms = budget(&value, flag)?,
            "--p99-ms" => options.p99_ms = budget(&value, flag)?,
            "--hook-cmd" => options.hook_cmd = Some(value),
            "--strace-bin" => options.strace_bin = value,
            "--sandbox-exec-bin" => options.sandbox_exec_bin = value,
            "--fixtures" => options.fixtures = Some(PathBuf::from(value)),
            "--scratch" => options.scratch = Some(PathBuf::from(value)),
            "--harness" => options.harnesses.push(value),
            "--net-method" => {
                options.net_method = Some(Method::parse(&value).ok_or_else(|| {
                    format!("--net-method is strace or sandbox-exec, got `{value}`")
                })?)
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    if let Some(unknown) = options
        .harnesses
        .iter()
        .find(|name| !crate::hook::corpus::HARNESSES.contains(&name.as_str()))
    {
        return Err(format!("unknown harness `{unknown}`"));
    }
    options.mode = match (faults, self_test, check_fixtures) {
        (false, false, false) => Mode::Replay,
        (true, false, false) => Mode::Faults,
        (true, true, false) => Mode::FaultsSelfTest,
        (false, false, true) => Mode::CheckFixtures,
        (false, true, _) => return Err("--self-test needs --faults".to_string()),
        _ => return Err("--faults and --check-fixtures are exclusive".to_string()),
    };
    if options.net_assert && options.mode != Mode::Replay {
        return Err(
            "--net-assert belongs to the latency replay, not to --faults or --check-fixtures"
                .to_string(),
        );
    }
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> Result<Options, String> {
        let args: Vec<String> = text.split_whitespace().map(str::to_string).collect();
        parse(&args)
    }

    #[test]
    fn no_arguments_is_a_replay_of_a_thousand_events() {
        let options = parsed("").unwrap();
        assert_eq!(options.mode, Mode::Replay);
        assert_eq!(options.n, 1000);
        assert_eq!(options.runs, 1);
        assert!(options.hook_cmd.is_none());
        assert!(!options.net_assert);
    }

    #[test]
    fn the_documented_flags_parse_in_both_spellings() {
        let options =
            parsed("--n 50 --runs=3 --hook-cmd=napl --net-assert --harness codex --harness=cursor")
                .unwrap();
        assert_eq!(options.n, 50);
        assert_eq!(options.runs, 3);
        assert_eq!(options.hook_cmd.as_deref(), Some("napl"));
        assert!(options.net_assert);
        assert_eq!(options.harnesses, vec!["codex", "cursor"]);
    }

    #[test]
    fn modes_are_resolved_and_exclusive() {
        assert_eq!(parsed("--faults").unwrap().mode, Mode::Faults);
        assert_eq!(
            parsed("--faults --self-test").unwrap().mode,
            Mode::FaultsSelfTest
        );
        assert_eq!(
            parsed("--check-fixtures").unwrap().mode,
            Mode::CheckFixtures
        );
        assert!(parsed("--self-test").is_err());
        assert!(parsed("--faults --check-fixtures").is_err());
        assert!(parsed("--faults --net-assert").is_err());
    }

    #[test]
    fn bad_values_and_unknown_flags_are_usage_errors() {
        for bad in [
            "--n 0",
            "--n abc",
            "--n",
            "--runs 0",
            "--bogus",
            "--faults=1",
            "--harness vim",
            "--net-method dtrace",
            "--timeout-ms 0",
        ] {
            assert!(parsed(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_budgets_default_to_b01_and_can_be_relaxed_for_a_relative_pr_bound() {
        let defaults = parsed("").unwrap();
        assert_eq!((defaults.p95_ms, defaults.p99_ms), (100.0, 250.0));
        let relaxed = parsed("--p95-ms 150.5 --p99-ms=400").unwrap();
        assert_eq!((relaxed.p95_ms, relaxed.p99_ms), (150.5, 400.0));
    }

    #[test]
    fn the_net_method_can_be_forced() {
        assert_eq!(
            parsed("--net-method sandbox-exec").unwrap().net_method,
            Some(Method::SandboxExec)
        );
        assert_eq!(
            parsed("--strace-bin /nope/strace").unwrap().strace_bin,
            "/nope/strace"
        );
    }
}
