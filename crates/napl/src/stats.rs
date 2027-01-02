use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{json, Value};

use crate::canon::canonical_bytes;
use crate::cli::{
    flag, resolve_workspace, usage, value, CliResult, CommandSpec, FlagSpec, WORKSPACE_FLAG,
};
use crate::disk;
use crate::error::{error, OutcomeCode, Result};
use crate::event_store::reader::{self, Record, Scan};
use crate::event_store::{checkouts, clock, indexer, layout, links, record, snapshot, ulid};
use crate::hook::HARNESSES;
use crate::mcp::PROTOCOL_VERSIONS;
use crate::principal::{principal, UNRESOLVED};
use crate::proposals;
use crate::store_view::get_object;

const DAY_MILLIS: u64 = 86_400_000;
const PROJECT_MAX: usize = 128;
const UNLINKED: &str = "unlinked";
const OTHER: &str = "other";
const INVALID: &str = "invalid";
const NEVER: &str = "never";
const PROPOSAL_OUTCOMES: [&str; 4] = [INVALID, "proposed", "landed", "conflict"];
const ATTEMPTS: [&str; 4] = ["1", "2", "3+", NEVER];
const DISPOSITION_COUNTS: [&str; 7] = [
    "captured",
    "amended",
    "no-spec-change",
    "transient",
    "deferred",
    "abandoned",
    OTHER,
];
const GAP_TYPES: [&str; 19] = [
    reader::TORN_TAIL,
    reader::CORRUPT_RECORD,
    reader::EMPTY_SEGMENT,
    reader::HOOK_INCOMPLETE,
    reader::UNREADABLE_SEGMENT,
    links::NO_HOOK_GAP,
    links::HOOKS_MISSING_GAP,
    crate::requires::SKEW_REASON,
    "payload-too-large",
    "malformed-payload",
    "hook-response-failed",
    "unattributed-change",
    snapshot::TOO_LARGE_GAP,
    snapshot::FAILED_GAP,
    "gate-bypassed",
    proposals::DRAFT_EXPIRED_GAP,
    indexer::PROMPT_EXPIRED_GAP,
    checkouts::GONE_GAP,
    OTHER,
];
const DECISION_OUTCOMES: [&str; 9] = [
    "approved",
    "rejected",
    "edited",
    "update-spec",
    "update-code",
    "accept-divergence",
    "resolved",
    "answered",
    OTHER,
];
const DURATION_EDGES: [u64; 11] = [
    1_000, 2_000, 5_000, 10_000, 15_000, 20_000, 30_000, 45_000, 60_000, 120_000, 300_000,
];

const STATS_FLAGS: &[FlagSpec] = &[
    value(
        "--export",
        "the ISO week, as YYYY-Www, to write to napl-stats-<week>.json in the current directory",
    ),
    WORKSPACE_FLAG,
];

pub fn commands() -> &'static [CommandSpec] {
    &[CommandSpec {
        name: "stats",
        example: "napl stats --export 2026-W52",
        summary: "count one week's napl activity for the project; nothing is sent anywhere",
        usage: "napl stats [--export <YYYY-Www>] [--workspace <path>]",
        flags: STATS_FLAGS,
        passthrough: false,
        run: run_stats,
    }]
}

type Tally = BTreeMap<&'static str, u64>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Week {
    label: String,
    start: u64,
    end: u64,
}

impl Week {
    fn holds(&self, millis: u64) -> bool {
        (self.start..self.end).contains(&millis)
    }

    fn holds_id(&self, id: &str) -> bool {
        ulid::millis_of(id).is_some_and(|millis| self.holds(millis))
    }

    fn holds_time(&self, at: &str) -> bool {
        at >= clock::rfc3339(self.start).as_str() && at < clock::rfc3339(self.end).as_str()
    }
}

fn days_from_civil(year: u64, month: u64, day: u64) -> u64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year / 400;
    let year_of_era = year % 400;
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn weekday(days: u64) -> u64 {
    (days + 3) % 7
}

fn week_of(year: u64, number: u64) -> Option<Week> {
    if !(1971..=9998).contains(&year) || number == 0 || number > 53 {
        return None;
    }
    let fourth = days_from_civil(year, 1, 4);
    let monday = fourth - weekday(fourth) + (number - 1) * 7;
    (monday + 3 < days_from_civil(year + 1, 1, 1)).then(|| Week {
        label: format!("{year:04}-W{number:02}"),
        start: monday * DAY_MILLIS,
        end: (monday + 7) * DAY_MILLIS,
    })
}

fn parse_week(text: &str) -> Option<Week> {
    let (year, number) = text.split_once("-W")?;
    let digits = |part: &str, length: usize| {
        (part.len() == length && part.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| part.parse::<u64>().ok())
            .flatten()
    };
    week_of(digits(year, 4)?, digits(number, 2)?)
}

