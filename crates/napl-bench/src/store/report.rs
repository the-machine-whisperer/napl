use super::args::{Config, Mode};
use super::linemap;
use super::session::{Generated, Row, Session};
use super::stats::{default_window, median, pack_bound, percentile, window_ratio, write_bound};
use crate::summary::{Status, Summary, Sut};
use serde_json::{json, Map, Value};
use std::path::Path;

pub const RIG: &str = "V-12";
pub const COMMIT_RATIO_MAX: f64 = 1.25;
pub const GROWTH_P95_MAX_BYTES: u64 = 32 * 1024;
pub const GIT_FACTOR_MAX: f64 = 3.0;
pub const GIT_BYTES_MAX: u64 = 64 * 1024 * 1024;

fn round(value: f64) -> Value {
    json!((value * 1000.0).round() / 1000.0)
}

fn column(rows: &[Row], pick: impl Fn(&Row) -> f64) -> Vec<f64> {
    rows.iter().map(pick).collect()
}

fn sut(config: &Config, bin: Option<&Path>) -> Sut {
    Sut {
        bin: bin.map(|path| path.to_string_lossy().into_owned()),
        rev: config.rev.clone(),
    }
}

fn generated_metrics(metrics: &mut Map<String, Value>, config: &Config, generated: &Generated) {
    metrics.insert(
        "mode".to_string(),
        json!(if config.mode == Mode::Store {
            "store"
        } else {
            "history"
        }),
    );
    metrics.insert("modules".to_string(), json!(config.modules));
    metrics.insert("covered_lines".to_string(), json!(generated.covered_lines));
    metrics.insert(
        "covered_lines_final".to_string(),
        json!(generated.covered_lines_final),
    );
    metrics.insert("sections_min".to_string(), json!(generated.sections.0));
    metrics.insert("sections_max".to_string(), json!(generated.sections.1));
    metrics.insert("tree_files".to_string(), json!(generated.files));
    metrics.insert("tree_bytes".to_string(), json!(generated.bytes));
    metrics.insert("tree_sha256".to_string(), json!(generated.tree_sha256));
    metrics.insert(
        "final_tree_sha256".to_string(),
        json!(generated.final_tree_sha256),
    );
    metrics.insert(
        "amendments_sha256".to_string(),
        json!(generated.amendments_sha256),
    );
}

pub fn generated_only(config: &Config, generated: &Generated) -> Summary {
    let mut metrics = Map::new();
    generated_metrics(&mut metrics, config, generated);
    metrics.insert("steps".to_string(), json!(config.steps));
    Summary {
        rig: RIG.to_string(),
        status: Status::CannotDecide,
        reason: Some("generate-only: the tree was generated and nothing was measured".to_string()),
        metrics,
        thresholds: Map::new(),
        sut: sut(config, None),
        seed: Some(config.seed),
    }
}

pub fn cannot_decide(config: &Config, bin: Option<&Path>, reason: &str) -> Summary {
    Summary {
        rig: RIG.to_string(),
        status: Status::CannotDecide,
        reason: Some(reason.to_string()),
        metrics: Map::new(),
        thresholds: Map::new(),
        sut: sut(config, bin),
        seed: Some(config.seed),
    }
}

struct Verdict {
    missed: Vec<String>,
    undecided: Vec<String>,
}

