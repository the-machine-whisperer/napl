use crate::hook::args::Options;
use crate::hook::command::from_options;
use crate::hook::corpus::{self, HarnessSet};
use crate::hook::faults::{self, BuildError, Fault, Judgement, Verdict, ALL};
use crate::hook::layout::{remove_tree, write_baseline, Dirs};
use crate::hook::replay::{scratch_root, sut_absent};
use crate::summary::{Status, Summary, Sut};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::process::ExitCode;

pub const RIG: &str = "s12-faults";

const BUILTIN_PAYLOAD: &[u8] = br#"{"session_id":"sess-rig","transcript_path":"/home/dev/.claude/projects/p/sess-rig.jsonl","cwd":"/home/dev/project","permission_mode":"default","hook_event_name":"UserPromptSubmit","prompt":"Add a retry to the fetch helper"}"#;

fn prompt_payload(set: &HarnessSet) -> Vec<u8> {
    set.payloads
        .iter()
        .find(|payload| payload.event == "prompt")
        .or_else(|| set.payloads.first())
        .map(|payload| payload.bytes.clone())
        .unwrap_or_else(|| BUILTIN_PAYLOAD.to_vec())
}

fn settle(statuses: &[Status]) -> Status {
    if statuses.contains(&Status::Fail) {
        Status::Fail
    } else if statuses.contains(&Status::CannotDecide) {
        Status::CannotDecide
    } else {
        Status::Pass
    }
}

fn summary(
    status: Status,
    reason: Option<String>,
    metrics: Map<String, Value>,
    thresholds: Map<String, Value>,
    sut: Sut,
) -> Summary {
    Summary {
        rig: RIG.to_string(),
        status,
        reason,
        metrics,
        thresholds,
        sut,
        seed: None,
    }
}

fn first_problem(entries: &[(&str, Status, String)]) -> Option<String> {
    entries
        .iter()
        .find(|(_, status, _)| *status != Status::Pass)
        .map(|(name, _, detail)| format!("{name}: {detail}"))
}

fn state_label(verdict: &Verdict) -> (&'static str, String, Status) {
    match verdict {
        Verdict::Present(detail) => ("present", detail.clone(), Status::Pass),
        Verdict::Absent(detail) => ("absent", detail.clone(), Status::Fail),
        Verdict::Undecided(detail) => ("undecided", detail.clone(), Status::CannotDecide),
    }
}

fn control_clean(fault: Fault, root: &Path) -> Result<(), String> {
    let dirs = Dirs::new(root);
    write_baseline(&dirs).map_err(|error| error.to_string())?;
    let state = faults::State::healthy(fault, dirs, BUILTIN_PAYLOAD);
    let verdict = faults::verify(&state);
    state.finish();
    match verdict {
        Verdict::Present(detail) => Err(format!(
            "the verifier reports the fault on a healthy state: {detail}"
        )),
        _ => Ok(()),
    }
}

pub fn self_test(options: &Options) -> Summary {
    let base = match scratch_root(options, "faults-self-test") {
        Ok(base) => base,
        Err(reason) => return Summary::cannot_decide(RIG, &reason),
    };
    let mut entries: Vec<(&str, Status, String)> = Vec::new();
    let mut per_fault = Map::new();
    for fault in ALL {
        let root = base.join(fault.name());
        let built = faults::build(fault, &root, BUILTIN_PAYLOAD);
        let (state_name, detail, status) = match built {
            Ok(state) => {
                let verdict = faults::verify(&state);
                state.finish();
                state_label(&verdict)
            }
            Err(BuildError::Unavailable(reason)) => ("undecided", reason, Status::CannotDecide),
            Err(BuildError::Failed(reason)) => ("undecided", reason, Status::CannotDecide),
        };
        let control = control_clean(fault, &base.join(format!("{}-control", fault.name())));
        let (status, detail) = match (status, &control) {
            (Status::Pass, Err(problem)) => (Status::Fail, format!("{detail}; control: {problem}")),
            _ => (status, detail),
        };
        eprintln!(
            "napl-bench: self-test {:<22} {state_name:<9} {detail}",
            fault.name()
        );
        per_fault.insert(
            fault.name().to_string(),
            json!({"state": state_name, "detail": detail, "control_clean": control.is_ok()}),
        );
        entries.push((fault.name(), status, detail));
    }
    if !options.keep_scratch {
        remove_tree(&base);
    }
    let present = entries
        .iter()
        .filter(|(_, status, _)| *status == Status::Pass)
        .count();
    let status = settle(
        &entries
            .iter()
            .map(|(_, status, _)| *status)
            .collect::<Vec<Status>>(),
    );
    let reason = first_problem(&entries);
    let mut metrics = Map::new();
    metrics.insert("mode".to_string(), json!("self-test"));
    metrics.insert("faults_total".to_string(), json!(ALL.len()));
    metrics.insert("faults_present".to_string(), json!(present));
    metrics.insert("faults".to_string(), Value::Object(per_fault));
    let mut thresholds = Map::new();
    thresholds.insert("faults_present".to_string(), json!(ALL.len()));
    summary(status, reason, metrics, thresholds, Sut::default())
}