fn week_containing(millis: u64) -> Option<Week> {
    let days = millis / DAY_MILLIS;
    let thursday = days + 3 - weekday(days);
    let year: u64 = clock::rfc3339(thursday * DAY_MILLIS)
        .get(..4)?
        .parse()
        .ok()?;
    week_of(year, (thursday - days_from_civil(year, 1, 1)) / 7 + 1)
}

fn tally(keys: &[&'static str]) -> Tally {
    keys.iter().map(|key| (*key, 0)).collect()
}

fn bump(counts: &mut Tally, key: &str) {
    let known = if counts.contains_key(key) { key } else { OTHER };
    if let Some(count) = counts.get_mut(known) {
        *count += 1;
    }
}

fn attempt_bucket(number: u64) -> &'static str {
    match number {
        1 => "1",
        2 => "2",
        _ => "3+",
    }
}

fn chain_of(attempt: &Value) -> String {
    let events: BTreeSet<&str> = attempt["events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if events.is_empty() {
        return format!("module {}", attempt["module"].as_str().unwrap_or_default());
    }
    events.into_iter().collect::<Vec<&str>>().join(" ")
}

fn proposal_counts(records: &[Record], week: &Week) -> Value {
    let mut by_outcome = tally(&PROPOSAL_OUTCOMES);
    let mut by_attempt = tally(&ATTEMPTS);
    let mut open: BTreeMap<String, (u64, &str)> = BTreeMap::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for found in records {
        if record::kind_of(&found.value) != Some("attempt") {
            continue;
        }
        if let Some(proposal) = found.value["proposal"].as_str() {
            if !seen.insert(proposal) {
                continue;
            }
        }
        let outcome = found.value["outcome"].as_str().unwrap_or_default();
        let chain = chain_of(&found.value);
        let number = open.get(&chain).map_or(0, |(count, _)| *count) + 1;
        if week.holds_id(&found.id) {
            bump(&mut by_outcome, outcome);
        }
        if outcome == INVALID {
            open.insert(chain, (number, &found.id));
            continue;
        }
        open.remove(&chain);
        if week.holds_id(&found.id) {
            bump(&mut by_attempt, attempt_bucket(number));
        }
    }
    for (_, last) in open.values() {
        if week.holds_id(last) {
            bump(&mut by_attempt, NEVER);
        }
    }
    json!({"byOutcome": by_outcome, "byAttempt": by_attempt})
}

struct Prompts {
    by_harness: BTreeMap<&'static str, Tally>,
    reconciled: u64,
    captured: u64,
}

fn prompt_counts(records: &[Record], week: &Week) -> Prompts {
    let dispositions = reader::latest_dispositions(records);
    let mut by_harness: BTreeMap<&'static str, Tally> = HARNESSES
        .iter()
        .map(|harness| (*harness, tally(&DISPOSITION_COUNTS)))
        .collect();
    let mut sessions: BTreeMap<(String, String), bool> = BTreeMap::new();
    let mut captured = 0;
    for event in links::captured(records) {
        if !week.holds_id(&event.id) {
            continue;
        }
        captured += 1;
        let disposition = dispositions
            .get(&event.id)
            .and_then(|found| found.value["disposition"].as_str());
        let harness = HARNESSES
            .iter()
            .find(|known| **known == event.harness)
            .copied()
            .unwrap_or("generic");
        if let Some(counts) = by_harness.get_mut(harness) {
            bump(counts, "captured");
            if let Some(disposition) = disposition {
                bump(counts, disposition);
            }
        }
        let reconciled = sessions
            .entry((event.harness, event.session))
            .or_insert(true);
        *reconciled &= disposition.is_some();
    }
    Prompts {
        by_harness,
        reconciled: sessions.values().filter(|reconciled| **reconciled).count() as u64,
        captured,
    }
}

fn gap_counts(scan: &Scan, week: &Week) -> Tally {
    let mut by_type = tally(&GAP_TYPES);
    for gap in &scan.gaps {
        let made = gap.segment.get(..ulid::LENGTH);
        if made.is_some_and(|made| week.holds_id(made)) {
            bump(&mut by_type, gap.reason);
        }
    }
    for found in &scan.records {
        if record::kind_of(&found.value) == Some("gap") && week.holds_id(&found.id) {
            bump(
                &mut by_type,
                found.value["reason"].as_str().unwrap_or_default(),
            );
        }
    }
    by_type
}

fn session_counts(records: &[Record], week: &Week) -> Tally {
    let mut by_revision = tally(&[PROTOCOL_VERSIONS[0], PROTOCOL_VERSIONS[1], OTHER]);
    for found in records {
        if record::kind_of(&found.value) == Some("mcp-session") && week.holds_id(&found.id) {
            bump(
                &mut by_revision,
                found.value["revision"].as_str().unwrap_or_default(),
            );
        }
    }
    by_revision
}