fn session_metrics(metrics: &mut Map<String, Value>, config: &Config, session: &Session) {
    let done = session.rows.len();
    let commit = column(&session.rows, |row| row.commit_ms);
    let add = column(&session.rows, |row| row.add_ms);
    let window = config.window.unwrap_or_else(|| default_window(done));
    metrics.insert("steps_requested".to_string(), json!(config.steps));
    metrics.insert("steps_done".to_string(), json!(done));
    metrics.insert("commits".to_string(), json!(session.commits));
    metrics.insert("window".to_string(), json!(window));
    metrics.insert(
        "populate_commit_ms".to_string(),
        round(session.populate_commit_ms),
    );
    metrics.insert(
        "populate_commit_cpu_ms".to_string(),
        json!(session.populate_commit_cpu_ms.map(f64::round)),
    );
    metrics.insert(
        "populate_store_bytes".to_string(),
        json!(session.populate_store_bytes),
    );
    metrics.insert(
        "populate_total_ms".to_string(),
        round(session.populate_total_ms),
    );
    metrics.insert(
        "populate_new_object_bytes".to_string(),
        json!(session.populate_new_bytes),
    );
    metrics.insert(
        "commit_ms_median".to_string(),
        round(median(&commit).unwrap_or(0.0)),
    );
    metrics.insert(
        "commit_ms_p95".to_string(),
        round(percentile(&commit, 95.0).unwrap_or(0.0)),
    );
    metrics.insert(
        "commit_ms_max".to_string(),
        round(commit.iter().copied().fold(0.0, f64::max)),
    );
    metrics.insert(
        "add_ms_p95".to_string(),
        round(percentile(&add, 95.0).unwrap_or(0.0)),
    );
    let cpu: Vec<f64> = session
        .rows
        .iter()
        .filter_map(|row| row.commit_cpu_ms)
        .collect();
    if cpu.len() == done {
        metrics.insert(
            "commit_cpu_ms_median".to_string(),
            round(median(&cpu).unwrap_or(0.0)),
        );
        metrics.insert(
            "commit_cpu_ms_p95".to_string(),
            round(percentile(&cpu, 95.0).unwrap_or(0.0)),
        );
        if let Some(found) = window_ratio(&cpu, window) {
            metrics.insert("commit_cpu_p95_ms_first".to_string(), round(found.first));
            metrics.insert("commit_cpu_p95_ms_last".to_string(), round(found.last));
            metrics.insert("commit_cpu_p95_ratio".to_string(), round(found.ratio));
        }
    }
    for checkpoint in [100, 1000, 10_000] {
        if checkpoint <= done {
            let ending_here = &commit[checkpoint.saturating_sub(window)..checkpoint];
            metrics.insert(
                format!("commit_p95_ms_at_{checkpoint}"),
                round(percentile(ending_here, 95.0).unwrap_or(0.0)),
            );
        }
    }
    if let Some(found) = window_ratio(&commit, window) {
        metrics.insert("commit_p95_ms_first".to_string(), round(found.first));
        metrics.insert("commit_p95_ms_last".to_string(), round(found.last));
        metrics.insert("commit_p95_ratio".to_string(), round(found.ratio));
    }
    let written = column(&session.rows, |row| row.bytes_written as f64);
    let fresh = column(&session.rows, |row| row.new_object_bytes as f64);
    let growth = growth_column(&session.rows);
    metrics.insert(
        "bytes_written_p95".to_string(),
        round(percentile(&written, 95.0).unwrap_or(0.0)),
    );
    metrics.insert(
        "new_object_bytes_p95".to_string(),
        round(percentile(&fresh, 95.0).unwrap_or(0.0)),
    );
    metrics.insert(
        "write_bound_violations".to_string(),
        json!(write_violations(&session.rows)),
    );
    metrics.insert(
        "write_bound_ratio_max".to_string(),
        round(write_ratio_max(&session.rows)),
    );
    metrics.insert(
        "bytes_source".to_string(),
        json!(session.rows.first().map_or("none", |row| row.bytes_source)),
    );
    metrics.insert(
        "in_tree_growth_p95_bytes".to_string(),
        round(percentile(&growth, 95.0).unwrap_or(0.0)),
    );
    metrics.insert(
        "in_tree_growth_median_bytes".to_string(),
        round(median(&growth).unwrap_or(0.0)),
    );
    metrics.insert(
        "store_bytes_final".to_string(),
        json!(session.rows.last().map_or(0, |row| row.tracked_bytes)),
    );
    metrics.insert(
        "pack_count_max".to_string(),
        json!(session.rows.iter().map(|row| row.packs).max().unwrap_or(0)),
    );
    metrics.insert(
        "pack_count_after_gc".to_string(),
        json!(session
            .checks
            .iter()
            .rev()
            .find_map(|check| check.packs_after_gc)),
    );
    metrics.insert("fsck_runs".to_string(), json!(session.checks.len()));
    metrics.insert("fsck_failures".to_string(), json!(fsck_failures(session)));
    metrics.insert("q_checks".to_string(), json!(session.checks.len()));
    metrics.insert("q_diffs".to_string(), json!(q_diffs(session)));
    metrics.insert(
        "q_sha256".to_string(),
        json!(session.checks.last().map(|check| check.q_sha256.clone())),
    );
    metrics.insert("wall_seconds".to_string(), round(session.wall_seconds));
}

