mod golden;
mod seed;

use crate::sandbox::{self, Sandbox};
use crate::store::rev_from_name;
use crate::summary::{usage_error, Status, Summary};
use golden::Violation;
use seed::{Seeder, DEVELOPERS, PLACES};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

const RIG: &str = "V-32";
const SESSIONS: usize = 1000;
const ON_DISK: [&str; 7] = [
    "prompt",
    "session",
    "reason",
    "rationale",
    "question",
    "decision",
    "toolinput",
];
const USAGE: &str =
    "usage: napl-bench telemetry-schema [--napl-bin <path>] [--sessions <n>] [--seed <n>] [--keep]";

struct Options {
    bin: Option<PathBuf>,
    sessions: usize,
    seed: u64,
    keep: bool,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        bin: None,
        sessions: SESSIONS,
        seed: 1,
        keep: false,
    };
    let mut cursor = args.iter();
    while let Some(flag) = cursor.next() {
        if flag == "--keep" {
            options.keep = true;
            continue;
        }
        let value = cursor
            .next()
            .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))?;
        let number = || {
            value
                .parse::<u64>()
                .map_err(|_| format!("{flag} needs a whole number, got `{value}`"))
        };
        match flag.as_str() {
            "--napl-bin" => options.bin = Some(PathBuf::from(value)),
            "--sessions" => options.sessions = number()? as usize,
            "--seed" => options.seed = number()?,
            other => return Err(format!("unknown flag `{other}`\n{USAGE}")),
        }
    }
    if options.sessions == 0 {
        return Err("--sessions needs at least 1".to_string());
    }
    Ok(options)
}

struct Exported {
    alone: Vec<u8>,
    shared: Vec<u8>,
    metrics: Map<String, Value>,
}

fn current_week(sandbox: &Sandbox, bin: &Path, workspace: &Path) -> Result<String, String> {
    let ran = sandbox.run(bin, &["stats"], workspace, b"")?;
    ran.json()["week"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| ran.failure("napl stats"))
}

fn export(sandbox: &Sandbox, bin: &Path, workspace: &Path, week: &str) -> Result<Vec<u8>, String> {
    let ran = sandbox.run(bin, &["stats", "--export", week], workspace, b"")?;
    let path = ran.json()["path"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| ran.failure("napl stats --export"))?;
    fs::read(&path).map_err(|error| format!("cannot read the export {path}: {error}"))
}

fn total(counts: &Value) -> u64 {
    counts.as_object().map_or(0, |members| {
        members.values().filter_map(Value::as_u64).sum()
    })
}

fn vacuous(body: &Value, sessions: usize) -> Option<String> {
    let captured: u64 = body["dispositions"]["byHarness"]
        .as_object()
        .map_or(0, |harnesses| {
            harnesses
                .values()
                .filter_map(|counts| counts["captured"].as_u64())
                .sum()
        });
    let revisions = &body["mcpSessions"]["byRevision"];
    let decided = body["decisions"]["durationMsHistogram"]
        .as_array()
        .and_then(|buckets| buckets.last())
        .and_then(|bucket| bucket["count"].as_u64());
    let empty = [
        ("captured prompts", captured < sessions as u64),
        ("reconciled sessions", body["sessions"].as_u64() == Some(0)),
        ("proposals", total(&body["proposals"]["byOutcome"]) == 0),
        ("capture gaps", total(&body["captureGaps"]["byType"]) == 0),
        ("timed decisions", decided.unwrap_or(0) == 0),
        (
            "sessions of both revisions",
            revisions["2025-11-25"].as_u64().unwrap_or(0) == 0
                || revisions["2026-07-28"].as_u64().unwrap_or(0) == 0,
        ),
    ];
    let missing: Vec<&str> = empty
        .iter()
        .filter(|(_, is_empty)| *is_empty)
        .map(|(name, _)| *name)
        .collect();
    (!missing.is_empty()).then(|| {
        format!(
            "vacuous-run: the export counts too few {}",
            missing.join(", ")
        )
    })
}

fn produce(options: &Options, bin: &Path, root: &Path) -> Result<Exported, String> {
    let sandbox = Sandbox::new(root, &root.join("home"))?;
    sandbox::answers_like_napl(&sandbox, bin)?;
    let workspace = root.join("ws");
    let seeder = Seeder {
        sandbox: &sandbox,
        bin,
        workspace: workspace.clone(),
        seed: options.seed,
    };
    let sut = |error: String| format!("sut-error: {error}");
    seeder.prepare().map_err(sut)?;
    let week = current_week(&sandbox, bin, &workspace).map_err(sut)?;
    let sent = seeder.sessions(options.sessions).map_err(sut)?;
    seeder.agent_work(&sent.events).map_err(sut)?;
    let alone = export(&sandbox, bin, &workspace, &week).map_err(sut)?;
    let planted = seeder.decisions().map_err(sut)?;
    let shared = export(&sandbox, bin, &workspace, &week).map_err(sut)?;
    let places = seeder.places_on_disk().map_err(sut)?;
    let absent: Vec<&str> = ON_DISK
        .iter()
        .filter(|place| !places.contains(*place))
        .copied()
        .collect();
    if !absent.is_empty() {
        return Err(format!(
            "vacuous-run: no canary on disk for {}",
            absent.join(", ")
        ));
    }
    let mut metrics = Map::new();
    metrics.insert("sessions".to_string(), json!(options.sessions));
    metrics.insert("hookRuns".to_string(), json!(sent.hook_runs));
    metrics.insert("plantedDecisions".to_string(), json!(planted));
    metrics.insert("canaryPlaces".to_string(), json!(PLACES.len()));
    metrics.insert("canaryPlacesStored".to_string(), json!(places));
    Ok(Exported {
        alone,
        shared,
        metrics,
    })
}

