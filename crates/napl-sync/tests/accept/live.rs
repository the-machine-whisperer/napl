use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

use napl::installers::harness::Harness;
use serde_json::{json, Map, Value};

use crate::report::{missing_tool, publish, summary, tools, variable, work};
use crate::rig::{run_command, Rig, Tools};
use crate::scenario::{load, prepare, requirements, Scenario};
use crate::{ensure, failed, Check, Stop};

const RIG: &str = "V-20-live";
const SMALLEST_CALL_USD: f64 = 0.01;
const ALLOWED: &str = "Read,Glob,Grep,Edit,Write,MultiEdit,mcp__napl__napl_state,mcp__napl__napl_context,mcp__napl__napl_propose,mcp__napl__napl_check,Bash(napl proposal list),Bash(napl proposal withdraw:*)";
const NEGATIONS: [&str; 4] = ["no", "not", "never", "nor"];

struct Spend {
    cap: f64,
    used: f64,
}

struct Agent {
    program: String,
    model: Option<String>,
    session: Option<String>,
}

impl Agent {
    fn turn(&mut self, rig: &Rig, tools: &Tools, prompt: &str, spend: &mut Spend) -> Check {
        let remaining = spend.cap - spend.used;
        ensure_budget(remaining)?;
        let napl_dir = tools.napl.parent().map(PathBuf::from).unwrap_or_default();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let joined =
            std::env::join_paths(std::iter::once(napl_dir).chain(std::env::split_paths(&path)))
                .unwrap_or_default();
        let mut command = Command::new(&self.program);
        command
            .current_dir(&rig.dir)
            .env("PATH", joined)
            .args(["-p", prompt])
            .args(["--output-format", "json"])
            .args(["--setting-sources", "project"])
            .args(["--mcp-config", ".mcp.json", "--strict-mcp-config"])
            .args(["--permission-mode", "acceptEdits"])
            .args(["--allowedTools", ALLOWED])
            .args(["--max-budget-usd", &format!("{remaining:.2}")]);
        if let Some(model) = &self.model {
            command.args(["--model", model]);
        }
        if let Some(session) = &self.session {
            command.args(["--resume", session]);
        }
        let (code, out, err) = run_command(&mut command, None)?;
        let reply: Value = serde_json::from_str(&out).map_err(|_| {
            Stop::Undecided(
                "infra",
                format!("claude exited {code} with no JSON: {out}{err}"),
            )
        })?;
        let cost = reply["total_cost_usd"].as_f64().ok_or_else(|| {
            Stop::Undecided(
                "infra",
                format!("claude reports no total_cost_usd: {reply}"),
            )
        })?;
        spend.used += cost;
        self.session = reply["session_id"].as_str().map(str::to_string);
        if code != 0 || reply["is_error"] == true {
            return Err(Stop::Undecided(
                "infra",
                format!("claude exited {code}: {reply}"),
            ));
        }
        Ok(())
    }
}

fn ensure_budget(remaining: f64) -> Check {
    if remaining < SMALLEST_CALL_USD {
        return Err(Stop::Undecided(
            "infra",
            "the spend cap is used up".to_string(),
        ));
    }
    Ok(())
}