fn growth_column(rows: &[Row]) -> Vec<f64> {
    column(rows, |row| {
        row.growth_bytes as f64 + row.linemap.bytes as f64
    })
}

fn fresh_bytes(session: &Session) -> u64 {
    session
        .rows
        .iter()
        .map(|row| row.new_object_bytes + row.linemap.bytes)
        .sum()
}

fn write_violations(rows: &[Row]) -> usize {
    rows.iter()
        .filter(|row| row.bytes_written > write_bound(row.new_object_bytes))
        .count()
}

fn write_ratio_max(rows: &[Row]) -> f64 {
    rows.iter()
        .map(|row| row.bytes_written as f64 / write_bound(row.new_object_bytes) as f64)
        .fold(0.0, f64::max)
}

fn fsck_failures(session: &Session) -> usize {
    session.checks.iter().map(|check| check.fsck_failures).sum()
}

fn q_diffs(session: &Session) -> usize {
    session.checks.iter().map(|check| check.q_diffs).sum()
}

fn judge_shared(verdict: &mut Verdict, session: &Session) {
    if fsck_failures(session) > 0 {
        verdict
            .missed
            .push(format!("fsck reported {} failures", fsck_failures(session)));
    }
    if q_diffs(session) > 0 {
        verdict
            .missed
            .push(format!("{} q document differences", q_diffs(session)));
    }
    for check in &session.checks {
        if check.linemap_on_disk != check.linemap_present {
            verdict.missed.push(format!(
                "fsck at step {} found {} line-map objects on disk where the ledger holds {}",
                check.step, check.linemap_on_disk, check.linemap_present
            ));
        }
    }
}

fn judge_store(
    verdict: &mut Verdict,
    config: &Config,
    session: &Session,
    metrics: &Map<String, Value>,
) {
    let wall = metrics.get("commit_p95_ratio").and_then(Value::as_f64);
    let cpu = metrics.get("commit_cpu_p95_ratio").and_then(Value::as_f64);
    let worst = wall
        .into_iter()
        .chain(cpu)
        .fold(None, |best: Option<f64>, ratio| {
            Some(best.map_or(ratio, |held| held.max(ratio)))
        });
    match worst {
        Some(ratio) if ratio > COMMIT_RATIO_MAX => verdict.missed.push(format!(
            "B-03 commit p95 ratio {ratio} (wall {wall:?}, cpu {cpu:?}) over the last {} transitions against the first is above {COMMIT_RATIO_MAX}",
            metrics.get("window").and_then(Value::as_u64).unwrap_or(0)
        )),
        Some(_) => {}
        None => verdict.undecided.push("B-03 commit p95 ratio needs at least two windows of transitions".to_string()),
    }
    let violations = write_violations(&session.rows);
    if violations > 0 {
        verdict.missed.push(format!(
            "B-03 bytes written exceed 2x new-object bytes + 16 KiB in {violations} of {} commits",
            session.rows.len()
        ));
    }
    let growth = growth_column(&session.rows);
    let growth_p95 = percentile(&growth, 95.0).unwrap_or(0.0);
    if growth_p95 > GROWTH_P95_MAX_BYTES as f64 {
        verdict.missed.push(format!(
            "B-04 in-tree growth p95 {growth_p95} bytes is above {GROWTH_P95_MAX_BYTES}"
        ));
    }
    let bound = pack_bound(session.commits);
    match session
        .checks
        .iter()
        .rev()
        .find_map(|check| check.packs_after_gc)
    {
        Some(packs) if packs > bound => verdict
            .missed
            .push(format!("C-02 {packs} packs after gc is above {bound}")),
        Some(_) => {}
        None => verdict.undecided.push(format!(
            "C-02 pack count after gc was never measured at {} commits",
            config.steps
        )),
    }
}

