use super::args::{Config, Mode};
use super::fsx::{self, Tree};
use super::git::{Counts, Git};
use super::linemap::{self, Ledger};
use super::objects;
use super::runner::{Napl, Outcome};
use super::script::Script;
use serde_json::Value;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const SERIES_HEADER: &str = "step,module,kind,add_ms,commit_ms,commit_cpu_ms,bytes_written,bytes_source,changed_bytes,new_object_bytes,growth_bytes,tracked_bytes,packs,objects";

pub struct Row {
    pub step: usize,
    pub module: String,
    pub kind: &'static str,
    pub add_ms: f64,
    pub commit_ms: f64,
    pub commit_cpu_ms: Option<f64>,
    pub bytes_written: u64,
    pub bytes_source: &'static str,
    pub changed_bytes: u64,
    pub new_object_bytes: u64,
    pub growth_bytes: i64,
    pub tracked_bytes: u64,
    pub packs: usize,
    pub objects: usize,
    pub linemap: linemap::Written,
}

pub struct Check {
    pub step: usize,
    pub q_diffs: usize,
    pub fsck_failures: usize,
    pub packs_after_gc: Option<usize>,
    pub q_sha256: String,
    #[cfg_attr(not(feature = "proto-linemap-bench"), allow(dead_code))]
    pub linemap_present: usize,
    #[cfg_attr(not(feature = "proto-linemap-bench"), allow(dead_code))]
    pub linemap_on_disk: usize,
}

pub struct GcSchedule {
    pub source: &'static str,
    pub every: Option<usize>,
    pub base: Option<u64>,
    pub label: String,
}

pub struct GitReport {
    pub base: Counts,
    pub finish: Counts,
    pub gc_runs: usize,
}

pub struct Generated {
    pub tree_sha256: String,
    pub final_tree_sha256: String,
    pub amendments_sha256: String,
    pub files: usize,
    pub bytes: usize,
    pub covered_lines: usize,
    pub covered_lines_final: usize,
    pub sections: (usize, usize),
}

pub struct Session {
    pub generated: Generated,
    pub rows: Vec<Row>,
    pub checks: Vec<Check>,
    pub populate_commit_ms: f64,
    pub populate_commit_cpu_ms: Option<f64>,
    pub populate_total_ms: f64,
    pub populate_store_bytes: u64,
    pub populate_new_bytes: u64,
    pub commits: usize,
    pub git: Option<GitReport>,
    pub schedule: GcSchedule,
    pub incomplete: Option<String>,
    pub wall_seconds: f64,
    pub run_dir: PathBuf,
    #[cfg_attr(not(feature = "proto-linemap-bench"), allow(dead_code))]
    pub linemap: linemap::Totals,
}

