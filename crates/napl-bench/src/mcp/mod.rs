pub mod client;
mod quiet;
mod stand_in;

use crate::sandbox::{self, Sandbox};
use crate::store::reference::{reference_workspace, Reference, Size};
use crate::store::rev_from_name;
use crate::summary::{usage_error, Status, Summary};
use client::{Server, LEGACY};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

const RIG: &str = "V-43";
const BARS: [(&str, f64); 3] = [
    ("napl_state", 300.0),
    ("napl_propose", 1500.0),
    ("napl_check", 2000.0),
];
const REFERENCE: Size = Size {
    modules: 200,
    covered_lines: 50_000,
    transitions: 10_000,
    seed: 1,
};
const CALLS: usize = 200;
const CONTROL_DELAY_MS: u64 = 2100;
const CALLS_PER_QUIET_CONTROL: usize = 10;
const PROPOSING_MODULES: usize = 10;
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
const USAGE: &str = "usage: napl-bench mcp --n <calls> [--napl-bin <path>] [--workspace <dir>] [--modules <n>] [--covered-lines <n>] [--transitions <n>] [--seed <n>] [--stand-in-delay-ms <ms>]";

struct Options {
    calls: usize,
    bin: Option<PathBuf>,
    workspace: Option<PathBuf>,
    size: Size,
    stand_in: Option<u64>,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        calls: CALLS,
        bin: None,
        workspace: None,
        size: REFERENCE,
        stand_in: None,
    };
    let mut cursor = args.iter();
    while let Some(flag) = cursor.next() {
        let value = cursor
            .next()
            .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))?;
        let number = || {
            value
                .parse::<u64>()
                .map_err(|_| format!("{flag} needs a whole number, got `{value}`"))
        };
        let count = || number().map(|found| found as usize);
        match flag.as_str() {
            "--n" => options.calls = count()?,
            "--napl-bin" => options.bin = Some(PathBuf::from(value)),
            "--workspace" => options.workspace = Some(PathBuf::from(value)),
            "--modules" => options.size.modules = count()?,
            "--covered-lines" => options.size.covered_lines = count()?,
            "--transitions" => options.size.transitions = count()?,
            "--seed" => options.size.seed = number()?,
            "--stand-in-delay-ms" => options.stand_in = Some(number()?),
            other => return Err(format!("unknown flag `{other}`\n{USAGE}")),
        }
    }
    let size = options.size;
    if options.calls == 0 || size.modules == 0 {
        return Err("--n and --modules need at least 1".to_string());
    }
    if !(size.modules * 50..=size.modules * 400).contains(&size.covered_lines) {
        return Err("--covered-lines must give every module between 50 and 400 lines".to_string());
    }
    Ok(options)
}

#[derive(Default)]
struct Samples {
    millis: [Vec<f64>; 3],
    controls: Vec<Option<f64>>,
}

fn p95(values: &[f64]) -> f64 {
    let mut ordered = values.to_vec();
    ordered.sort_by(f64::total_cmp);
    let rank = (0.95 * ordered.len() as f64).ceil() as usize;
    ordered
        .get(rank.saturating_sub(1))
        .copied()
        .unwrap_or(f64::INFINITY)
}

fn missed(samples: &Samples) -> Vec<String> {
    BARS.iter()
        .zip(&samples.millis)
        .filter(|((_, bar), millis)| p95(millis) > *bar)
        .map(|((tool, bar), millis)| format!("{tool} p95 {:.0} ms over {bar} ms", p95(millis)))
        .collect()
}

fn verdict(
    missed: &[String],
    quiet: bool,
    stand_in: bool,
    undersized: Option<&str>,
) -> (Status, Option<String>) {
    if !missed.is_empty() {
        let misses = missed.join("; ");
        return if stand_in || quiet {
            (Status::Fail, Some(misses))
        } else {
            (
                Status::CannotDecide,
                Some(format!("host-not-quiet: {misses}")),
            )
        };
    }
    if stand_in {
        let reason = "infra: the stand-in server is not the system under test";
        return (Status::CannotDecide, Some(reason.to_string()));
    }
    match undersized {
        Some(reason) => (Status::CannotDecide, Some(reason.to_string())),
        None => (Status::Pass, None),
    }
}

fn answered(
    server: &mut Server,
    tool: &str,
    arguments: Value,
) -> Result<(Value, Duration), String> {
    let called = server.call(tool, arguments, CALL_TIMEOUT)?;
    if called.is_error {
        return Err(format!("{tool} refused: {}", called.structured));
    }
    if tool == "napl_propose" && called.structured["outcome"] != "proposed" {
        return Err(format!(
            "{tool} did not answer proposed: {}",
            called.structured
        ));
    }
    Ok((called.structured, called.elapsed))
}