fn decisions_in(workspace: &Path, week: &Week) -> Vec<Value> {
    let mut found: BTreeMap<String, Value> =
        proposals::local_decisions(workspace).into_iter().collect();
    let store = disk::open(workspace);
    for name in proposals::recorded_objects(&store) {
        if let Ok((napl_store::store_hash::ObjectKind::Decision, bytes)) = get_object(&store, &name)
        {
            if let Ok(decision) = serde_json::from_slice(&bytes) {
                found.insert(name, decision);
            }
        }
    }
    found
        .into_values()
        .filter(|decision| {
            decision["at"]
                .as_str()
                .is_some_and(|at| week.holds_time(at))
        })
        .collect()
}

fn decision_counts(decisions: &[Value]) -> Value {
    let mut by_outcome = tally(&DECISION_OUTCOMES);
    let mut durations: Vec<u64> = Vec::new();
    for decision in decisions {
        bump(
            &mut by_outcome,
            decision["outcome"].as_str().unwrap_or_default(),
        );
        durations.extend(decision["durationMs"].as_u64());
    }
    let histogram: Vec<Value> = DURATION_EDGES
        .iter()
        .map(|edge| {
            let within = durations
                .iter()
                .filter(|duration| *duration <= edge)
                .count();
            json!({"leMs": edge, "count": within})
        })
        .chain([json!({"leMs": null, "count": durations.len()})])
        .collect();
    json!({"byOutcome": by_outcome, "durationMsHistogram": histogram})
}

fn active_principals(workspace: &Path, decisions: &[Value], captured: u64) -> Value {
    let mut principals: BTreeSet<String> = decisions
        .iter()
        .filter_map(|decision| decision["principal"].as_str().map(str::to_string))
        .collect();
    if captured > 0 {
        principals.insert(principal(workspace).id);
    }
    principals.remove(UNRESOLVED);
    match principals.len() {
        0 | 1 => json!("lt2"),
        count => json!(count),
    }
}

fn project(workspace: &Path) -> String {
    std::fs::read(workspace.join(disk::REMOTE_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|remote| remote["project"].as_str().map(str::to_string))
        .filter(|name| {
            !name.is_empty()
                && name.len() <= PROJECT_MAX
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        })
        .unwrap_or_else(|| UNLINKED.to_string())
}

fn report(workspace: &Path, week: &Week) -> Result<Value> {
    let scan = links::history(workspace).map_err(|err| {
        error(
            OutcomeCode::IoError,
            format!("the local event store is unreadable: {err}"),
        )
    })?;
    let prompts = prompt_counts(&scan.records, week);
    let decisions = decisions_in(workspace, week);
    Ok(json!({
        "v": 1,
        "project": project(workspace),
        "week": week.label,
        "napl": env!("CARGO_PKG_VERSION"),
        "proposals": proposal_counts(&scan.records, week),
        "dispositions": {"byHarness": prompts.by_harness},
        "captureGaps": {"byType": gap_counts(&scan, week)},
        "decisions": decision_counts(&decisions),
        "mcpSessions": {"byRevision": session_counts(&scan.records, week)},
        "sessions": prompts.reconciled,
        "activePrincipals": active_principals(workspace, &decisions, prompts.captured),
    }))
}

fn run_stats(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let export = flag(args, "--export")?;
    let week = match &export {
        Some(text) => parse_week(text),
        None => week_containing(clock::now_millis()),
    }
    .ok_or_else(|| usage("--export takes an ISO week as YYYY-Www, for example 2026-W52"))?;
    let counted = canonical_bytes(&report(&workspace, &week)?);
    if export.is_none() {
        return Ok(CliResult {
            stdout: counted,
            exit_code: 0,
        });
    }
    let path = cwd.join(format!("napl-stats-{}.json", week.label));
    layout::write_private_atomic(&path, &counted).map_err(|err| {
        error(
            OutcomeCode::IoError,
            format!("{} is not writable: {err}", path.display()),
        )
    })?;
    Ok(CliResult {
        stdout: canonical_bytes(&json!({
            "v": 1,
            "outcome": "exported",
            "week": week.label,
            "path": path.to_string_lossy(),
        })),
        exit_code: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_weeks_start_on_monday_and_week_53_exists_only_in_long_years() {
        let week = parse_week("2026-W52").unwrap();
        assert_eq!(clock::rfc3339(week.start), "2026-12-21T00:00:00.000Z");
        assert_eq!(clock::rfc3339(week.end), "2026-12-28T00:00:00.000Z");
        assert_eq!(week_containing(week.end - 1), Some(week));
        assert!(parse_week("2026-W53").is_some());
        assert_eq!(parse_week("2025-W53"), None);
        assert_eq!(parse_week("2026-W00"), None);
        assert_eq!(parse_week("2026-52"), None);
    }
}