fn progress(message: &str) {
    eprintln!("napl-bench: {message}");
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn must(outcome: Result<Outcome, String>, what: &str) -> Result<Outcome, String> {
    let outcome = outcome?;
    if outcome.ok() {
        Ok(outcome)
    } else {
        Err(outcome.failure(what))
    }
}

fn installed(outcome: &Outcome) -> Option<u64> {
    outcome.json()?.get("installed")?.as_u64()
}

fn q_digest(napl: &Napl) -> Result<String, String> {
    let outcome = must(napl.run(&["q", "-c", "."]), "napl q -c .")?;
    if outcome.stdout.is_empty() {
        return Err("napl q -c . printed nothing".to_string());
    }
    Ok(fsx::sha256_hex(&outcome.stdout))
}

fn fsck_failures(napl: &Napl) -> Result<usize, String> {
    let outcome = napl.run(&["fsck"])?;
    let findings = outcome.json().and_then(|document| {
        document
            .get("findings")
            .and_then(Value::as_array)
            .map(Vec::len)
    });
    Ok(match findings {
        Some(count) if outcome.ok() => count,
        Some(count) => count.max(1),
        None => 1,
    })
}

fn sut_schedule(napl: &Napl) -> Result<Option<(usize, u64)>, String> {
    let outcome = must(napl.run(&["gc"]), "napl gc (the schedule query)")?;
    let document = outcome.json().unwrap_or(Value::Null);
    let schedule = &document["schedule"];
    let every = schedule["gcEvery"]
        .as_u64()
        .and_then(|every| usize::try_from(every).ok())
        .filter(|every| *every > 0);
    Ok(every.zip(schedule["base"].as_u64()))
}

fn resolve_schedule(config: &Config, reported: Option<(usize, u64)>) -> Result<GcSchedule, String> {
    match (config.gc_from_sut, reported) {
        (true, Some((every, base))) => Ok(GcSchedule {
            source: "sut",
            every: Some(every),
            base: Some(base),
            label: format!("shipped:every:{every}"),
        }),
        (true, None) if config.mode == Mode::History => Err(
            "the SUT reported no gc schedule, so the shipped schedule is unknown".to_string(),
        ),
        (_, found) => Ok(GcSchedule {
            source: "bench",
            every: config.gc_every,
            base: found.map(|(_, base)| base),
            label: config.gc_label.clone(),
        }),
    }
}

fn open_run_dir(name: &str) -> Result<PathBuf, String> {
    let rigs = fsx::rigs_root();
    let dir = rigs.join(name);
    if dir.parent() != Some(rigs.as_path()) {
        return Err(format!(
            "run directory {} is not directly under {}",
            dir.display(),
            rigs.display()
        ));
    }
    if dir.exists() {
        fs::remove_dir_all(&dir)
            .map_err(|error| format!("cannot clear {}: {error}", dir.display()))?;
    }
    fs::create_dir_all(&dir)
        .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    Ok(dir)
}

fn describe(initial: &Tree, covered_lines: usize, script: &Script) -> Generated {
    Generated {
        tree_sha256: fsx::tree_digest(initial),
        final_tree_sha256: script.workspace_digest(),
        amendments_sha256: script.amendments_digest(),
        files: initial.len(),
        bytes: initial.values().map(Vec::len).sum(),
        covered_lines,
        covered_lines_final: script.covered_lines(),
        sections: script.section_counts(),
    }
}

pub fn generate_only(config: &Config) -> Result<(Generated, PathBuf), String> {
    let dir = open_run_dir(&config.name)?;
    let (mut script, initial) = Script::new(
        config.modules,
        config.covered_lines,
        config.steps,
        config.seed,
    );
    let covered_lines = script.covered_lines();
    fsx::write_tree(&dir, &initial).map_err(|error| error.to_string())?;
    while let Some(amendment) = script.advance() {
        fsx::write_tree(&dir, &amendment.files).map_err(|error| error.to_string())?;
    }
    Ok((describe(&initial, covered_lines, &script), dir))
}

struct Context<'a> {
    config: &'a Config,
    gc_every: Option<usize>,
    napl: Napl,
    store: PathBuf,
    napl_dir: PathBuf,
    git: Option<Git>,
    last: usize,
    ledger: Ledger,
}

