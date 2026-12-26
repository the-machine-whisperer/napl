use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Instant;

use napl::installers::harness::{Harness, HARNESSES};
use serde_json::{json, Map, Value};

use crate::rig::Tools;
use crate::scenario::{load, Cell, Run, Scenario, CODE_FIRST, SPEC_AS_SOURCE};
use crate::{Check, Stop};

pub const RIG: &str = "V-20";
const PASS: &str = "pass";
const FAIL: &str = "fail";
const UNDECIDED: &str = "cannot-decide";
const REASON_CHARS: usize = 1500;
const WORKERS: usize = 4;

pub fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

pub fn tools() -> Tools {
    let sync = PathBuf::from(env!("CARGO_BIN_EXE_napl-sync"));
    let napl =
        variable("NAPL_ACCEPT_NAPL").map_or_else(|| sync.with_file_name("napl"), PathBuf::from);
    Tools {
        napl,
        sync,
        repo: Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."),
    }
}

pub fn work() -> PathBuf {
    let base = variable("NAPL_ACCEPT_WORK").map_or_else(std::env::temp_dir, PathBuf::from);
    let work = base.join(format!("napl-accept-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).expect("the scratch directory is creatable");
    work
}

pub fn missing_tool(tools: &Tools) -> Option<(&'static str, String)> {
    let runs = |program: &str, args: &[&str]| Command::new(program).args(args).output().is_ok();
    if !runs("git", &["--version"]) {
        return Some(("tool-absent:git", "git is not on PATH".to_string()));
    }
    if !runs("sh", &["-c", "true"]) {
        return Some(("tool-absent:sh", "sh is not on PATH".to_string()));
    }
    if !tools.napl.is_file() {
        return Some((
            "sut-absent",
            format!("no napl binary at {}", tools.napl.display()),
        ));
    }
    None
}

fn cells() -> Vec<Cell> {
    let mut cells = Vec::new();
    for flow in [CODE_FIRST, SPEC_AS_SOURCE] {
        for harness in HARNESSES {
            let full = matches!(harness, Harness::ClaudeCode | Harness::Codex);
            for mode in ["solo", "team"] {
                for policy in ["review", "auto"] {
                    if full || (mode == "solo" && policy == "review") {
                        cells.push(Cell {
                            flow,
                            harness,
                            mode,
                            policy,
                        });
                    }
                }
            }
        }
    }
    cells
}

fn shortened(detail: &str) -> String {
    detail.chars().take(REASON_CHARS).collect()
}

fn play(tools: &Tools, cell: Cell, scenario: &Scenario, dir: PathBuf) -> Check {
    catch_unwind(AssertUnwindSafe(|| {
        Run::start(tools, cell, scenario, dir)?.play(scenario)
    }))
    .unwrap_or_else(|panic| {
        let detail = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_string()))
            .unwrap_or_else(|| "a panic with no message".to_string());
        Err(Stop::Failed(format!("panic: {detail}")))
    })
}

fn line(
    cell: &Cell,
    status: &str,
    reason: Option<String>,
    scenarios: Map<String, Value>,
    seconds: f64,
) -> Value {
    json!({
        "v": 1,
        "cell": cell.name(),
        "flow": cell.flow,
        "harness": cell.harness.name(),
        "mode": cell.mode,
        "policy": cell.policy,
        "status": status,
        "reason": reason,
        "scenarios": scenarios,
        "seconds": seconds,
    })
}

fn run_cell(tools: &Tools, work: &Path, cell: Cell, scenarios: &[Scenario]) -> Value {
    let started = Instant::now();
    let mut results = Map::new();
    let mut failures = Vec::new();
    let mut undecided = Vec::new();
    for scenario in scenarios.iter().filter(|scenario| scenario.covers(&cell)) {
        let dir = work.join(cell.name().replace('/', "_")).join(&scenario.id);
        let status = match play(tools, cell, scenario, dir.clone()) {
            Ok(()) => {
                let _ = std::fs::remove_dir_all(dir);
                PASS
            }
            Err(Stop::Failed(detail)) => {
                failures.push(format!("{}: {detail}", scenario.id));
                FAIL
            }
            Err(Stop::Undecided(reason, detail)) => {
                undecided.push(format!("{reason}: {}: {detail}", scenario.id));
                UNDECIDED
            }
        };
        results.insert(scenario.id.clone(), json!(status));
    }
    let (status, reason) = if !failures.is_empty() {
        (FAIL, Some(shortened(&failures.join(" | "))))
    } else if !undecided.is_empty() {
        (UNDECIDED, Some(shortened(&undecided.join(" | "))))
    } else if results.is_empty() {
        (UNDECIDED, Some("vacuous-run".to_string()))
    } else {
        (PASS, None)
    };
    let seconds = (started.elapsed().as_secs_f64() * 100.0).round() / 100.0;
    line(&cell, status, reason, results, seconds)
}

