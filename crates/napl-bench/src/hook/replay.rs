use crate::hook::args::Options;
use crate::hook::command::{from_options, Hook};
use crate::hook::corpus::{self, Corpus, HarnessSet, MIN_PAYLOADS_PER_HARNESS};
use crate::hook::layout::{remove_tree, write_baseline, Dirs};
use crate::hook::net::{self, Outcome, Tools};
use crate::hook::runner::{invoke, Spec};
use crate::hook::stats::{median, percentile, round3, sorted};
use crate::summary::{Status, Summary, Sut};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

pub const P95_BUDGET_MS: f64 = 100.0;
pub const P99_BUDGET_MS: f64 = 250.0;
pub const RIG: &str = "V-18";
pub const MAX_FAILURES_PER_HARNESS: usize = 25;

#[derive(Debug, Clone, Copy)]
struct RunStats {
    p50: f64,
    p95: f64,
    p99: f64,
    max: f64,
}

struct Measured {
    harness: String,
    payloads: usize,
    versions: Vec<String>,
    runs: Vec<RunStats>,
    failed: usize,
    aborted: bool,
    first_failure: Option<String>,
}

pub fn sut_absent(rig: &str, detail: &str) -> Summary {
    eprintln!("napl-bench: sut-absent: {detail}");
    let mut summary = Summary::cannot_decide(rig, "sut-absent");
    summary.metrics.insert("detail".to_string(), json!(detail));
    summary
}

pub fn scratch_root(options: &Options, label: &str) -> Result<PathBuf, String> {
    let base = options
        .scratch
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("napl-bench-hook"));
    let root = base.join(format!("{label}-{}", std::process::id()));
    let root = std::path::absolute(&root).unwrap_or(root);
    match root.ancestors().find(|dir| dir.join(".napl").is_dir()) {
        Some(workspace) => Err(format!(
            "infra: scratch {} is inside the napl workspace {}, where the hook under test would read that workspace; pass --scratch outside one",
            root.display(),
            workspace.display()
        )),
        None => Ok(root),
    }
}

fn timeout(options: &Options) -> Duration {
    Duration::from_millis(options.timeout_ms)
}

fn measure_set(set: &HarnessSet, hook: &Hook, dirs: &Dirs, options: &Options) -> Measured {
    let mut versions: Vec<String> = set
        .payloads
        .iter()
        .map(|payload| payload.version.clone())
        .collect();
    versions.dedup();
    let mut measured = Measured {
        harness: set.harness.clone(),
        payloads: set.payloads.len(),
        versions,
        runs: Vec::new(),
        failed: 0,
        aborted: false,
        first_failure: None,
    };
    let fire = |index: usize| {
        let payload = &set.payloads[index % set.payloads.len()];
        let argv = hook.invocation(&set.harness, &payload.event);
        let env = dirs.env(&set.harness, &payload.event);
        let result = invoke(&Spec {
            argv: &argv,
            cwd: &dirs.workspace,
            env: &env,
            stdin: &payload.bytes,
            timeout: timeout(options),
        });
        (payload.event.clone(), result)
    };
    for index in 0..options.warmup {
        fire(index);
    }
    'runs: for _ in 0..options.runs {
        let mut millis = Vec::with_capacity(options.n);
        for index in 0..options.n {
            let (event, result) = fire(index);
            millis.push(result.elapsed_ms());
            if !result.succeeded() {
                measured.failed += 1;
                if measured.first_failure.is_none() {
                    measured.first_failure = Some(format!(
                        "{}/{event}: exit {:?}, timed_out {}, {}",
                        set.harness,
                        result.exit_code,
                        result.timed_out,
                        result.spawn_error.clone().unwrap_or_else(|| result
                            .stderr_text()
                            .lines()
                            .next()
                            .unwrap_or("")
                            .to_string())
                    ));
                }
            }
            if measured.failed >= MAX_FAILURES_PER_HARNESS {
                measured.aborted = true;
                break;
            }
        }
        let ordered = sorted(&millis);
        measured.runs.push(RunStats {
            p50: percentile(&ordered, 50.0),
            p95: percentile(&ordered, 95.0),
            p99: percentile(&ordered, 99.0),
            max: ordered.last().copied().unwrap_or(0.0),
        });
        if measured.aborted {
            break 'runs;
        }
    }
    measured
}