pub fn run_self_test(options: &Options) -> ExitCode {
    self_test(options).emit()
}

pub fn inject(options: &Options) -> Summary {
    let hook = match from_options(options.hook_cmd.as_deref(), options.reference_stub) {
        Ok(hook) => hook,
        Err(detail) => return sut_absent(RIG, &detail),
    };
    let dir = options.fixtures.clone().unwrap_or_else(corpus::default_dir);
    let corpus = match corpus::load(&dir, &options.harnesses) {
        Ok(corpus) => corpus,
        Err(detail) => {
            eprintln!("napl-bench: fixtures-absent: {detail}");
            let mut missing = Summary::cannot_decide(RIG, "fixtures-absent");
            missing.metrics.insert("detail".to_string(), json!(detail));
            return missing;
        }
    };
    let base = match scratch_root(options, "faults") {
        Ok(base) => base,
        Err(reason) => return Summary::cannot_decide(RIG, &reason),
    };
    let mut entries: Vec<(&str, Status, String)> = Vec::new();
    let mut per_fault = Map::new();
    let mut worst_ms: f64 = 0.0;
    for fault in ALL {
        let mut outcomes: Vec<Status> = Vec::new();
        let mut detail = String::new();
        let mut slowest: f64 = 0.0;
        let mut traces = 0;
        for set in &corpus.sets {
            let root = base.join(format!("{}-{}", fault.name(), set.harness));
            let payload = prompt_payload(set);
            let judgement = match faults::build(fault, &root, &payload) {
                Ok(state) => faults::run_fault(
                    state,
                    &hook.invocation(&set.harness, "prompt"),
                    &set.harness,
                    options.p99_ms,
                ),
                Err(BuildError::Unavailable(reason)) => Judgement::CannotDecide(reason),
                Err(BuildError::Failed(reason)) => Judgement::CannotDecide(reason),
            };
            let (status, note) = match judgement {
                Judgement::Pass {
                    elapsed_ms,
                    left_trace,
                } => {
                    slowest = slowest.max(elapsed_ms);
                    traces += usize::from(left_trace);
                    (
                        Status::Pass,
                        format!("{} {:.1} ms", set.harness, elapsed_ms),
                    )
                }
                Judgement::Fail(reason) => (Status::Fail, format!("{}: {reason}", set.harness)),
                Judgement::CannotDecide(reason) => {
                    (Status::CannotDecide, format!("{}: {reason}", set.harness))
                }
            };
            if status != Status::Pass && detail.is_empty() {
                detail = note.clone();
            }
            eprintln!("napl-bench: fault {:<22} {note}", fault.name());
            outcomes.push(status);
        }
        let status = settle(&outcomes);
        worst_ms = worst_ms.max(slowest);
        per_fault.insert(
            fault.name().to_string(),
            json!({
                "result": match status { Status::Pass => "pass", Status::Fail => "fail", Status::CannotDecide => "cannot-decide" },
                "slowest_ms": crate::hook::stats::round3(slowest),
                "runs_leaving_a_trace_in_the_data_dir": traces,
                "detail": detail,
            }),
        );
        entries.push((fault.name(), status, detail));
    }
    if !options.keep_scratch {
        remove_tree(&base);
    }
    let open = entries
        .iter()
        .filter(|(_, status, _)| *status == Status::Pass)
        .count();
    let status = settle(
        &entries
            .iter()
            .map(|(_, status, _)| *status)
            .collect::<Vec<Status>>(),
    );
    let mut reason = first_problem(&entries);
    if status == Status::Pass && hook.reference_stub {
        reason = Some(
            "reference-stub: fail-open judged against the in-rig stub, not the napl hook"
                .to_string(),
        );
    }
    let mut metrics = Map::new();
    metrics.insert("mode".to_string(), json!("run"));
    metrics.insert("hook_cmd".to_string(), json!(hook.describe()));
    metrics.insert(
        "sut_kind".to_string(),
        json!(if hook.reference_stub {
            "reference-stub"
        } else {
            "external"
        }),
    );
    metrics.insert(
        "harnesses".to_string(),
        json!(corpus
            .sets
            .iter()
            .map(|set| set.harness.clone())
            .collect::<Vec<_>>()),
    );
    metrics.insert("faults_total".to_string(), json!(ALL.len()));
    metrics.insert("faults_open".to_string(), json!(open));
    metrics.insert(
        "slowest_ms".to_string(),
        json!(crate::hook::stats::round3(worst_ms)),
    );
    metrics.insert("faults".to_string(), Value::Object(per_fault));
    metrics.insert(
        "capture_gap_record".to_string(),
        json!("not judged: the C-06 and C-07 record formats are not frozen, so the rig only reports whether the data dir changed"),
    );
    let mut thresholds = Map::new();
    thresholds.insert("faults_open".to_string(), json!(ALL.len()));
    thresholds.insert("budget_ms".to_string(), json!(options.p99_ms));
    let sut = Sut {
        bin: Some(hook.program.to_string_lossy().into_owned()),
        rev: None,
    };
    summary(status, reason, metrics, thresholds, sut)
}