pub fn summary(
    tools: &Tools,
    rig: &str,
    lines: &[Value],
    seconds: f64,
    thresholds: Value,
) -> Value {
    let count = |status: &str| lines.iter().filter(|line| line["status"] == status).count();
    let (status, reason) = if count(FAIL) > 0 {
        (FAIL, Some("cell-failed"))
    } else if lines.is_empty() {
        (UNDECIDED, Some("vacuous-run"))
    } else if count(UNDECIDED) > 0 {
        (UNDECIDED, Some("infra"))
    } else {
        (PASS, None)
    };
    let runs: usize = lines
        .iter()
        .filter_map(|line| line["scenarios"].as_object())
        .map(Map::len)
        .sum();
    json!({
        "v": 1,
        "rig": rig,
        "status": status,
        "reason": reason,
        "metrics": {
            "cells": lines.len(),
            "passed": count(PASS),
            "failed": count(FAIL),
            "cannotDecide": count(UNDECIDED),
            "scenarioRuns": runs,
            "seconds": seconds,
        },
        "thresholds": thresholds,
        "sut": {"bin": tools.napl, "rev": variable("NAPL_ACCEPT_REV")},
        "seed": null,
    })
}

pub fn publish(lines: &[Value]) {
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    match variable("NAPL_ACCEPT_OUT") {
        Some(path) => std::fs::write(&path, text).expect("the report is writable"),
        None => print!("{text}"),
    }
}

fn isolate(work: &Path) {
    for (name, dir) in [
        ("HOME", "home"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CONFIG_HOME", "config"),
    ] {
        let path = work.join(dir);
        std::fs::create_dir_all(&path).expect("the home directories are creatable");
        std::env::set_var(name, path);
    }
    std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
}

fn every(tools: &Tools, work: &Path, cells: &[Cell], scenarios: &[Scenario]) -> Vec<Value> {
    let queue = Mutex::new((0..cells.len()).collect::<VecDeque<usize>>());
    let results = Mutex::new(vec![Value::Null; cells.len()]);
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(WORKERS);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let Some(index) = queue.lock().expect("queue").pop_front() else {
                    return;
                };
                let outcome = run_cell(tools, work, cells[index], scenarios);
                eprintln!("{outcome}");
                results.lock().expect("results")[index] = outcome;
            });
        }
    });
    results.into_inner().expect("results")
}

fn undecided_all(cells: &[Cell], reason: &str, detail: &str) -> Vec<Value> {
    cells
        .iter()
        .map(|cell| {
            line(
                cell,
                UNDECIDED,
                Some(format!("{reason}: {detail}")),
                Map::new(),
                0.0,
            )
        })
        .collect()
}

pub fn matrix() {
    let started = Instant::now();
    let tools = tools();
    let work = work();
    isolate(&work);
    let mut cells = cells();
    if let Some(filter) = variable("NAPL_ACCEPT_CELL") {
        cells.retain(|cell| cell.name().contains(&filter));
    }
    let scenarios = load(&tools.repo);
    let mut lines = match (missing_tool(&tools), &scenarios) {
        (Some((reason, detail)), _) => undecided_all(&cells, reason, &detail),
        (None, Err(stop)) => undecided_all(&cells, "reference-absent", &format!("{stop:?}")),
        (None, Ok(scenarios)) => every(&tools, &work, &cells, scenarios),
    };
    let seconds = (started.elapsed().as_secs_f64() * 100.0).round() / 100.0;
    let total = summary(
        &tools,
        RIG,
        &lines,
        seconds,
        json!({"failedCells": 0, "cannotDecideCells": 0}),
    );
    let passed = total["status"] == PASS;
    let said = total.to_string();
    lines.push(total);
    publish(&lines);
    if passed {
        let _ = std::fs::remove_dir_all(&work);
    }
    assert!(passed, "the matrix did not pass: {said}");
}