fn mid(runs: &[RunStats], pick: fn(&RunStats) -> f64) -> f64 {
    median(&runs.iter().map(pick).collect::<Vec<f64>>())
}

fn harness_metrics(measured: &Measured, n: usize) -> Value {
    json!({
        "payloads": measured.payloads,
        "versions": measured.versions,
        "samples_per_run": n,
        "p50_ms": round3(mid(&measured.runs, |r| r.p50)),
        "p95_ms": round3(mid(&measured.runs, |r| r.p95)),
        "p99_ms": round3(mid(&measured.runs, |r| r.p99)),
        "max_ms": round3(mid(&measured.runs, |r| r.max)),
        "runs_p95_ms": measured.runs.iter().map(|r| round3(r.p95)).collect::<Vec<f64>>(),
        "failed_invocations": measured.failed,
        "aborted_after_failures": measured.aborted,
    })
}

fn misses(measured: &[Measured], options: &Options) -> Vec<String> {
    let mut found = Vec::new();
    for entry in measured {
        let p95 = mid(&entry.runs, |r| r.p95);
        let p99 = mid(&entry.runs, |r| r.p99);
        if p95 > options.p95_ms {
            found.push(format!(
                "{} p95 {:.3} ms > {}",
                entry.harness, p95, options.p95_ms
            ));
        }
        if p99 > options.p99_ms {
            found.push(format!(
                "{} p99 {:.3} ms > {}",
                entry.harness, p99, options.p99_ms
            ));
        }
        if entry.failed > 0 {
            found.push(format!(
                "{} had {} failed invocations ({})",
                entry.harness,
                entry.failed,
                entry.first_failure.clone().unwrap_or_default()
            ));
        }
    }
    found
}

fn net_metrics(outcome: &Option<Outcome>, method: &str) -> Value {
    match outcome {
        None => json!({"asserted": false}),
        Some(Outcome::Pass {
            invocations,
            observed,
        }) => json!({
            "asserted": true, "method": method, "result": "pass", "invocations": invocations,
            "network_syscalls_observed": observed, "inet_violations": 0
        }),
        Some(Outcome::Fail {
            violations,
            invocations,
        }) => json!({
            "asserted": true, "method": method, "result": "fail", "invocations": invocations,
            "inet_violations": violations.len(), "first_violations": violations.iter().take(5).collect::<Vec<_>>()
        }),
        Some(Outcome::CannotDecide { reason }) => json!({
            "asserted": true, "method": method, "result": "cannot-decide", "reason": reason
        }),
    }
}

fn print_table(measured: &[Measured]) {
    eprintln!(
        "{:<12} {:>8} {:>10} {:>10} {:>10} {:>10}",
        "harness", "payloads", "p50 ms", "p95 ms", "p99 ms", "max ms"
    );
    for entry in measured {
        eprintln!(
            "{:<12} {:>8} {:>10.3} {:>10.3} {:>10.3} {:>10.3}",
            entry.harness,
            entry.payloads,
            mid(&entry.runs, |r| r.p50),
            mid(&entry.runs, |r| r.p95),
            mid(&entry.runs, |r| r.p99),
            mid(&entry.runs, |r| r.max)
        );
    }
}

fn load_corpus(options: &Options) -> Result<Corpus, String> {
    let dir = options.fixtures.clone().unwrap_or_else(corpus::default_dir);
    corpus::load(&dir, &options.harnesses)
}