fn proposals(server: &mut Server, modules: usize, event: &str) -> Result<Vec<Value>, String> {
    (0..modules.min(PROPOSING_MODULES))
        .map(|index| {
            let module = format!("m{index:03}");
            let (state, _) = answered(
                server,
                "napl_state",
                json!({"scope": {"modules": [module]}, "depth": "full"}),
            )?;
            let anchor = state["modules"][0]["sections"][0]["anchor"]
                .as_str()
                .ok_or_else(|| format!("napl_state gave no section of {module}"))?;
            Ok(json!({
                "promptEventIds": [event],
                "disposition": "amended",
                "module": module,
                "ops": [{"op": "add-sentence", "section": anchor, "text": "The rig asks for one more requirement here."}],
                "rationale": "latency sample",
            }))
        })
        .collect()
}

fn sample(command: Command, calls: usize, modules: usize, event: &str) -> Result<Samples, String> {
    let mut server = Server::start(command)?;
    server.initialize(LEGACY, "napl-bench")?;
    let drafts = proposals(&mut server, modules, event)?;
    let mut samples = Samples::default();
    for (slot, (tool, _)) in BARS.iter().enumerate() {
        for call in 0..calls {
            if call % CALLS_PER_QUIET_CONTROL == 0 {
                samples.controls.push(quiet::control());
            }
            let arguments = match slot {
                0 => json!({"depth": "digest"}),
                1 => drafts[call % drafts.len()].clone(),
                _ => json!({}),
            };
            let (_, elapsed) = answered(&mut server, tool, arguments)?;
            samples.millis[slot].push(elapsed.as_secs_f64() * 1000.0);
        }
        eprintln!(
            "napl-bench: {tool} p95 {:.0} ms over {calls} calls",
            p95(&samples.millis[slot])
        );
    }
    samples.controls.push(quiet::control());
    server.close();
    Ok(samples)
}

fn stand_in_command(delay: u64) -> Result<Command, String> {
    let exe = std::env::current_exe().map_err(|error| format!("infra: {error}"))?;
    let mut command = Command::new(exe);
    command.args(["mcp", "stand-in", &delay.to_string()]);
    Ok(command)
}

fn control_reported() -> Result<(), String> {
    let samples = sample(stand_in_command(CONTROL_DELAY_MS)?, 1, 1, "control")
        .map_err(|error| format!("infra: the control did not run: {error}"))?;
    if missed(&samples).len() == BARS.len() {
        Ok(())
    } else {
        Err("infra: control-unflagged: the late stand-in was not reported".to_string())
    }
}

fn prompt_event(sandbox: &Sandbox, bin: &Path, workspace: &Path) -> Result<String, String> {
    let payload = json!({
        "session_id": "bench",
        "prompt_id": "bench",
        "prompt": "Add one more requirement.",
        "cwd": workspace.to_string_lossy(),
    });
    let ran = sandbox.run(
        bin,
        &["hook", "claude-code", "prompt"],
        workspace,
        payload.to_string().as_bytes(),
    )?;
    let note = ran.json()["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    note.split_once("this prompt is event ")
        .map(|(_, rest)| {
            rest.chars()
                .take_while(char::is_ascii_alphanumeric)
                .collect()
        })
        .ok_or_else(|| ran.failure("the prompt hook named no event"))
}

struct Measured {
    samples: Samples,
    reference: Option<Reference>,
}

fn measure_napl(options: &Options, bin: &Path, root: &Path) -> Result<Measured, String> {
    let home = root.join("home");
    let sandbox = Sandbox::new(root, &home)?;
    sandbox::answers_like_napl(&sandbox, bin)?;
    let dir = options
        .workspace
        .clone()
        .unwrap_or_else(|| root.join("ref"));
    fs::create_dir_all(&dir).map_err(|error| format!("infra: {error}"))?;
    let dir = fs::canonicalize(&dir).map_err(|error| format!("infra: {error}"))?;
    let reference = reference_workspace(&sandbox, bin, &dir, options.size)
        .map_err(|error| format!("infra: the reference workspace was not made: {error}"))?;
    let event = prompt_event(&sandbox, bin, &reference.workspace)
        .map_err(|error| format!("sut-error: {error}"))?;
    let command = sandbox.command(bin, &["mcp"], &reference.workspace);
    let samples = sample(command, options.calls, options.size.modules, &event)
        .map_err(|error| format!("sut-error: {error}"))?;
    Ok(Measured {
        samples,
        reference: Some(reference),
    })
}

fn measure_subject(options: &Options, bin: Option<&Path>) -> Result<Measured, String> {
    if let Some(delay) = options.stand_in {
        let command = stand_in_command(delay)?;
        let samples = sample(command, options.calls, options.size.modules, "stand-in")
            .map_err(|error| format!("infra: {error}"))?;
        return Ok(Measured {
            samples,
            reference: None,
        });
    }
    let bin = bin.ok_or("sut-absent: no binary")?;
    let root = sandbox::scratch("mcp").map_err(|error| format!("infra: {error}"))?;
    let measured = measure_napl(options, bin, &root);
    let _ = fs::remove_dir_all(&root);
    measured
}

fn undersized(options: &Options) -> Option<&'static str> {
    let size = options.size;
    if options.calls < CALLS {
        return Some("n-mismatch: fewer than the 200 calls of the row");
    }
    (size.modules < REFERENCE.modules
        || size.covered_lines < REFERENCE.covered_lines
        || size.transitions < REFERENCE.transitions)
        .then_some("corpus-undersized: the workspace is smaller than the reference workspace")
}