pub fn run(options: &Options) -> ExitCode {
    inject(options).emit()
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

    fn write_prompt_fixture(root: &Path) {
        let path = root.join("codex/v1/prompt-1.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            r#"{"session_id":"s","transcript_path":null,"cwd":"/w","hook_event_name":"UserPromptSubmit","turn_id":"t","permission_mode":"default","prompt":"p"}"#,
        )
        .unwrap();
    }

    #[test]
    fn the_self_test_builds_and_verifies_all_eight_faults() {
        let root = scratch("inject-selftest");
        let mut opts = options("--faults --self-test");
        opts.scratch = Some(root.clone());
        let result = self_test(&opts);
        let line: Value = serde_json::from_str(&result.to_line()).unwrap();
        assert_eq!(line["metrics"]["faults_total"], 8);
        assert_eq!(line["thresholds"]["faults_present"], 8);
        let faults = line["metrics"]["faults"].as_object().unwrap();
        assert_eq!(faults.len(), 8);
        for (name, entry) in faults {
            assert_eq!(entry["control_clean"], true, "{name}");
            assert_ne!(entry["state"], "absent", "{name}: {entry}");
        }
        assert!(
            matches!(result.status, Status::Pass | Status::CannotDecide),
            "{:?}",
            result.reason
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn faults_without_a_hook_command_is_sut_absent() {
        let result = inject(&options("--faults"));
        assert_eq!(result.status, Status::CannotDecide);
        assert_eq!(result.reason.as_deref(), Some("sut-absent"));
    }

    #[test]
    fn a_fail_open_hook_passes_and_a_fail_closed_hook_fails() {
        let root = scratch("inject-run");
        write_prompt_fixture(&root);
        let mut open = options("--faults");
        open.hook_cmd = Some("sh -c 'cat > /dev/null; exit 0'".to_string());
        open.p99_ms = 60_000.0;
        open.fixtures = Some(root.clone());
        open.scratch = Some(root.join("scratch-open"));
        let passed = inject(&open);
        assert!(
            matches!(passed.status, Status::Pass | Status::CannotDecide),
            "{:?}",
            passed.reason
        );
        let line: Value = serde_json::from_str(&passed.to_line()).unwrap();
        assert!(line["metrics"]["faults_open"].as_u64().unwrap() >= 5);
        let mut closed = open.clone();
        closed.hook_cmd = Some("sh -c 'cat > /dev/null; exit 1'".to_string());
        closed.scratch = Some(root.join("scratch-closed"));
        let failed = inject(&closed);
        assert_eq!(failed.status, Status::Fail);
        let line: Value = serde_json::from_str(&failed.to_line()).unwrap();
        assert!(
            line["metrics"]["faults_open"].as_u64().unwrap() <= 1,
            "{line}"
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