pub fn replay(options: &Options) -> Summary {
    let hook = match from_options(options.hook_cmd.as_deref(), options.reference_stub) {
        Ok(hook) => hook,
        Err(detail) => return sut_absent(RIG, &detail),
    };
    let corpus = match load_corpus(options) {
        Ok(corpus) => corpus,
        Err(detail) => {
            eprintln!("napl-bench: fixtures-absent: {detail}");
            let mut summary = Summary::cannot_decide(RIG, "fixtures-absent");
            summary.metrics.insert("detail".to_string(), json!(detail));
            return summary;
        }
    };
    let root = match scratch_root(options, "replay") {
        Ok(root) => root,
        Err(reason) => return Summary::cannot_decide(RIG, &reason),
    };
    let dirs = Dirs::new(&root);
    if let Err(error) = write_baseline(&dirs) {
        return Summary::cannot_decide(RIG, &format!("infra: scratch {}: {error}", root.display()));
    }
    let measured: Vec<Measured> = corpus
        .sets
        .iter()
        .map(|set| measure_set(set, &hook, &dirs, options))
        .collect();
    print_table(&measured);
    let method_label = options
        .net_method
        .map(|method| method.label())
        .unwrap_or("none");
    let tools = Tools {
        strace: options.strace_bin.clone(),
        sandbox_exec: options.sandbox_exec_bin.clone(),
    };
    let outcome = options
        .net_assert
        .then(|| net::assert_no_network(options.net_method, &tools, &hook, &corpus, &dirs));
    if !options.keep_scratch {
        remove_tree(&root);
    }
    if let Some(marker) = outcome.as_ref().and_then(Outcome::marker) {
        eprintln!("{marker}");
    }
    let mut harnesses = Map::new();
    for entry in &measured {
        harnesses.insert(entry.harness.clone(), harness_metrics(entry, options.n));
    }
    let mut metrics = Map::new();
    metrics.insert("hook_cmd".to_string(), json!(hook.describe()));
    metrics.insert(
        "sut_kind".to_string(),
        json!(if hook.reference_stub {
            "reference-stub"
        } else {
            "external"
        }),
    );
    metrics.insert("n".to_string(), json!(options.n));
    metrics.insert("runs".to_string(), json!(options.runs));
    metrics.insert("warmup".to_string(), json!(options.warmup));
    metrics.insert("percentile_method".to_string(), json!("nearest-rank"));
    metrics.insert("harnesses".to_string(), Value::Object(harnesses));
    metrics.insert("net".to_string(), net_metrics(&outcome, method_label));
    let mut thresholds = Map::new();
    thresholds.insert("p95_ms".to_string(), json!(options.p95_ms));
    thresholds.insert("p99_ms".to_string(), json!(options.p99_ms));
    thresholds.insert("failed_invocations".to_string(), json!(0));
    thresholds.insert("inet_violations".to_string(), json!(0));
    let mut problems = misses(&measured, options);
    let mut undecided: Option<String> = None;
    match &outcome {
        Some(Outcome::Fail { violations, .. }) => problems.push(format!(
            "{} network violation(s), first: {}",
            violations.len(),
            violations[0]
        )),
        Some(Outcome::CannotDecide { reason }) => undecided = Some(reason.clone()),
        _ => {}
    }
    let (status, reason) = if !problems.is_empty() {
        (Status::Fail, Some(problems.join("; ")))
    } else if let Some(reason) = undecided {
        (Status::CannotDecide, Some(reason))
    } else if hook.reference_stub {
        (
            Status::Pass,
            Some(
                "reference-stub: thresholds judged against the in-rig stub, not the napl hook"
                    .to_string(),
            ),
        )
    } else {
        (Status::Pass, None)
    };
    Summary {
        rig: RIG.to_string(),
        status,
        reason,
        metrics,
        thresholds,
        sut: Sut {
            bin: Some(hook.program.to_string_lossy().into_owned()),
            rev: None,
        },
        seed: None,
    }
}