fn judge_history(verdict: &mut Verdict, session: &Session) {
    let Some(git) = &session.git else {
        verdict
            .undecided
            .push("B-13 needs the git measurement and none was taken".to_string());
        return;
    };
    let delta = git
        .finish
        .size_pack_bytes
        .saturating_sub(git.base.size_pack_bytes);
    let fresh = fresh_bytes(session);
    if delta > GIT_BYTES_MAX {
        verdict.missed.push(format!(
            "B-13 size-pack grew {delta} bytes, above {GIT_BYTES_MAX}"
        ));
    }
    if fresh == 0 {
        verdict
            .undecided
            .push("B-13 factor has no new-object bytes to divide by".to_string());
    } else if delta as f64 > GIT_FACTOR_MAX * fresh as f64 {
        verdict.missed.push(format!(
            "B-13 size-pack grew {:.2}x the {fresh} new-object bytes, above {GIT_FACTOR_MAX}x",
            delta as f64 / fresh as f64
        ));
    }
}

fn schedule_metrics(metrics: &mut Map<String, Value>, session: &Session) {
    metrics.insert("gc_schedule".to_string(), json!(session.schedule.label));
    metrics.insert(
        "gc_schedule_source".to_string(),
        json!(session.schedule.source),
    );
    metrics.insert("gc_every".to_string(), json!(session.schedule.every));
    metrics.insert("gc_base".to_string(), json!(session.schedule.base));
}

fn history_metrics(metrics: &mut Map<String, Value>, session: &Session) {
    let Some(git) = &session.git else {
        return;
    };
    let delta = git
        .finish
        .size_pack_bytes
        .saturating_sub(git.base.size_pack_bytes);
    let fresh = fresh_bytes(session);
    metrics.insert("gc_runs".to_string(), json!(git.gc_runs));
    metrics.insert("new_object_bytes_total".to_string(), json!(fresh));
    metrics.insert(
        "git_size_pack_base_bytes".to_string(),
        json!(git.base.size_pack_bytes),
    );
    metrics.insert(
        "git_size_pack_final_bytes".to_string(),
        json!(git.finish.size_pack_bytes),
    );
    metrics.insert(
        "git_size_loose_final_bytes".to_string(),
        json!(git.finish.size_loose_bytes),
    );
    metrics.insert("git_growth_bytes".to_string(), json!(delta));
    metrics.insert("git_objects_final".to_string(), json!(git.finish.objects));
    if fresh > 0 {
        metrics.insert(
            "git_growth_factor".to_string(),
            round(delta as f64 / fresh as f64),
        );
    }
}

fn store_thresholds(session: &Session) -> Map<String, Value> {
    let mut thresholds = Map::new();
    thresholds.insert("commit_p95_ratio_max".to_string(), json!(COMMIT_RATIO_MAX));
    thresholds.insert("write_factor_max".to_string(), json!(2));
    thresholds.insert("write_slack_bytes".to_string(), json!(16 * 1024));
    thresholds.insert(
        "in_tree_growth_p95_bytes_max".to_string(),
        json!(GROWTH_P95_MAX_BYTES),
    );
    thresholds.insert(
        "pack_count_after_gc_max".to_string(),
        json!(pack_bound(session.commits)),
    );
    thresholds.insert("fsck_failures_max".to_string(), json!(0));
    thresholds.insert("q_diffs_max".to_string(), json!(0));
    thresholds
}

fn history_thresholds() -> Map<String, Value> {
    let mut thresholds = Map::new();
    thresholds.insert("git_growth_factor_max".to_string(), json!(GIT_FACTOR_MAX));
    thresholds.insert("git_growth_bytes_max".to_string(), json!(GIT_BYTES_MAX));
    thresholds.insert("fsck_failures_max".to_string(), json!(0));
    thresholds.insert("q_diffs_max".to_string(), json!(0));
    thresholds
}