fn metrics(options: &Options, measured: &Measured, wall: f64) -> Map<String, Value> {
    let mut metrics = Map::new();
    for ((tool, _), millis) in BARS.iter().zip(&measured.samples.millis) {
        let max = millis.iter().copied().fold(0.0, f64::max);
        let mut ordered = millis.clone();
        ordered.sort_by(f64::total_cmp);
        let median = ordered.get(ordered.len() / 2).copied().unwrap_or(0.0);
        metrics.insert(
            (*tool).to_string(),
            json!({"n": millis.len(), "p50_ms": median.round(), "p95_ms": p95(millis).round(), "max_ms": max.round()}),
        );
    }
    let controls = &measured.samples.controls;
    metrics.insert(
        "quietControls".to_string(),
        json!({"passed": quiet::passed(controls), "of": controls.len()}),
    );
    metrics.insert(
        "loadavg".to_string(),
        json!(fs::read_to_string("/proc/loadavg")
            .unwrap_or_default()
            .trim()),
    );
    let subject = if options.stand_in.is_some() {
        "stand-in"
    } else {
        "napl"
    };
    metrics.insert("sutKind".to_string(), json!(subject));
    if let Some(reference) = &measured.reference {
        metrics.insert(
            "workspace".to_string(),
            json!({
                "modules": options.size.modules,
                "coveredLines": options.size.covered_lines,
                "transitions": options.size.transitions,
                "madeInSeconds": reference.seconds.round(),
                "reused": reference.reused,
            }),
        );
    }
    metrics.insert("wallSeconds".to_string(), json!(wall.round()));
    metrics
}

fn measure(options: &Options) -> Summary {
    let started = Instant::now();
    let bin = match options.stand_in {
        Some(_) => None,
        None => match sandbox::binary(options.bin.clone()) {
            Ok(bin) => Some(bin),
            Err(reason) => return Summary::cannot_decide(RIG, &reason),
        },
    };
    let measured = control_reported().and_then(|()| measure_subject(options, bin.as_deref()));
    let mut summary = match measured {
        Ok(measured) => {
            let (status, reason) = verdict(
                &missed(&measured.samples),
                quiet::is_quiet(&measured.samples.controls),
                options.stand_in.is_some(),
                undersized(options),
            );
            let mut summary = Summary::cannot_decide(RIG, "");
            summary.status = status;
            summary.reason = reason;
            summary.metrics = metrics(options, &measured, started.elapsed().as_secs_f64());
            summary
        }
        Err(reason) => Summary::cannot_decide(RIG, &reason),
    };
    for (tool, bar) in BARS {
        summary
            .thresholds
            .insert(format!("{tool}_p95_ms"), json!(bar));
    }
    summary.thresholds.insert("n".to_string(), json!(CALLS));
    summary.sut.rev = bin.as_deref().and_then(rev_from_name);
    summary.sut.bin = bin.map(|bin| bin.to_string_lossy().into_owned());
    summary.seed = Some(options.size.seed);
    summary
}

pub fn run(args: &[String]) -> ExitCode {
    if args.first().map(String::as_str) == Some("stand-in") {
        return stand_in::serve(&args[1..]);
    }
    match parse(args) {
        Ok(options) => measure(&options).emit(),
        Err(message) => usage_error(&message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(state: f64, propose: f64, check: f64) -> Samples {
        Samples {
            millis: [vec![state; 20], vec![propose; 20], vec![check; 20]],
            controls: Vec::new(),
        }
    }

    #[test]
    fn each_bar_is_judged_on_its_own_p95_and_a_bar_itself_is_met() {
        assert!(missed(&samples(300.0, 1500.0, 2000.0)).is_empty());
        let late = missed(&samples(301.0, 10.0, 2001.0));
        assert_eq!(late.len(), 2);
        assert!(late[0].starts_with("napl_state p95 301"));
        assert!(late[1].starts_with("napl_check p95 2001"));
    }

    #[test]
    fn a_miss_needs_a_quiet_host_to_fail_and_a_met_bar_passes_anywhere() {
        let late = vec!["napl_state p95 900 ms over 300 ms".to_string()];
        assert_eq!(verdict(&late, true, false, None).0, Status::Fail);
        let (status, reason) = verdict(&late, false, false, None);
        assert_eq!(status, Status::CannotDecide);
        assert!(reason.unwrap().starts_with("host-not-quiet"));
        assert_eq!(verdict(&late, false, true, None).0, Status::Fail);
        assert_eq!(verdict(&[], false, false, None).0, Status::Pass);
        assert_eq!(
            verdict(&[], true, false, Some("corpus-undersized")).0,
            Status::CannotDecide
        );
        assert_eq!(verdict(&[], true, true, None).0, Status::CannotDecide);
    }
}