pub fn run(options: &Options) -> ExitCode {
    replay(options).emit()
}

pub fn check_fixtures(options: &Options) -> Summary {
    let dir = options.fixtures.clone().unwrap_or_else(corpus::default_dir);
    let report = corpus::check(Path::new(&dir));
    for problem in &report.problems {
        eprintln!("napl-bench: fixtures: {problem}");
    }
    for row in &report.provenance {
        eprintln!(
            "provenance {} {} source={} retrieved={} doc_url={}",
            row.harness, row.version, row.source, row.retrieved, row.doc_url
        );
    }
    for (harness, key, fields) in &report.required {
        eprintln!("required {harness} {key}: {}", fields.join(", "));
    }
    let mut harnesses = Map::new();
    for (harness, count) in &report.counts {
        let versions = report
            .versions
            .iter()
            .find(|(name, _)| name == harness)
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        let missing = report
            .events_missing
            .iter()
            .find(|(name, _)| name == harness)
            .map(|(_, e)| e.clone())
            .unwrap_or_default();
        harnesses.insert(
            harness.clone(),
            json!({"payloads": count, "versions": versions, "events_missing": missing}),
        );
    }
    let mut metrics = Map::new();
    metrics.insert("dir".to_string(), json!(dir.to_string_lossy()));
    metrics.insert(
        "payloads_total".to_string(),
        json!(report.counts.iter().map(|(_, c)| c).sum::<usize>()),
    );
    metrics.insert("harnesses".to_string(), Value::Object(harnesses));
    metrics.insert("problems".to_string(), json!(report.problems.len()));
    metrics.insert(
        "first_problems".to_string(),
        json!(report.problems.iter().take(10).collect::<Vec<_>>()),
    );
    let mut thresholds = Map::new();
    thresholds.insert(
        "min_payloads_per_harness".to_string(),
        json!(MIN_PAYLOADS_PER_HARNESS),
    );
    thresholds.insert("problems".to_string(), json!(0));
    let (status, reason) = if report.ok() {
        (Status::Pass, None)
    } else {
        (
            Status::Fail,
            Some(format!(
                "{} fixture problem(s), first: {}",
                report.problems.len(),
                report.problems[0]
            )),
        )
    };
    Summary {
        rig: "s12-fixtures".to_string(),
        status,
        reason,
        metrics,
        thresholds,
        sut: Sut::default(),
        seed: None,
    }
}