fn words(sentence: &str) -> Vec<String> {
    let characters: Vec<char> = sentence.to_lowercase().chars().collect();
    let joined: String = characters
        .iter()
        .enumerate()
        .filter(|(at, one)| {
            let between_digits = |offset: usize| {
                characters
                    .get(at.wrapping_sub(offset))
                    .is_some_and(char::is_ascii_digit)
                    && characters
                        .get(at + offset)
                        .is_some_and(char::is_ascii_digit)
            };
            !(**one == ',' && between_digits(1))
        })
        .map(|(_, one)| *one)
        .collect();
    joined
        .split(|one: char| !one.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

fn holds(sentence: &str, group: &Value) -> bool {
    let held = words(sentence);
    group
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .all(|word| held.iter().any(|one| one == word))
}

fn judge(rig: &mut Rig, live: &Value) -> Check<Vec<String>> {
    let state = rig.state()?;
    let sentences = requirements(rig, &state)?;
    for group in live["forbid"].as_array().into_iter().flatten() {
        let hit = sentences.iter().find(|sentence| {
            holds(sentence, group)
                && !words(sentence)
                    .iter()
                    .any(|word| NEGATIONS.contains(&word.as_str()))
        });
        ensure(hit.is_none(), || {
            format!("{hit:?} still states {group}; the spec is {sentences:?}")
        })?;
    }
    for group in live["require"].as_array().into_iter().flatten() {
        ensure(
            sentences.iter().any(|sentence| holds(sentence, group)),
            || format!("no sentence states {group}; the spec is {sentences:?}"),
        )?;
    }
    let open = state["undispositioned"].as_array().map_or(0, Vec::len);
    ensure(open == 0, || format!("{open} prompts have no disposition"))?;
    let gaps = state["captureGaps"].clone();
    ensure(gaps.as_array().is_none_or(Vec::is_empty), || {
        format!("capture gaps: {gaps}")
    })?;
    let listed = rig.ok(&["proposal", "list"])?;
    let waiting = listed["proposals"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| matches!(entry["state"].as_str(), Some("proposed" | "conflict")))
        .count();
    ensure(waiting == 0, || {
        format!("{waiting} proposals still wait: {listed}")
    })?;
    Ok(sentences)
}

fn play(
    tools: &Tools,
    scenario: &Scenario,
    live: &Value,
    dir: PathBuf,
    spend: &mut Spend,
) -> Check<Vec<String>> {
    let mut rig = Rig::new(tools, dir, Harness::ClaudeCode);
    prepare(&mut rig, scenario.workspace(), false)?;
    let mut agent = Agent {
        program: variable("NAPL_ACCEPT_CLAUDE").unwrap_or_else(|| "claude".to_string()),
        model: variable("NAPL_ACCEPT_MODEL"),
        session: None,
    };
    for turn in scenario.steps().iter().filter_map(|step| step.get("turn")) {
        let prompt = turn["prompt"]
            .as_str()
            .ok_or_else(|| failed("a turn has a prompt"))?;
        agent.turn(&rig, tools, prompt, spend)?;
        rig.approve()?;
    }
    judge(&mut rig, live)
}

fn line(scenario: &str, outcome: &Check<Vec<String>>, spent: f64) -> Value {
    let (status, reason, sentences) = match outcome {
        Ok(sentences) => ("pass", None, sentences.clone()),
        Err(Stop::Failed(detail)) => ("fail", Some(detail.clone()), Vec::new()),
        Err(Stop::Undecided(reason, detail)) => (
            "cannot-decide",
            Some(format!("{reason}: {detail}")),
            Vec::new(),
        ),
    };
    let mut scenarios = Map::new();
    scenarios.insert(scenario.to_string(), json!(status));
    json!({
        "v": 1,
        "cell": "live/claude-code/solo/review",
        "status": status,
        "reason": reason,
        "scenarios": scenarios,
        "sentences": sentences,
        "spentUsd": (spent * 10000.0).round() / 10000.0,
    })
}

pub fn run() {
    let Some(cap) = variable("NAPL_ACCEPT_MAX_USD").and_then(|text| text.parse::<f64>().ok())
    else {
        eprintln!("live runs spend money: run scripts/accept/live.sh --max-usd <amount>");
        return;
    };
    let started = Instant::now();
    let tools = tools();
    let work = work();
    let data = work.join("data");
    std::fs::create_dir_all(&data).expect("the data home is creatable");
    std::env::set_var("XDG_DATA_HOME", &data);
    let only = variable("NAPL_ACCEPT_SCENARIO");
    let mut spend = Spend { cap, used: 0.0 };
    let mut lines = Vec::new();
    let scenarios = load(&tools.repo);
    if let Some((reason, detail)) = missing_tool(&tools) {
        lines.push(line("none", &Err(Stop::Undecided(reason, detail)), 0.0));
    } else {
        match &scenarios {
            Err(stop) => lines.push(line("none", &Err(stop.clone()), 0.0)),
            Ok(scenarios) => {
                for scenario in scenarios {
                    let wanted = only.as_ref().is_none_or(|only| *only == scenario.id);
                    let Some(live) = scenario.live().filter(|_| wanted) else {
                        continue;
                    };
                    let before = spend.used;
                    let outcome = play(&tools, scenario, live, work.join(&scenario.id), &mut spend);
                    let said = line(&scenario.id, &outcome, spend.used - before);
                    eprintln!("{said}");
                    lines.push(said);
                }
            }
        }
    }
    let seconds = (started.elapsed().as_secs_f64() * 100.0).round() / 100.0;
    let mut total = summary(&tools, RIG, &lines, seconds, json!({"maxUsd": cap}));
    total["metrics"]["spentUsd"] = json!((spend.used * 10000.0).round() / 10000.0);
    let passed = total["status"] == "pass";
    let said = total.to_string();
    lines.push(total);
    publish(&lines);
    if passed {
        let _ = std::fs::remove_dir_all(&work);
    } else {
        eprintln!("the live workspaces are kept in {}", work.display());
    }
    assert!(passed, "the live run did not pass: {said}");
}