fn judge(exported: &Exported, sessions: usize) -> (Status, Option<String>, Map<String, Value>) {
    let mut metrics = exported.metrics.clone();
    let mut found: Vec<Violation> = golden::check(&exported.alone, &DEVELOPERS);
    found.extend(golden::check(&exported.shared, &DEVELOPERS));
    let alone: Value = serde_json::from_slice(&exported.alone).unwrap_or(Value::Null);
    let shared: Value = serde_json::from_slice(&exported.shared).unwrap_or(Value::Null);
    let count = |kind: golden::Kind| found.iter().filter(|one| one.kind == kind).count();
    metrics.insert(
        "freeTextFields".to_string(),
        json!(count(golden::Kind::FreeText)),
    );
    metrics.insert("canaryHits".to_string(), json!(count(golden::Kind::Canary)));
    metrics.insert(
        "principalHits".to_string(),
        json!(count(golden::Kind::Principal)),
    );
    metrics.insert(
        "fieldSetFaults".to_string(),
        json!(count(golden::Kind::Fields)),
    );
    metrics.insert(
        "activePrincipals".to_string(),
        json!({"oneDeveloper": alone["activePrincipals"], "twoDevelopers": shared["activePrincipals"]}),
    );
    let mut faults: Vec<String> = found.iter().map(|one| one.text.clone()).collect();
    if alone["activePrincipals"] != "lt2" {
        faults.push("one developer is not reported as lt2".to_string());
    }
    if shared["activePrincipals"] != 2 {
        faults.push("two developers are not reported as 2".to_string());
    }
    if let Err(reason) = golden::reported(&exported.shared, &DEVELOPERS) {
        if faults.is_empty() {
            return (
                Status::CannotDecide,
                Some(format!("infra: {reason}")),
                metrics,
            );
        }
    }
    if !faults.is_empty() {
        faults.truncate(5);
        return (Status::Fail, Some(faults.join("; ")), metrics);
    }
    if let Some(reason) = vacuous(&shared, sessions) {
        return (Status::CannotDecide, Some(reason), metrics);
    }
    if sessions < SESSIONS {
        let reason = "corpus-undersized: fewer than the 1,000 sessions of the row";
        return (Status::CannotDecide, Some(reason.to_string()), metrics);
    }
    (Status::Pass, None, metrics)
}

fn measure(options: &Options) -> Summary {
    let started = Instant::now();
    let bin = match sandbox::binary(options.bin.clone()) {
        Ok(bin) => bin,
        Err(reason) => return Summary::cannot_decide(RIG, &reason),
    };
    let root = match sandbox::scratch("telemetry") {
        Ok(root) => root,
        Err(error) => return Summary::cannot_decide(RIG, &format!("infra: {error}")),
    };
    let mut summary = Summary::cannot_decide(RIG, "");
    match produce(options, &bin, &root) {
        Ok(exported) => {
            let (status, reason, metrics) = judge(&exported, options.sessions);
            summary.status = status;
            summary.reason = reason;
            summary.metrics = metrics;
            if options.keep {
                let _ = fs::write(root.join("export-one.json"), &exported.alone);
                let _ = fs::write(root.join("export-two.json"), &exported.shared);
                eprintln!("napl-bench: kept {}", root.display());
            }
        }
        Err(reason) => summary.reason = Some(reason),
    }
    if !options.keep {
        let _ = fs::remove_dir_all(&root);
    }
    summary.metrics.insert(
        "wallSeconds".to_string(),
        json!(started.elapsed().as_secs()),
    );
    for name in [
        "freeTextFields",
        "canaryHits",
        "principalHits",
        "fieldSetFaults",
    ] {
        summary.thresholds.insert(name.to_string(), json!(0));
    }
    summary
        .thresholds
        .insert("sessions".to_string(), json!(SESSIONS));
    summary.sut.rev = rev_from_name(&bin);
    summary.sut.bin = Some(bin.to_string_lossy().into_owned());
    summary.seed = Some(options.seed);
    summary
}

pub fn run(args: &[String]) -> ExitCode {
    match parse(args) {
        Ok(options) => measure(&options).emit(),
        Err(message) => usage_error(&message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exported(body: &Value) -> Exported {
        let mut shared = body.clone();
        shared["activePrincipals"] = json!(2);
        Exported {
            alone: body.to_string().into_bytes(),
            shared: shared.to_string().into_bytes(),
            metrics: Map::new(),
        }
    }

    #[test]
    fn an_export_that_counted_nothing_is_never_a_pass() {
        let (status, reason, _) = judge(&exported(&golden::sample()), SESSIONS);
        assert_eq!(status, Status::CannotDecide);
        assert!(reason.unwrap().starts_with("vacuous-run"));
    }

    #[test]
    fn a_leak_fails_the_run() {
        let mut body = golden::sample();
        body["project"] = json!("zqcanary-prompt-1");
        assert_eq!(judge(&exported(&body), SESSIONS).0, Status::Fail);
    }
}