pub fn run_check_fixtures(options: &Options) -> ExitCode {
    check_fixtures(options).emit()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hook::args::parse;
    use crate::hook::test_support::scratch;
    use std::fs;

    fn options(args: &str) -> Options {
        let list: Vec<String> = args.split_whitespace().map(str::to_string).collect();
        parse(&list).unwrap()
    }

    fn write_fixture(root: &Path, harness: &str, file: &str, body: &str) {
        let path = root.join(harness).join("v1").join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn tiny_corpus(root: &Path) {
        write_fixture(
            root,
            "codex",
            "prompt-1.json",
            r#"{"session_id":"s","transcript_path":null,"cwd":"/w","hook_event_name":"UserPromptSubmit","turn_id":"t","permission_mode":"default","prompt":"p"}"#,
        );
        write_fixture(
            root,
            "codex",
            "stop-1.json",
            r#"{"session_id":"s","transcript_path":null,"cwd":"/w","hook_event_name":"Stop","turn_id":"t","permission_mode":"default","stop_hook_active":false,"last_assistant_message":null}"#,
        );
    }

    fn command_options(root: &Path, cmd: &str, extra: &str) -> Options {
        let mut opts = options(&format!("--n 6 {extra}"));
        opts.hook_cmd = Some(cmd.to_string());
        opts.fixtures = Some(root.to_path_buf());
        opts.scratch = Some(root.join("scratch"));
        opts
    }

    #[test]
    fn without_a_hook_command_the_line_is_cannot_decide_sut_absent() {
        let summary = replay(&options("--n 3"));
        assert_eq!(summary.status, Status::CannotDecide);
        assert_eq!(summary.reason.as_deref(), Some("sut-absent"));
        assert_eq!(summary.status.exit_code(), 3);
        assert!(summary.sut.bin.is_none());
    }

    #[test]
    fn a_missing_command_is_sut_absent_too() {
        let mut opts = options("--n 3");
        opts.hook_cmd = Some("/definitely/not/a/hook".to_string());
        let summary = replay(&opts);
        assert_eq!(summary.reason.as_deref(), Some("sut-absent"));
        assert_eq!(summary.status.exit_code(), 3);
    }

    #[test]
    fn a_fast_exit_zero_hook_passes_with_latency_figures_per_harness() {
        let root = scratch("replay-pass");
        tiny_corpus(&root);
        let summary = replay(&command_options(
            &root,
            "sh -c 'cat > /dev/null; exit 0'",
            "--runs 2 --p95-ms 60000 --p99-ms 60000",
        ));
        assert_eq!(summary.status, Status::Pass, "{:?}", summary.reason);
        let line: Value = serde_json::from_str(&summary.to_line()).unwrap();
        let codex = &line["metrics"]["harnesses"]["codex"];
        assert!(codex["p95_ms"].as_f64().unwrap() > 0.0);
        assert!(codex["p50_ms"].as_f64().unwrap() <= codex["p99_ms"].as_f64().unwrap());
        assert_eq!(codex["runs_p95_ms"].as_array().unwrap().len(), 2);
        assert_eq!(codex["samples_per_run"], 6);
        assert_eq!(line["thresholds"]["p95_ms"], 60000.0);
        assert_eq!(line["metrics"]["net"]["asserted"], false);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_hook_over_the_p95_budget_fails_with_the_harness_named() {
        let root = scratch("replay-slow");
        tiny_corpus(&root);
        let summary = replay(&command_options(
            &root,
            "sh -c 'cat > /dev/null; sleep 0.15'",
            "--n 3",
        ));
        assert_eq!(summary.status, Status::Fail);
        assert!(summary.reason.unwrap().contains("codex p95"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_hook_that_exits_nonzero_on_a_golden_payload_fails() {
        let root = scratch("replay-crash");
        tiny_corpus(&root);
        let summary = replay(&command_options(
            &root,
            "sh -c 'cat > /dev/null; exit 1'",
            "",
        ));
        assert_eq!(summary.status, Status::Fail);
        assert!(summary.reason.unwrap().contains("failed invocations"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_broken_hook_stops_the_replay_after_the_failure_cap() {
        let root = scratch("replay-abort");
        tiny_corpus(&root);
        let summary = replay(&command_options(
            &root,
            "sh -c 'cat > /dev/null; exit 1'",
            "--n 500 --runs 3",
        ));
        assert_eq!(summary.status, Status::Fail);
        let line: Value = serde_json::from_str(&summary.to_line()).unwrap();
        let codex = &line["metrics"]["harnesses"]["codex"];
        assert_eq!(codex["aborted_after_failures"], true);
        assert_eq!(codex["failed_invocations"], MAX_FAILURES_PER_HARNESS);
        assert_eq!(codex["runs_p95_ms"].as_array().unwrap().len(), 1);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_hook_receives_the_harness_event_and_payload_bytes() {
        let root = scratch("replay-args");
        tiny_corpus(&root);
        let log = root.join("seen.log");
        let script = format!(
            "sh -c 'printf \"%s %s %s %s\\n\" \"$0\" \"$1\" \"$2\" \"$(wc -c)\" >> {}' hookname",
            log.display()
        );
        let summary = replay(&command_options(
            &root,
            &script,
            "--n 2 --p95-ms 60000 --p99-ms 60000",
        ));
        assert_eq!(summary.status, Status::Pass, "{:?}", summary.reason);
        let seen = fs::read_to_string(&log).unwrap();
        assert!(
            seen.lines()
                .any(|line| line.starts_with("hookname codex prompt")),
            "{seen}"
        );
        assert!(
            seen.lines()
                .any(|line| line.starts_with("hookname codex stop")),
            "{seen}"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn missing_fixtures_are_cannot_decide_not_a_pass() {
        let root = scratch("replay-nofix");
        let summary = replay(&command_options(&root, "sh -c true", ""));
        assert_eq!(summary.status, Status::CannotDecide);
        assert_eq!(summary.reason.as_deref(), Some("fixtures-absent"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn net_assert_with_strace_absent_is_cannot_decide_never_pass() {
        let root = scratch("replay-nostrace");
        tiny_corpus(&root);
        let mut opts = command_options(
            &root,
            "sh -c 'cat > /dev/null'",
            "--net-assert --p95-ms 60000 --p99-ms 60000",
        );
        opts.strace_bin = "/definitely/not/strace".to_string();
        opts.net_method = Some(net::Method::Strace);
        let summary = replay(&opts);
        assert_eq!(summary.status, Status::CannotDecide);
        assert_eq!(summary.reason.as_deref(), Some("tool-absent:strace"));
        assert_eq!(summary.status.exit_code(), 3);
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn net_assert_with_an_unflagged_control_is_cannot_decide_never_pass() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("replay-control-unflagged");
        tiny_corpus(&root);
        let fake = root.join("fake-strace");
        fs::write(
            &fake,
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in -o) : > \"$2\"; shift 2;; *) shift;; esac; done\nexit 0\n",
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let mut opts = command_options(
            &root,
            "sh -c 'cat > /dev/null'",
            "--net-assert --p95-ms 60000 --p99-ms 60000",
        );
        opts.strace_bin = fake.to_string_lossy().into_owned();
        opts.net_method = Some(net::Method::Strace);
        let summary = replay(&opts);
        assert_eq!(summary.status, Status::CannotDecide);
        assert_eq!(
            summary.reason.as_deref(),
            Some("net-assert-control-unflagged")
        );
        assert_eq!(summary.status.exit_code(), 3);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn net_assert_with_sandbox_exec_absent_is_cannot_decide() {
        let root = scratch("replay-nosandbox");
        tiny_corpus(&root);
        let mut opts = command_options(
            &root,
            "sh -c 'cat > /dev/null'",
            "--net-assert --p95-ms 60000 --p99-ms 60000",
        );
        opts.sandbox_exec_bin = "/definitely/not/sandbox-exec".to_string();
        opts.net_method = Some(net::Method::SandboxExec);
        let summary = replay(&opts);
        assert_eq!(summary.reason.as_deref(), Some("tool-absent:sandbox-exec"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_latency_miss_outranks_an_undecided_network_check() {
        let root = scratch("replay-miss-over-undecided");
        tiny_corpus(&root);
        let mut opts = command_options(
            &root,
            "sh -c 'cat > /dev/null; sleep 0.15'",
            "--net-assert --n 2",
        );
        opts.strace_bin = "/definitely/not/strace".to_string();
        opts.net_method = Some(net::Method::Strace);
        assert_eq!(replay(&opts).status, Status::Fail);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn check_fixtures_on_an_empty_dir_fails_with_the_five_harnesses_named() {
        let root = scratch("replay-check-empty");
        let mut opts = options("--check-fixtures");
        opts.fixtures = Some(root.clone());
        let summary = check_fixtures(&opts);
        assert_eq!(summary.status, Status::Fail);
        let line: Value = serde_json::from_str(&summary.to_line()).unwrap();
        assert_eq!(line["metrics"]["harnesses"].as_object().unwrap().len(), 5);
        fs::remove_dir_all(&root).unwrap();
    }
}