impl Context<'_> {
    fn gc_due(&self, step: usize) -> bool {
        let scheduled = self
            .gc_every
            .is_some_and(|every| step.checked_rem(every) == Some(0));
        scheduled || (self.config.mode == Mode::Store && step == self.last)
    }

    fn checkpoint_due(&self, step: usize) -> bool {
        self.gc_due(step)
            || step.checked_rem(self.config.checkpoint_every) == Some(0)
            || step == self.last
    }

    fn checkpoint(&self, step: usize, gc: bool, gc_runs: &mut usize) -> Result<Check, String> {
        let first = q_digest(&self.napl)?;
        let second = q_digest(&self.napl)?;
        let mut q_diffs = usize::from(first != second);
        let mut packs_after_gc = None;
        if gc {
            must(self.napl.run(&["gc", "--apply"]), "napl gc --apply")?;
            *gc_runs += 1;
            packs_after_gc = Some(objects::pack_count(&self.store)?);
            q_diffs += usize::from(q_digest(&self.napl)? != first);
            if let Some(git) = &self.git {
                git.commit_napl(u64::try_from(step).unwrap_or(0), &format!("gc-{step}"))?;
            }
        }
        let restored = self.ledger.materialize()?;
        let linemap_present = restored.present;
        if linemap_present > 0 {
            q_diffs += usize::from(q_digest(&self.napl)? != first);
        }
        let (failures, linemap_on_disk) = self.fsck_after_scan()?;
        self.ledger.withdraw(restored)?;
        progress(&format!(
            "checkpoint step {step}: q diffs {q_diffs}, fsck failures {failures}, line maps held {linemap_present}, line maps on disk at fsck {linemap_on_disk}, packs after gc {packs_after_gc:?}"
        ));
        Ok(Check {
            step,
            q_diffs,
            fsck_failures: failures,
            packs_after_gc,
            q_sha256: first,
            linemap_present,
            linemap_on_disk,
        })
    }

    fn fsck_after_scan(&self) -> Result<(usize, usize), String> {
        let on_disk = self.ledger.on_disk()?;
        Ok((fsck_failures(&self.napl)?, on_disk))
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn series_header() -> String {
    format!("{SERIES_HEADER}{}", linemap::HEADER_TAIL)
}

fn write_row(file: &mut File, row: &Row) -> Result<(), String> {
    writeln!(
        file,
        "{},{},{},{:.3},{:.3},{},{},{},{},{},{},{},{},{}{}",
        row.step,
        row.module,
        row.kind,
        row.add_ms,
        row.commit_ms,
        row.commit_cpu_ms
            .map_or(String::new(), |cpu| format!("{cpu:.0}")),
        row.bytes_written,
        row.bytes_source,
        row.changed_bytes,
        row.new_object_bytes,
        row.growth_bytes,
        row.tracked_bytes,
        row.packs,
        row.objects,
        linemap::columns(&row.linemap)
    )
    .and_then(|()| file.flush())
    .map_err(|error| format!("cannot write the series file: {error}"))
}

pub fn run(config: &Config, bin: &Path) -> Result<Session, String> {
    let started = Instant::now();
    let dir = open_run_dir(&config.name)?;
    let ws = dir.join("ws");
    let (mut script, initial) = Script::new(
        config.modules,
        config.covered_lines,
        config.steps,
        config.seed,
    );
    let covered_lines = script.covered_lines();
    fsx::write_tree(&dir, &initial).map_err(|error| error.to_string())?;
    let timeout = Duration::from_secs(config.command_timeout);
    let mut context = Context {
        config,
        gc_every: config.gc_every,
        napl: Napl::new(bin, &ws, timeout),
        store: ws.join(".napl").join("store"),
        napl_dir: ws.join(".napl"),
        git: if config.mode == Mode::History {
            Some(Git::init(&ws)?)
        } else {
            None
        },
        last: config.steps,
        ledger: Ledger::new(&ws.join(".napl").join("store")),
    };
    fs::create_dir_all(ws.join(".napl"))
        .map_err(|error| format!("cannot create the .napl marker: {error}"))?;
    let rooted = must(context.napl.run(&["init"]), "napl init")?;
    let resolved = rooted.json().and_then(|document| {
        document
            .get("workspaceRoot")
            .and_then(Value::as_str)
            .map(PathBuf::from)
    });
    if resolved.as_deref() != Some(ws.as_path()) {
        return Err(format!(
            "the scratch workspace {} resolved to {resolved:?}, so napl would work outside it",
            ws.display()
        ));
    }
    let schedule = resolve_schedule(config, sut_schedule(&context.napl)?)?;
    context.gc_every = schedule.every;
    progress(&format!(
        "gc schedule {} from {}, base {:?}",
        schedule.label, schedule.source, schedule.base
    ));
    let series = dir.join("series.csv");
    let mut series_file =
        File::create(&series).map_err(|error| format!("cannot create the series file: {error}"))?;
    writeln!(series_file, "{}", series_header()).map_err(|error| error.to_string())?;

    let populate_started = Instant::now();
    for name in script.module_names() {
        let map = path_text(&dir.join("attr").join(format!("{name}.yaml")));
        must(
            context
                .napl
                .run(&["add", "--module", &name, "--attribution", &map]),
            "napl add (population)",
        )?;
    }
    let commit = must(context.napl.run(&["commit"]), "napl commit (population)")?;
    let populate_commit_ms = ms(commit.elapsed);
    let populate_commit_cpu_ms = commit.cpu_ms;
    let populate_total_ms = ms(populate_started.elapsed());
    if installed(&commit) != u64::try_from(config.modules).ok() {
        return Err(format!(
            "the population commit installed {:?} of {} modules",
            installed(&commit),
            config.modules
        ));
    }
    let mut sizes = objects::object_sizes(&context.store)?;
    let populate_new_bytes = objects::new_object_bytes(&objects::Sizes::new(), &sizes);
    let mut gc_runs = 0usize;
    let mut git_base = None;
    if let Some(git) = &context.git {
        git.commit_napl(0, "population")?;
        git.gc_aggressive(0)?;
        git_base = Some(git.counts()?);
    }
    progress(&format!(
        "populated {} modules ({} covered lines) in {:.0} ms, commit {:.0} ms, {} object bytes",
        config.modules,
        script.covered_lines(),
        populate_total_ms,
        populate_commit_ms,
        populate_new_bytes
    ));

    let mut rows: Vec<Row> = Vec::with_capacity(config.steps);
    let mut checks: Vec<Check> = Vec::new();
    let mut incomplete = None;
    let mut stamps = fsx::stamps(&context.napl_dir).map_err(|error| error.to_string())?;
    let populate_store_bytes = fsx::tracked_bytes(&stamps);
    let populate_linemap = context.ledger.record(&initial)?;
    while let Some(amendment) = script.advance() {
        if config
            .max_seconds
            .is_some_and(|limit| started.elapsed().as_secs() >= limit)
        {
            incomplete = Some(format!(
                "time box of {}s reached after {} of {} transitions",
                config.max_seconds.unwrap_or(0),
                rows.len(),
                config.steps
            ));
            break;
        }
        fsx::write_tree(&dir, &amendment.files).map_err(|error| error.to_string())?;
        let map = path_text(&dir.join(super::generate::map_path(amendment.step)));
        let mut add_args = vec!["add", "--module", amendment.module.as_str()];
        if amendment.kind.needs_affirmation() {
            add_args.extend(["--attribution", map.as_str()]);
        }
        let add = must(
            context.napl.run(&add_args),
            &format!("napl add at step {}", amendment.step),
        )?;
        let tracked_before = fsx::tracked_bytes(&stamps);
        let commit = must(
            context.napl.run(&["commit"]),
            &format!("napl commit at step {}", amendment.step),
        )?;
        if installed(&commit) != Some(1) {
            return Err(format!(
                "step {} installed {:?} records instead of 1",
                amendment.step,
                installed(&commit)
            ));
        }
        let after_sizes = objects::object_sizes(&context.store)?;
        let after_stamps = fsx::stamps(&context.napl_dir).map_err(|error| error.to_string())?;
        let changed = fsx::changed_bytes(&stamps, &after_stamps);
        let tracked_after = fsx::tracked_bytes(&after_stamps);
        let linemap = context.ledger.record(&amendment.files)?;
        let polled = commit.wchar.unwrap_or(0);
        let (bytes_written, bytes_source) = if polled >= changed {
            (polled, "proc-io-wchar")
        } else {
            (changed, "changed-files")
        };
        let row = Row {
            step: amendment.step,
            module: amendment.module.clone(),
            kind: amendment.kind.label(),
            add_ms: ms(add.elapsed),
            commit_ms: ms(commit.elapsed),
            commit_cpu_ms: commit.cpu_ms,
            bytes_written,
            bytes_source,
            changed_bytes: changed,
            new_object_bytes: objects::new_object_bytes(&sizes, &after_sizes),
            growth_bytes: i64::try_from(tracked_after).unwrap_or(0)
                - i64::try_from(tracked_before).unwrap_or(0),
            tracked_bytes: tracked_after,
            packs: objects::pack_count(&context.store)?,
            objects: after_sizes.len(),
            linemap,
        };
        write_row(&mut series_file, &row)?;
        progress(&format!(
            "step {}/{} {} {} add {:.0} ms commit {:.0} ms cpu {:?} wrote {} new {} store {}",
            row.step,
            config.steps,
            row.module,
            row.kind,
            row.add_ms,
            row.commit_ms,
            row.commit_cpu_ms.map(f64::round),
            row.bytes_written,
            row.new_object_bytes,
            row.tracked_bytes
        ));
        sizes = after_sizes;
        stamps = after_stamps;
        let step = row.step;
        rows.push(row);
        if let Some(git) = &context.git {
            git.commit_napl(u64::try_from(step).unwrap_or(0), &format!("a{step}"))?;
        }
        if context.checkpoint_due(step) {
            let gc = context.gc_due(step);
            checks.push(context.checkpoint(step, gc, &mut gc_runs)?);
            sizes = objects::object_sizes(&context.store)?;
            stamps = fsx::stamps(&context.napl_dir).map_err(|error| error.to_string())?;
        }
    }
    if let Some(last) = rows.last() {
        if checks.last().map(|check| check.step) != Some(last.step) {
            let step = last.step;
            checks.push(context.checkpoint(step, config.mode == Mode::Store, &mut gc_runs)?);
        }
    }
    let git = match (&context.git, git_base) {
        (Some(git), Some(base)) => {
            git.gc_aggressive(u64::try_from(config.steps + 1).unwrap_or(0))?;
            Some(GitReport {
                base,
                finish: git.counts()?,
                gc_runs,
            })
        }
        _ => None,
    };
    Ok(Session {
        generated: describe(&initial, covered_lines, &script),
        commits: rows.len() + 1,
        rows,
        checks,
        populate_commit_ms,
        populate_commit_cpu_ms,
        populate_total_ms,
        populate_store_bytes,
        populate_new_bytes,
        git,
        schedule,
        incomplete,
        wall_seconds: started.elapsed().as_secs_f64(),
        run_dir: dir,
        linemap: context.ledger.totals(populate_linemap),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::args::{parse, Mode};

    fn config(line: &str, mode: Mode) -> Config {
        let words: Vec<String> = line.split_whitespace().map(str::to_string).collect();
        parse(mode, &words).unwrap()
    }

    #[test]
    fn the_run_directory_is_always_a_direct_child_of_the_rig_root_and_is_cleared_first() {
        let name = format!("unit-session-{}", std::process::id());
        let dir = open_run_dir(&name).unwrap();
        assert_eq!(dir.parent(), Some(fsx::rigs_root().as_path()));
        fs::write(dir.join("stale"), "x").unwrap();
        let again = open_run_dir(&name).unwrap();
        assert!(!again.join("stale").exists());
        fs::remove_dir_all(&again).unwrap();
        assert!(open_run_dir("a/b").is_err());
    }

    #[test]
    fn generate_only_writes_the_initial_tree_then_every_amendment_under_the_rig_root() {
        let name = format!("unit-generate-{}", std::process::id());
        let line =
            format!("--modules 3 --covered-lines 450 --transitions 12 --seed 4 --name {name}");
        let (generated, dir) = generate_only(&config(&line, Mode::Store)).unwrap();
        assert!(dir.starts_with(fsx::rigs_root()));
        assert!(dir.join("ws/m000/m000.napl").is_file());
        assert!(dir.join("attr/m002.yaml").is_file());
        assert!(fs::read_dir(dir.join("attr")).unwrap().count() > 3);
        assert_eq!(generated.covered_lines, 450);
        assert!(generated.covered_lines_final >= 450);
        assert_ne!(generated.tree_sha256, generated.final_tree_sha256);
        assert_eq!(generated.files, 14);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn two_generate_only_runs_with_one_seed_agree_on_every_digest_and_on_disk() {
        let first_name = format!("unit-det-a-{}", std::process::id());
        let second_name = format!("unit-det-b-{}", std::process::id());
        let (first, first_dir) = generate_only(&config(
            &format!("--modules 4 --transitions 30 --seed 8 --name {first_name}"),
            Mode::Store,
        ))
        .unwrap();
        let (second, second_dir) = generate_only(&config(
            &format!("--modules 4 --transitions 30 --seed 8 --name {second_name}"),
            Mode::Store,
        ))
        .unwrap();
        assert_eq!(first.tree_sha256, second.tree_sha256);
        assert_eq!(first.final_tree_sha256, second.final_tree_sha256);
        assert_eq!(first.amendments_sha256, second.amendments_sha256);
        let code = |dir: &Path| fs::read(dir.join("ws/m001/src/m001.rs")).unwrap();
        assert_eq!(code(&first_dir), code(&second_dir));
        fs::remove_dir_all(&first_dir).unwrap();
        fs::remove_dir_all(&second_dir).unwrap();
    }

    #[test]
    fn the_series_header_names_every_column_a_row_writes() {
        let row = Row {
            step: 1,
            module: "m000".to_string(),
            kind: "extend",
            add_ms: 1.5,
            commit_ms: 2.5,
            commit_cpu_ms: Some(2300.0),
            bytes_written: 3,
            bytes_source: "proc-io-wchar",
            changed_bytes: 4,
            new_object_bytes: 5,
            growth_bytes: -6,
            tracked_bytes: 7,
            packs: 8,
            objects: 9,
            linemap: linemap::Written::default(),
        };
        let path = fsx::rigs_root().join(format!("unit-series-{}.csv", std::process::id()));
        fs::create_dir_all(fsx::rigs_root()).unwrap();
        let mut file = File::create(&path).unwrap();
        write_row(&mut file, &row).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let tail = linemap::columns(&row.linemap);
        assert_eq!(
            text,
            format!("1,m000,extend,1.500,2.500,2300,3,proc-io-wchar,4,5,-6,7,8,9{tail}\n")
        );
        assert_eq!(
            series_header().split(',').count(),
            text.trim_end().split(',').count()
        );
        fs::remove_file(&path).unwrap();
    }

    fn context(config: &Config) -> Context<'_> {
        Context {
            config,
            gc_every: config.gc_every,
            napl: Napl::new(Path::new("napl"), Path::new("."), Duration::from_secs(1)),
            store: PathBuf::new(),
            napl_dir: PathBuf::new(),
            git: None,
            last: config.steps,
            ledger: Ledger::new(Path::new(".")),
        }
    }

    #[test]
    fn a_reported_schedule_wins_and_a_silent_sut_leaves_history_undecidable() {
        let shipped = config("--amendments 250", Mode::History);
        let found = resolve_schedule(&shipped, Some((50, 3))).unwrap();
        assert_eq!((found.source, found.every, found.base), ("sut", Some(50), Some(3)));
        assert_eq!(found.label, "shipped:every:50");
        assert!(resolve_schedule(&shipped, None).is_err());
        let store = config("--transitions 250 --checkpoint-every 100", Mode::Store);
        let fallback = resolve_schedule(&store, None).unwrap();
        assert_eq!((fallback.source, fallback.every, fallback.base), ("bench", Some(100), None));
        let fixed = config("--amendments 250 --gc-schedule every:25", Mode::History);
        let kept = resolve_schedule(&fixed, Some((50, 3))).unwrap();
        assert_eq!((kept.source, kept.every, kept.base), ("bench", Some(25), Some(3)));
    }

    #[test]
    fn gc_and_checkpoints_follow_the_mode_and_the_schedule() {
        let store = config("--transitions 250 --checkpoint-every 100", Mode::Store);
        let on_store = context(&store);
        assert!(on_store.gc_due(100) && on_store.gc_due(200) && on_store.gc_due(250));
        assert!(!on_store.gc_due(150));
        let history = config("--amendments 250 --gc-schedule every:100", Mode::History);
        let on_history = context(&history);
        assert!(on_history.gc_due(100));
        assert!(!on_history.gc_due(250));
        assert!(on_history.checkpoint_due(250));
        assert!(!on_history.checkpoint_due(150));
        let never = config("--amendments 250 --gc-schedule never", Mode::History);
        let on_never = context(&never);
        assert!(!on_never.gc_due(100));
        assert!(on_never.checkpoint_due(250));
    }

    #[cfg(all(unix, feature = "proto-linemap-bench"))]
    const SWEEPING_SUT: &str = r#"#!/bin/sh
objects=.napl/store/objects
case "$1" in
  gc) find "$objects" -type f -delete 2>/dev/null; printf '{}' ;;
  fsck)
    hits=$(grep -rl 'napl-store line-map' "$objects" 2>/dev/null | wc -l)
    if [ "$hits" -gt 0 ]; then printf '{"findings":[{"kind":"line-map-read"}]}'; exit 1; fi
    printf '{"findings":[]}' ;;
  *) printf '{"ok":true}' ;;
esac
"#;

    #[cfg(all(unix, feature = "proto-linemap-bench"))]
    #[test]
    fn a_checkpoint_runs_fsck_only_after_the_swept_line_maps_are_back_on_disk() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fsx::rigs_root().join(format!("unit-checkpoint-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ws = dir.join("ws");
        fs::create_dir_all(ws.join(".napl").join("store")).unwrap();
        let sut = dir.join("sweeping-sut.sh");
        fs::write(&sut, SWEEPING_SUT).unwrap();
        fs::set_permissions(&sut, fs::Permissions::from_mode(0o755)).unwrap();
        let settings = config("--transitions 5", Mode::Store);
        let store = ws.join(".napl").join("store");
        let mut context = Context {
            config: &settings,
            gc_every: None,
            napl: Napl::new(&sut, &ws, Duration::from_secs(30)),
            store: store.clone(),
            napl_dir: ws.join(".napl"),
            git: None,
            last: settings.steps,
            ledger: Ledger::new(&store),
        };
        let mut tree = Tree::new();
        for module in 0..3 {
            let source: String = (0..12)
                .map(|line| format!("pub const C_{module}_{line}: u32 = {line};\n"))
                .collect();
            tree.insert(format!("ws/m00{module}/src/m00{module}.rs"), source.into_bytes());
        }
        context.ledger.record(&tree).unwrap();
        assert_eq!(context.ledger.on_disk().unwrap(), 3);
        let mut gc_runs = 0;
        let check = context.checkpoint(5, true, &mut gc_runs).unwrap();
        assert_eq!(gc_runs, 1);
        assert_eq!(check.linemap_present, 3);
        assert_eq!(check.linemap_on_disk, 3);
        assert!(check.fsck_failures >= 1);
        assert_eq!(context.ledger.on_disk().unwrap(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }
}