pub fn summarize(config: &Config, bin: &Path, session: &Session) -> Summary {
    let mut metrics = Map::new();
    generated_metrics(&mut metrics, config, &session.generated);
    session_metrics(&mut metrics, config, session);
    schedule_metrics(&mut metrics, session);
    linemap::metrics(&mut metrics, session);
    let mut verdict = Verdict {
        missed: Vec::new(),
        undecided: Vec::new(),
    };
    judge_shared(&mut verdict, session);
    let thresholds = if config.mode == Mode::Store {
        judge_store(&mut verdict, config, session, &metrics);
        store_thresholds(session)
    } else {
        history_metrics(&mut metrics, session);
        judge_history(&mut verdict, session);
        history_thresholds()
    };
    let (status, reason) = match (
        &session.incomplete,
        verdict.missed.is_empty(),
        verdict.undecided.is_empty(),
    ) {
        (Some(why), _, _) => (Status::CannotDecide, Some(format!("incomplete: {why}"))),
        (None, false, _) => (
            Status::Fail,
            Some(format!("thresholds missed: {}", verdict.missed.join("; "))),
        ),
        (None, true, false) => (
            Status::CannotDecide,
            Some(format!("undecided: {}", verdict.undecided.join("; "))),
        ),
        (None, true, true) => (Status::Pass, None),
    };
    Summary {
        rig: RIG.to_string(),
        status,
        reason,
        metrics,
        thresholds,
        sut: sut(config, Some(bin)),
        seed: Some(config.seed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::args::parse;
    use crate::store::git::Counts;
    use crate::store::session::{Check, GcSchedule, GitReport};
    use std::path::PathBuf;

    fn config(mode: Mode, line: &str) -> Config {
        let words: Vec<String> = line.split_whitespace().map(str::to_string).collect();
        parse(mode, &words).unwrap()
    }

    fn row(step: usize, commit_ms: f64, written: u64, fresh: u64, growth: i64) -> Row {
        Row {
            step,
            module: "m000".to_string(),
            kind: "extend",
            add_ms: 5.0,
            commit_ms,
            commit_cpu_ms: Some(commit_ms / 2.0),
            bytes_written: written,
            bytes_source: "proc-io-wchar",
            changed_bytes: written,
            new_object_bytes: fresh,
            growth_bytes: growth,
            tracked_bytes: 1000,
            packs: 1,
            objects: 10,
            linemap: linemap::Written::default(),
        }
    }

    fn generated() -> Generated {
        Generated {
            tree_sha256: "aa".repeat(32),
            final_tree_sha256: "bb".repeat(32),
            amendments_sha256: "cc".repeat(32),
            files: 14,
            bytes: 9000,
            covered_lines: 1750,
            covered_lines_final: 1800,
            sections: (3, 8),
        }
    }

    fn check(step: usize, q_diffs: usize, fsck: usize, packs: Option<usize>) -> Check {
        Check {
            step,
            q_diffs,
            fsck_failures: fsck,
            packs_after_gc: packs,
            q_sha256: "dd".repeat(32),
            linemap_present: 0,
            linemap_on_disk: 0,
        }
    }

    fn session(rows: Vec<Row>, checks: Vec<Check>) -> Session {
        Session {
            generated: generated(),
            commits: rows.len() + 1,
            rows,
            checks,
            populate_commit_ms: 100.0,
            populate_commit_cpu_ms: Some(90.0),
            populate_store_bytes: 400_000,
            populate_total_ms: 150.0,
            populate_new_bytes: 5000,
            git: None,
            schedule: GcSchedule {
                source: "sut",
                every: Some(100),
                base: Some(4),
                label: "shipped:every:100".to_string(),
            },
            incomplete: None,
            wall_seconds: 12.0,
            run_dir: PathBuf::from("run"),
            linemap: linemap::Totals::default(),
        }
    }

    fn flat_rows(count: usize, late_commit_ms: f64) -> Vec<Row> {
        (1..=count)
            .map(|step| {
                row(
                    step,
                    if step > count - 10 {
                        late_commit_ms
                    } else {
                        100.0
                    },
                    2000,
                    1500,
                    1500,
                )
            })
            .collect()
    }

    fn line_of(summary: &Summary) -> Value {
        serde_json::from_str(&summary.to_line()).unwrap()
    }

    #[test]
    fn flat_commit_cost_small_writes_and_clean_checks_pass() {
        let config = config(Mode::Store, "--napl /e/napl-4cda05c");
        let done = session(flat_rows(100, 100.0), vec![check(100, 0, 0, Some(1))]);
        let summary = summarize(&config, Path::new("/e/napl-4cda05c"), &done);
        assert_eq!(summary.status, Status::Pass);
        assert_eq!(summary.reason, None);
        let line = line_of(&summary);
        assert_eq!(line["rig"], "V-12");
        assert_eq!(line["sut"]["rev"], "4cda05c");
        assert_eq!(line["metrics"]["commit_p95_ratio"], 1.0);
        assert_eq!(line["thresholds"]["commit_p95_ratio_max"], 1.25);
        assert_eq!(line["seed"], 1);
    }

    #[test]
    fn every_line_names_the_gc_schedule_its_source_and_the_base_the_sut_reported() {
        let done = session(flat_rows(100, 100.0), vec![check(100, 0, 0, Some(1))]);
        let line = line_of(&summarize(
            &config(Mode::Store, ""),
            Path::new("napl"),
            &done,
        ));
        assert_eq!(line["metrics"]["gc_schedule_source"], "sut");
        assert_eq!(line["metrics"]["gc_base"], 4);
        assert_eq!(line["metrics"]["gc_every"], 100);
        assert_eq!(line["metrics"]["gc_schedule"], "shipped:every:100");
    }

    #[test]
    fn a_commit_cost_that_grows_with_the_store_misses_b03() {
        let config = config(Mode::Store, "");
        let done = session(flat_rows(100, 400.0), vec![check(100, 0, 0, Some(1))]);
        let summary = summarize(&config, Path::new("napl"), &done);
        assert_eq!(summary.status, Status::Fail);
        assert_eq!(line_of(&summary)["metrics"]["commit_p95_ratio"], 4.0);
        let reason = summary.reason.unwrap();
        assert!(reason.contains("B-03 commit p95 ratio 4"), "{reason}");
    }

    #[test]
    fn a_flat_wall_clock_cannot_hide_a_cpu_cost_that_grew_with_the_store() {
        let config = config(Mode::Store, "");
        let rows: Vec<Row> = (1..=100)
            .map(|step| {
                let mut found = row(step, 100.0, 2000, 1500, 1500);
                found.commit_cpu_ms = Some(if step > 90 { 500.0 } else { 50.0 });
                found
            })
            .collect();
        let summary = summarize(
            &config,
            Path::new("napl"),
            &session(rows, vec![check(100, 0, 0, Some(1))]),
        );
        assert_eq!(summary.status, Status::Fail);
        let line = line_of(&summary);
        assert_eq!(line["metrics"]["commit_p95_ratio"], 1.0);
        assert_eq!(line["metrics"]["commit_cpu_p95_ratio"], 10.0);
        let reason = summary.reason.unwrap();
        assert!(reason.contains("cpu Some(10.0)"), "{reason}");
    }

    #[test]
    fn writing_the_whole_store_for_a_small_change_misses_the_write_bound() {
        let config = config(Mode::Store, "");
        let mut rows = flat_rows(100, 100.0);
        rows[50] = row(51, 100.0, 5_000_000, 1500, 1500);
        let summary = summarize(
            &config,
            Path::new("napl"),
            &session(rows, vec![check(100, 0, 0, Some(1))]),
        );
        assert_eq!(summary.status, Status::Fail);
        assert!(summary
            .reason
            .unwrap()
            .contains("bytes written exceed 2x new-object bytes + 16 KiB in 1 of 100"));
    }

    #[test]
    fn in_tree_growth_past_32_kib_and_too_many_packs_miss_b04_and_c02() {
        let config = config(Mode::Store, "");
        let rows: Vec<Row> = (1..=100)
            .map(|step| row(step, 100.0, 2000, 1500, 40_000))
            .collect();
        let summary = summarize(
            &config,
            Path::new("napl"),
            &session(rows, vec![check(100, 0, 0, Some(9))]),
        );
        let reason = summary.reason.unwrap();
        assert!(
            reason.contains("B-04 in-tree growth p95 40000 bytes"),
            "{reason}"
        );
        assert!(
            reason.contains("C-02 9 packs after gc is above 8"),
            "{reason}"
        );
    }

    fn mapped(rows: Vec<Row>, bytes: u64) -> Vec<Row> {
        rows.into_iter()
            .map(|mut row| {
                row.linemap = linemap::Written {
                    objects: 1,
                    bytes,
                    lines: 100,
                };
                row
            })
            .collect()
    }

    #[test]
    fn line_map_bytes_count_toward_in_tree_growth_so_a_run_just_under_32_kib_can_miss_b04() {
        let config = config(Mode::Store, "");
        let rows = || {
            (1..=100)
                .map(|step| row(step, 100.0, 2000, 1500, 31_000))
                .collect::<Vec<Row>>()
        };
        let bare = summarize(
            &config,
            Path::new("napl"),
            &session(rows(), vec![check(100, 0, 0, Some(1))]),
        );
        assert_eq!(bare.status, Status::Pass);
        let with_maps = summarize(
            &config,
            Path::new("napl"),
            &session(mapped(rows(), 2000), vec![check(100, 0, 0, Some(1))]),
        );
        assert_eq!(with_maps.status, Status::Fail);
        assert!(with_maps
            .reason
            .unwrap()
            .contains("B-04 in-tree growth p95 33000 bytes"));
    }

    #[test]
    fn line_map_bytes_join_the_new_object_bytes_the_git_growth_factor_divides_by() {
        let config = config(Mode::History, "--amendments 50");
        let rows = |bytes| {
            mapped(
                (1..=50)
                    .map(|step| row(step, 100.0, 2000, 10_000, 1500))
                    .collect::<Vec<Row>>(),
                bytes,
            )
        };
        let bare = summarize(
            &config,
            Path::new("napl"),
            &with_git(session(rows(0), vec![check(50, 0, 0, None)]), 100, 1300),
        );
        let with_maps = summarize(
            &config,
            Path::new("napl"),
            &with_git(session(rows(2000), vec![check(50, 0, 0, None)]), 100, 1300),
        );
        assert_eq!(line_of(&bare)["metrics"]["new_object_bytes_total"], 500_000);
        assert_eq!(
            line_of(&with_maps)["metrics"]["new_object_bytes_total"],
            600_000
        );
        assert!(
            line_of(&with_maps)["metrics"]["git_growth_factor"].as_f64()
                < line_of(&bare)["metrics"]["git_growth_factor"].as_f64()
        );
    }

    #[test]
    fn an_fsck_failure_or_a_q_difference_is_a_failure_in_either_mode() {
        let store = summarize(
            &config(Mode::Store, ""),
            Path::new("napl"),
            &session(flat_rows(100, 100.0), vec![check(100, 1, 2, Some(1))]),
        );
        assert_eq!(store.status, Status::Fail);
        let reason = store.reason.unwrap();
        assert!(
            reason.contains("fsck reported 2 failures")
                && reason.contains("1 q document differences")
        );
    }

    #[test]
    fn an_fsck_that_read_fewer_line_maps_than_the_ledger_holds_fails_the_run() {
        let mut starved = check(100, 0, 0, Some(1));
        starved.linemap_present = 37;
        starved.linemap_on_disk = 0;
        let summary = summarize(
            &config(Mode::Store, ""),
            Path::new("napl"),
            &session(flat_rows(100, 100.0), vec![starved]),
        );
        assert_eq!(summary.status, Status::Fail);
        assert!(summary.reason.unwrap().contains(
            "fsck at step 100 found 0 line-map objects on disk where the ledger holds 37"
        ));
        let mut matched = check(100, 0, 0, Some(1));
        matched.linemap_present = 37;
        matched.linemap_on_disk = 37;
        let steady = summarize(
            &config(Mode::Store, ""),
            Path::new("napl"),
            &session(flat_rows(100, 100.0), vec![matched]),
        );
        assert!(!steady
            .reason
            .unwrap_or_default()
            .contains("line-map objects on disk"));
    }

    #[test]
    fn too_few_transitions_for_two_windows_is_cannot_decide_not_pass() {
        let config = config(Mode::Store, "--transitions 12");
        let summary = summarize(
            &config,
            Path::new("napl"),
            &session(flat_rows(12, 100.0), vec![check(12, 0, 0, Some(1))]),
        );
        assert_eq!(summary.status, Status::CannotDecide);
        assert!(summary
            .reason
            .unwrap()
            .contains("needs at least two windows"));
    }

    #[test]
    fn an_unmeasured_pack_count_is_cannot_decide() {
        let summary = summarize(
            &config(Mode::Store, ""),
            Path::new("napl"),
            &session(flat_rows(100, 100.0), vec![check(100, 0, 0, None)]),
        );
        assert_eq!(summary.status, Status::CannotDecide);
        assert!(summary
            .reason
            .unwrap()
            .contains("pack count after gc was never measured"));
    }

    #[test]
    fn a_time_boxed_run_is_cannot_decide_even_when_every_threshold_held() {
        let mut done = session(flat_rows(100, 100.0), vec![check(100, 0, 0, Some(1))]);
        done.incomplete = Some("time box of 60s reached after 40 of 100 transitions".to_string());
        let summary = summarize(&config(Mode::Store, ""), Path::new("napl"), &done);
        assert_eq!(summary.status, Status::CannotDecide);
        assert!(summary
            .reason
            .unwrap()
            .starts_with("incomplete: time box of 60s"));
    }

    fn with_git(mut done: Session, base_kib: u64, final_kib: u64) -> Session {
        done.git = Some(GitReport {
            base: Counts {
                size_pack_bytes: base_kib * 1024,
                size_loose_bytes: 0,
                packs: 1,
                objects: 100,
            },
            finish: Counts {
                size_pack_bytes: final_kib * 1024,
                size_loose_bytes: 0,
                packs: 1,
                objects: 400,
            },
            gc_runs: 2,
        });
        done
    }

    #[test]
    fn history_passes_inside_three_times_and_sixty_four_mib_and_fails_outside() {
        let config = config(Mode::History, "--amendments 50");
        let rows = || {
            (1..=50)
                .map(|step| row(step, 100.0, 2000, 10_000, 1500))
                .collect::<Vec<Row>>()
        };
        let ok = summarize(
            &config,
            Path::new("napl"),
            &with_git(session(rows(), vec![check(50, 0, 0, None)]), 100, 1300),
        );
        assert_eq!(ok.status, Status::Pass);
        let line = line_of(&ok);
        assert_eq!(line["metrics"]["git_growth_factor"], 2.458);
        assert_eq!(line["thresholds"]["git_growth_factor_max"], 3.0);
        assert_eq!(line["metrics"]["gc_schedule"], "shipped:every:100");
        let heavy = summarize(
            &config,
            Path::new("napl"),
            &with_git(session(rows(), vec![check(50, 0, 0, None)]), 100, 4000),
        );
        assert_eq!(heavy.status, Status::Fail);
        assert!(heavy.reason.unwrap().contains("B-13 size-pack grew"));
        let huge = summarize(
            &config,
            Path::new("napl"),
            &with_git(session(rows(), vec![check(50, 0, 0, None)]), 100, 70_000),
        );
        assert!(huge.reason.unwrap().contains("above 67108864"));
    }

    #[test]
    fn history_without_a_git_measurement_cannot_decide() {
        let config = config(Mode::History, "");
        let rows: Vec<Row> = (1..=50)
            .map(|step| row(step, 100.0, 2000, 10_000, 1500))
            .collect();
        let summary = summarize(
            &config,
            Path::new("napl"),
            &session(rows, vec![check(50, 0, 0, None)]),
        );
        assert_eq!(summary.status, Status::CannotDecide);
    }

    #[test]
    fn the_generate_only_and_absent_lines_are_cannot_decide_with_their_reasons() {
        let config = config(Mode::Store, "--seed 9");
        let only = generated_only(&config, &generated());
        assert_eq!(only.status, Status::CannotDecide);
        let line = line_of(&only);
        assert_eq!(line["metrics"]["tree_sha256"], "aa".repeat(32));
        assert_eq!(line["seed"], 9);
        let absent = cannot_decide(&config, None, "sut-absent");
        assert_eq!(absent.reason.as_deref(), Some("sut-absent"));
        assert_eq!(line_of(&absent)["sut"]["bin"], Value::Null);
    }

    #[test]
    fn every_line_is_one_line_with_the_documented_keys() {
        let summary = summarize(
            &config(Mode::Store, ""),
            Path::new("napl"),
            &session(flat_rows(100, 100.0), vec![check(100, 0, 0, Some(1))]),
        );
        let text = summary.to_line();
        assert!(!text.contains('\n'));
        let line = line_of(&summary);
        let mut keys: Vec<&str> = line
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "metrics",
                "reason",
                "rig",
                "seed",
                "status",
                "sut",
                "thresholds",
                "v"
            ]
        );
    }
}
