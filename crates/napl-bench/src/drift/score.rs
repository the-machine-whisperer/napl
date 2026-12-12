use crate::drift::anchor::{rate, Anchor, Range, Tally};
use crate::drift::args::Options;
use crate::drift::bars::{
    count_at_least, decide, rate_at_least, value_at_most, Judged, Outcome, Plan, Verdict,
};
use crate::drift::corpus::{self, Case, Corpus, Counts, Kind, PINNED};
use crate::drift::git::{self, Facts};
use crate::drift::part::Part;
use crate::drift::sut::{self, Answer, Failure, Reanchorer};
use crate::summary::Status;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const SINGLE_PRECISION: Plan = Plan { k: 2361, n: 2500 };
const SINGLE_RECALL: Plan = Plan { k: 2231, n: 2500 };
const CHAIN_RECALL: Plan = Plan { k: 415, n: 500 };
const FORMAT_RETENTION: Plan = Plan { k: 486, n: 500 };
const UNCOVERED_PRECISION: Plan = Plan { k: 888, n: 1000 };
const LINE_MAP_BYTES_P95_MAX: u64 = 32 * 1024;
const BYTES_PER_LINE: u64 = 4;

struct Report {
    key: String,
    correct: bool,
}

struct SideCase {
    reports: Vec<Report>,
    truth_lines: u64,
    found_lines: u64,
    storage: u64,
}

#[derive(Default)]
struct GitSide {
    commits: u64,
    reports: Vec<Report>,
    truth_lines: u64,
    found_lines: u64,
    storage: Vec<u64>,
}

struct GitScore {
    commits: u64,
    reports: u64,
    sampled: u64,
    correct: u64,
    truth_lines: u64,
    found_lines: u64,
    storage_p95: Option<u64>,
    storage_max: u64,
}

#[derive(Default)]
struct Measured {
    single: Tally,
    chain: Tally,
    format: Tally,
    format_n: u64,
    side: Option<GitSide>,
}

enum Stop {
    Absent(String),
    Broken(String),
    Infra(String),
}

struct Context<'a> {
    corpus: &'a Corpus,
    reanchorer: &'a Reanchorer,
    clones: Option<&'a Path>,
    work: PathBuf,
}

impl Context<'_> {
    fn clone_of(&self, repo: &str) -> Option<PathBuf> {
        self.clones.map(|dir| dir.join(format!("{repo}.git")))
    }
}

fn truth_anchor(corpus: &Corpus, claim_id: &str) -> Anchor {
    corpus.truth.get(claim_id).cloned().unwrap_or(Anchor::Lost)
}

fn open_lines(corpus: &Corpus, case: &Case, facts: &Facts) -> BTreeMap<String, BTreeSet<usize>> {
    let mut open = BTreeMap::new();
    for (file, changed) in &facts.changed {
        let mut lines: BTreeSet<usize> = changed.clone();
        for claim in &case.claims {
            if let Anchor::Moved(range) = truth_anchor(corpus, &claim.id) {
                if range.file == *file {
                    lines.retain(|line| *line < range.start || *line > range.end);
                }
            }
        }
        if !lines.is_empty() {
            open.insert(file.clone(), lines);
        }
    }
    open
}

fn runs_of(file: &str, lines: &BTreeSet<usize>) -> Vec<Range> {
    let mut runs: Vec<Range> = Vec::new();
    for line in lines {
        match runs.last_mut() {
            Some(last) if last.end + 1 == *line => last.end = *line,
            _ => runs.push(Range {
                file: file.to_string(),
                start: *line,
                end: *line,
            }),
        }
    }
    runs
}

fn oracle_reports(open: &BTreeMap<String, BTreeSet<usize>>) -> Vec<Range> {
    open.iter()
        .flat_map(|(file, lines)| runs_of(file, lines))
        .collect()
}

fn is_open(open: &BTreeMap<String, BTreeSet<usize>>, range: &Range) -> bool {
    let inside = open
        .get(&range.file)
        .map_or(0, |lines| lines.range(range.start..=range.end).count());
    inside == range.end - range.start + 1
}

fn side_case(corpus: &Corpus, case: &Case, facts: &Facts, answer: &Answer) -> SideCase {
    let open = open_lines(corpus, case, facts);
    let reports = answer
        .uncovered
        .iter()
        .map(|range| Report {
            key: format!("{}:{}:{}-{}", case.id, range.file, range.start, range.end),
            correct: is_open(&open, range),
        })
        .collect();
    let truth_lines = open.values().map(|lines| lines.len() as u64).sum();
    let found_lines = open
        .iter()
        .map(|(file, lines)| {
            lines
                .iter()
                .filter(|line| {
                    answer.uncovered.iter().any(|range| {
                        range.file == *file && range.start <= **line && **line <= range.end
                    })
                })
                .count() as u64
        })
        .sum();
    let storage = BYTES_PER_LINE
        * facts
            .covered
            .values()
            .map(|lines| *lines as u64)
            .sum::<u64>();
    SideCase {
        reports,
        truth_lines,
        found_lines,
        storage,
    }
}

fn answer_for(ctx: &Context, case: &Case, facts: Option<&Facts>) -> Result<Answer, Stop> {
    match ctx.reanchorer {
        Reanchorer::Oracle => Ok(Answer {
            anchors: case
                .claims
                .iter()
                .map(|claim| (claim.id.clone(), truth_anchor(ctx.corpus, &claim.id)))
                .collect(),
            uncovered: facts
                .map(|facts| oracle_reports(&open_lines(ctx.corpus, case, facts)))
                .unwrap_or_default(),
        }),
        Reanchorer::Null => Ok(Answer::default()),
        Reanchorer::External(command) => {
            let clone = ctx
                .clone_of(&case.repo)
                .ok_or_else(|| Stop::Infra("no clones to read the trees from".to_string()))?;
            let root = ctx.work.join(&case.id);
            let trees = git::materialise(&clone, case, &root);
            let answer = trees.map_err(Stop::Infra).and_then(|(before, after)| {
                sut::ask(command, case, &sut::request(case, &before, &after)).map_err(|failure| {
                    match failure {
                        Failure::Absent(message) => Stop::Absent(message),
                        Failure::Broken(message) => Stop::Broken(message),
                    }
                })
            });
            let _ = fs::remove_dir_all(&root);
            answer
        }
    }
}

fn process(ctx: &Context, case: &Case) -> Result<(Answer, Option<SideCase>), Stop> {
    let facts = match (ctx.clone_of(&case.repo), case.kind) {
        (Some(clone), Kind::Commit) => Some(git::facts(&clone, case).map_err(Stop::Infra)?),
        _ => None,
    };
    let answer = answer_for(ctx, case, facts.as_ref())?;
    let side = facts.map(|facts| side_case(ctx.corpus, case, &facts, &answer));
    Ok((answer, side))
}

impl Measured {
    fn new(with_git: bool) -> Measured {
        Measured {
            side: with_git.then(GitSide::default),
            ..Measured::default()
        }
    }

    fn absorb(&mut self, corpus: &Corpus, case: &Case, answer: &Answer, side: Option<SideCase>) {
        for claim in &case.claims {
            let truth = truth_anchor(corpus, &claim.id);
            let given = answer
                .anchors
                .get(&claim.id)
                .cloned()
                .unwrap_or(Anchor::Lost);
            match case.kind {
                Kind::Chain => self.chain.add(&truth, &given),
                Kind::Commit => {
                    self.single.add(&truth, &given);
                    if case.format_only {
                        self.format.add(&truth, &given);
                        self.format_n += 1;
                    }
                }
            }
        }
        if let (Some(total), Some(side)) = (self.side.as_mut(), side) {
            total.commits += 1;
            total.reports.extend(side.reports);
            total.truth_lines += side.truth_lines;
            total.found_lines += side.found_lines;
            total.storage.push(side.storage);
        }
    }
}

fn draw(seed: u64, key: &str) -> u64 {
    let digest = Sha256::digest(format!("{seed}:{key}").as_bytes());
    digest[..6]
        .iter()
        .fold(0u64, |acc, byte| (acc << 8) | u64::from(*byte))
}

fn nearest_rank_95(sorted: &[u64]) -> Option<u64> {
    let rank = (95 * sorted.len()).div_ceil(100);
    rank.checked_sub(1)
        .and_then(|index| sorted.get(index))
        .copied()
}

fn git_score(side: GitSide, seed: u64) -> GitScore {
    let reports = side.reports.len() as u64;
    let mut sample = side.reports;
    sample.sort_by_cached_key(|report| (draw(seed, &report.key), report.key.clone()));
    sample.truncate(UNCOVERED_PRECISION.n as usize);
    let mut storage = side.storage;
    storage.sort_unstable();
    GitScore {
        commits: side.commits,
        reports,
        sampled: sample.len() as u64,
        correct: sample.iter().filter(|report| report.correct).count() as u64,
        truth_lines: side.truth_lines,
        found_lines: side.found_lines,
        storage_p95: nearest_rank_95(&storage),
        storage_max: storage.last().copied().unwrap_or(0),
    }
}

fn undecided_without_clones(name: &str) -> Verdict {
    Verdict::Undecided(
        "clones-absent",
        format!("{name}: no clones to measure it with"),
    )
}

fn verdicts(measured: &Measured, git: Option<&GitScore>) -> Vec<Judged> {
    let uncovered = match git {
        Some(score) => count_at_least(
            "uncovered_precision",
            score.correct,
            score.sampled,
            UNCOVERED_PRECISION,
        ),
        None => undecided_without_clones("uncovered_precision"),
    };
    let line_map = match git {
        Some(GitScore {
            storage_p95: Some(bytes),
            ..
        }) => value_at_most("line_map_bytes_p95", *bytes, LINE_MAP_BYTES_P95_MAX),
        Some(_) => Verdict::Undecided(
            "n-mismatch",
            "line_map_bytes_p95: no commit was measured".to_string(),
        ),
        None => undecided_without_clones("line_map_bytes_p95"),
    };
    vec![
        Judged {
            name: "single_precision",
            verdict: rate_at_least(
                "single_precision",
                measured.single.tp,
                measured.single.anchored,
                SINGLE_PRECISION,
            ),
        },
        Judged {
            name: "single_recall",
            verdict: rate_at_least(
                "single_recall",
                measured.single.tp,
                measured.single.survivors,
                SINGLE_RECALL,
            ),
        },
        Judged {
            name: "chain_recall",
            verdict: rate_at_least(
                "chain_recall",
                measured.chain.tp,
                measured.chain.survivors,
                CHAIN_RECALL,
            ),
        },
        Judged {
            name: "format_retention",
            verdict: rate_at_least(
                "format_retention",
                measured.format.tp,
                measured.format.survivors,
                FORMAT_RETENTION,
            ),
        },
        Judged {
            name: "uncovered_precision",
            verdict: uncovered,
        },
        Judged {
            name: "line_map_bytes_p95",
            verdict: line_map,
        },
    ]
}

fn thresholds_json() -> Value {
    json!({
        "single_precision": SINGLE_PRECISION.to_json(),
        "single_recall": SINGLE_RECALL.to_json(),
        "chain_recall": CHAIN_RECALL.to_json(),
        "format_retention": FORMAT_RETENTION.to_json(),
        "uncovered_precision": UNCOVERED_PRECISION.to_json(),
        "line_map_bytes_p95": {"max": LINE_MAP_BYTES_P95_MAX},
    })
}

fn git_json(git: Option<&GitScore>) -> (Value, Value) {
    match git {
        None => (Value::Null, Value::Null),
        Some(score) => (
            json!({
                "commits": score.commits,
                "reports": score.reports,
                "sampled": score.sampled,
                "correct": score.correct,
                "precision": rate(score.correct, score.sampled),
                "truth_lines": score.truth_lines,
                "found_lines": score.found_lines,
                "recall": rate(score.found_lines, score.truth_lines),
            }),
            json!({
                "commits": score.commits,
                "model_bytes_per_line": BYTES_PER_LINE,
                "bytes_p95": score.storage_p95,
                "bytes_max": score.storage_max,
            }),
        ),
    }
}

fn metrics_json(
    counts: Counts,
    measured: &Measured,
    git: Option<&GitScore>,
    clones_dir: &Path,
    have: bool,
) -> Value {
    let (uncovered, line_map) = git_json(git);
    json!({
        "corpus": counts.to_json(),
        "single_commit": measured.single.to_json(counts.single_claims),
        "chain": measured.chain.to_json(counts.chain_claims),
        "format_only": {
            "claims": measured.format_n,
            "survivors": measured.format.survivors,
            "kept": measured.format.tp,
            "retention": rate(measured.format.tp, measured.format.survivors),
        },
        "uncovered_change": uncovered,
        "line_map": line_map,
        "clones": {"dir": clones_dir.display().to_string(), "present": have},
    })
}

fn judged_part(
    reanchorer: &Reanchorer,
    mut metrics: Value,
    outcome: Outcome,
    thresholds: Value,
) -> Part {
    if let Some(map) = metrics.as_object_mut() {
        map.insert("bars".to_string(), outcome.bars);
        map.insert("undecided".to_string(), json!(outcome.undecided));
    }
    Part {
        name: "s05",
        status: outcome.status,
        reason: outcome.reason,
        metrics,
        thresholds,
        bin: reanchorer.program(),
    }
}

fn finish(
    reanchorer: &Reanchorer,
    mut measured: Measured,
    counts: Counts,
    seed: u64,
    clones_dir: &Path,
) -> Part {
    let have = measured.side.is_some();
    let git = measured.side.take().map(|side| git_score(side, seed));
    let metrics = metrics_json(counts, &measured, git.as_ref(), clones_dir, have);
    if counts != PINNED {
        let mut shown = metrics;
        if let Some(map) = shown.as_object_mut() {
            map.insert("pinned".to_string(), PINNED.to_json());
            map.insert(
                "undecided".to_string(),
                json!(["the corpus counts differ from the counts pinned in Z-6, so no planning count is applied"]),
            );
        }
        return Part {
            name: "s05",
            status: Status::CannotDecide,
            reason: Some("n-mismatch".to_string()),
            metrics: shown,
            thresholds: Value::Object(Map::new()),
            bin: reanchorer.program(),
        };
    }
    let outcome = decide(&verdicts(&measured, git.as_ref()));
    judged_part(reanchorer, metrics, outcome, thresholds_json())
}

fn stopped(reanchorer: &Reanchorer, stop: Stop) -> Part {
    let (reason, detail) = match stop {
        Stop::Absent(detail) => ("sut-absent".to_string(), detail),
        Stop::Broken(detail) => (format!("sut-error: {detail}"), detail),
        Stop::Infra(detail) => (format!("infra: {detail}"), detail),
    };
    let mut part = Part::cannot_decide("s05", &reason, json!({"detail": detail}));
    part.bin = reanchorer.program();
    part
}

fn clones_present(corpus: &Corpus, dir: &Path) -> bool {
    let repos = corpus.repos();
    !repos.is_empty()
        && repos
            .iter()
            .all(|repo| dir.join(format!("{repo}.git")).is_dir())
}

pub fn run(options: &Options) -> Result<Part, String> {
    let Some(spec) = options
        .reanchor
        .as_deref()
        .map(str::trim)
        .filter(|spec| !spec.is_empty())
    else {
        return Ok(Part::cannot_decide(
            "s05",
            "sut-absent",
            json!({"detail": "no --reanchor was given"}),
        ));
    };
    let reanchorer = sut::choose(spec);
    let corpus = corpus::load(Path::new(&options.corpus))?;
    let counts = corpus.counts();
    let clones_dir = Path::new(&options.clones);
    let have = clones_present(&corpus, clones_dir);
    if matches!(reanchorer, Reanchorer::External(_)) && !have {
        let mut part = Part::cannot_decide(
            "s05",
            "clones-absent",
            json!({"corpus": counts.to_json(), "detail": format!("a command needs the clones in {}", clones_dir.display())}),
        );
        part.bin = reanchorer.program();
        return Ok(part);
    }
    let cases = corpus.cases()?;
    let context = Context {
        corpus: &corpus,
        reanchorer: &reanchorer,
        clones: have.then_some(clones_dir),
        work: clones_dir.join(format!(".work-{}", std::process::id())),
    };
    let mut measured = Measured::new(have);
    for case in &cases {
        match process(&context, case) {
            Ok((answer, side)) => measured.absorb(&corpus, case, &answer, side),
            Err(stop) => {
                let _ = fs::remove_dir_all(&context.work);
                return Ok(stopped(&reanchorer, stop));
            }
        }
    }
    let _ = fs::remove_dir_all(&context.work);
    Ok(finish(
        &reanchorer,
        measured,
        counts,
        options.seed,
        clones_dir,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drift::args::DEFAULT_SEED;
    use crate::drift::corpus::tests::{four_claim_corpus, scratch, write_corpus};
    use crate::drift::git::tests::{bare_clone, commit_all, git_in, rev_of};

    fn options(corpus: &Path, clones: &Path, reanchor: Option<&str>) -> Options {
        Options {
            corpus: corpus.display().to_string(),
            clones: clones.display().to_string(),
            reanchor: reanchor.map(str::to_string),
            semantic: None,
            verdicts: None,
            seed: DEFAULT_SEED,
            help: false,
        }
    }

    fn pinned_corpus(dir: &Path) {
        let mut commits = Vec::new();
        let mut claims = Vec::new();
        let mut truth = Vec::new();
        for index in 0..500 {
            let categories = if index < 100 {
                json!(["format"])
            } else {
                json!(["rename"])
            };
            commits.push(json!({"repo": "r", "parent": format!("p{index}"), "commit": format!("c{index}"), "categories": categories}));
            for slot in 0..5 {
                let id = format!("s-{index}-{slot}");
                claims.push(json!({"id": id, "repo": "r", "commit": format!("c{index}"), "file": format!("f{slot}.rs"), "start": 10 + slot, "end": 12 + slot, "chain": null}));
                if index >= 100 && (index * 5 + slot) % 11 == 0 {
                    truth.push(json!({"claim": id, "deleted": true}));
                } else {
                    truth.push(json!({"claim": id, "file": format!("f{slot}.rs"), "start": 11 + slot, "end": 13 + slot}));
                }
            }
        }
        let mut chains = Vec::new();
        for chain in 0..50 {
            let id = format!("ch{chain:02}");
            let shas: Vec<String> = (0..10).map(|step| format!("k{chain}-{step}")).collect();
            let ids: Vec<String> = (0..10).map(|step| format!("{id}-{step}")).collect();
            chains.push(json!({"id": id, "repo": "r", "commits": shas, "claims": ids}));
            for (step, claim) in ids.iter().enumerate() {
                claims.push(json!({"id": claim, "repo": "r", "commit": format!("k{chain}-0"), "file": "g.rs", "start": 3, "end": 4, "chain": id}));
                if step == 9 {
                    truth.push(json!({"claim": claim, "deleted": true}));
                } else {
                    truth.push(json!({"claim": claim, "file": "g.rs", "start": 5, "end": 6}));
                }
            }
        }
        write_corpus(dir, &commits, &claims, &truth, &chains);
    }

    #[test]
    fn without_a_reanchorer_the_run_is_sut_absent() {
        let dir = scratch("score-absent");
        let part = run(&options(&dir.join("nowhere"), &dir, None)).unwrap();
        assert_eq!(part.status, Status::CannotDecide);
        assert_eq!(part.reason.as_deref(), Some("sut-absent"));
        let blank = run(&options(&dir.join("nowhere"), &dir, Some("  "))).unwrap();
        assert_eq!(blank.reason.as_deref(), Some("sut-absent"));
    }

    #[test]
    fn the_oracle_on_the_pinned_corpus_is_perfect_and_waits_only_for_the_clones() {
        let dir = scratch("score-oracle-pinned");
        pinned_corpus(&dir);
        let part = run(&options(&dir, &dir.join("no-clones"), Some("oracle"))).unwrap();
        assert_eq!(part.status, Status::CannotDecide);
        assert_eq!(part.reason.as_deref(), Some("clones-absent"));
        assert_eq!(part.metrics["single_commit"]["precision"], json!(1.0));
        assert_eq!(part.metrics["single_commit"]["recall"], json!(1.0));
        assert_eq!(part.metrics["single_commit"]["claims"], json!(2500));
        assert_eq!(
            part.metrics["single_commit"]["survivors"],
            json!(2500 - deleted_single())
        );
        assert_eq!(part.metrics["chain"]["recall"], json!(1.0));
        assert_eq!(part.metrics["chain"]["survivors"], json!(450));
        assert_eq!(part.metrics["format_only"]["retention"], json!(1.0));
        assert_eq!(part.metrics["format_only"]["claims"], json!(500));
        assert_eq!(part.metrics["uncovered_change"], Value::Null);
        assert_eq!(part.metrics["bars"]["single_precision"], "pass");
        assert_eq!(part.metrics["bars"]["uncovered_precision"], "undecided");
        assert_eq!(
            part.thresholds["single_precision"],
            json!({"k": 2361, "n": 2500})
        );
        assert_eq!(
            part.thresholds["single_recall"],
            json!({"k": 2231, "n": 2500})
        );
        assert_eq!(part.thresholds["chain_recall"], json!({"k": 415, "n": 500}));
        assert_eq!(
            part.thresholds["format_retention"],
            json!({"k": 486, "n": 500})
        );
        assert_eq!(
            part.thresholds["uncovered_precision"],
            json!({"k": 888, "n": 1000})
        );
    }

    fn deleted_single() -> usize {
        (100..500)
            .flat_map(|index| (0..5).map(move |slot| index * 5 + slot))
            .filter(|number| number % 11 == 0)
            .count()
    }

    #[test]
    fn the_null_reanchorer_has_recall_zero_and_fails() {
        let dir = scratch("score-null-pinned");
        pinned_corpus(&dir);
        let part = run(&options(&dir, &dir.join("no-clones"), Some("null"))).unwrap();
        assert_eq!(part.status, Status::Fail);
        assert_eq!(part.metrics["single_commit"]["recall"], json!(0.0));
        assert_eq!(part.metrics["single_commit"]["precision"], Value::Null);
        assert_eq!(part.metrics["chain"]["recall"], json!(0.0));
        assert_eq!(part.metrics["format_only"]["retention"], json!(0.0));
        assert!(part.reason.unwrap().contains("single_recall"));
    }

    #[test]
    fn a_four_claim_corpus_is_n_mismatch_and_gets_no_planning_count() {
        let dir = scratch("score-four");
        four_claim_corpus(&dir);
        let part = run(&options(&dir, &dir.join("no-clones"), Some("oracle"))).unwrap();
        assert_eq!(part.status, Status::CannotDecide);
        assert_eq!(part.reason.as_deref(), Some("n-mismatch"));
        assert_eq!(part.thresholds, json!({}));
        assert_eq!(part.metrics["corpus"]["single_claims"], json!(4));
        assert_eq!(part.metrics["single_commit"]["recall"], json!(1.0));
        assert_eq!(part.metrics["pinned"]["single_claims"], json!(2500));
        let null = run(&options(&dir, &dir.join("no-clones"), Some("null"))).unwrap();
        assert_eq!(null.status, Status::CannotDecide);
        assert_eq!(null.reason.as_deref(), Some("n-mismatch"));
        assert_eq!(null.thresholds, json!({}));
    }

    #[test]
    fn a_pinned_corpus_short_of_one_count_is_n_mismatch_too() {
        let dir = scratch("score-short");
        pinned_corpus(&dir);
        let body = fs::read_to_string(dir.join("chains.jsonl")).unwrap();
        let kept: String = body
            .lines()
            .take(49)
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(dir.join("chains.jsonl"), kept).unwrap();
        let claims = fs::read_to_string(dir.join("claims.jsonl")).unwrap();
        let without: String = claims
            .lines()
            .filter(|line| !line.contains("\"chain\":\"ch49\""))
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(dir.join("claims.jsonl"), without).unwrap();
        let truth = fs::read_to_string(dir.join("truth.jsonl")).unwrap();
        let truth_kept: String = truth
            .lines()
            .filter(|line| !line.contains("\"claim\":\"ch49-"))
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(dir.join("truth.jsonl"), truth_kept).unwrap();
        let part = run(&options(&dir, &dir.join("no-clones"), Some("oracle"))).unwrap();
        assert_eq!(part.reason.as_deref(), Some("n-mismatch"));
        assert_eq!(part.metrics["corpus"]["chains"], json!(49));
        assert_eq!(part.thresholds, json!({}));
    }

    fn measured_at_the_pinned_n(tp_single: u64, survivors: u64) -> Measured {
        Measured {
            single: Tally {
                tp: tp_single,
                fp: 2500 - tp_single,
                missed: survivors - tp_single,
                survivors,
                anchored: 2500,
            },
            chain: Tally {
                tp: 415,
                fp: 0,
                missed: 85,
                survivors: 500,
                anchored: 415,
            },
            format: Tally {
                tp: 486,
                fp: 0,
                missed: 14,
                survivors: 500,
                anchored: 486,
            },
            format_n: 500,
            side: None,
        }
    }

    fn git_at(sampled: u64, correct: u64, p95: u64) -> GitScore {
        GitScore {
            commits: 500,
            reports: 4000,
            sampled,
            correct,
            truth_lines: 10,
            found_lines: 10,
            storage_p95: Some(p95),
            storage_max: p95,
        }
    }

    #[test]
    fn every_bar_at_exactly_its_planning_count_passes_with_clones() {
        let measured = measured_at_the_pinned_n(2361, 2500);
        let outcome = decide(&verdicts(&measured, Some(&git_at(1000, 888, 32768))));
        assert_eq!(outcome.status, Status::Pass, "{:?}", outcome.reason);
    }

    #[test]
    fn a_format_claim_that_truth_deletes_does_not_count_against_retention() {
        let mut measured = measured_at_the_pinned_n(2361, 2500);
        measured.format = Tally {
            tp: 400,
            fp: 0,
            missed: 0,
            survivors: 400,
            anchored: 400,
        };
        let outcome = decide(&verdicts(&measured, Some(&git_at(1000, 888, 100))));
        assert_eq!(outcome.bars["format_retention"], "pass");
        measured.format.tp = 388;
        let outcome = decide(&verdicts(&measured, Some(&git_at(1000, 888, 100))));
        assert_eq!(outcome.bars["format_retention"], "miss");
    }

    #[test]
    fn one_count_below_a_bar_fails_that_bar() {
        let below_precision = measured_at_the_pinned_n(2360, 2500);
        let outcome = decide(&verdicts(&below_precision, Some(&git_at(1000, 888, 100))));
        assert_eq!(outcome.status, Status::Fail);
        assert_eq!(outcome.bars["single_precision"], "miss");
        let below_uncovered = measured_at_the_pinned_n(2361, 2500);
        let outcome = decide(&verdicts(&below_uncovered, Some(&git_at(1000, 887, 100))));
        assert_eq!(outcome.bars["uncovered_precision"], "miss");
        let big_maps = decide(&verdicts(&below_uncovered, Some(&git_at(1000, 900, 32769))));
        assert_eq!(big_maps.bars["line_map_bytes_p95"], "miss");
    }

    #[test]
    fn fewer_than_a_thousand_uncovered_reports_is_n_mismatch_not_a_pass() {
        let measured = measured_at_the_pinned_n(2361, 2500);
        let outcome = decide(&verdicts(&measured, Some(&git_at(999, 999, 100))));
        assert_eq!(outcome.status, Status::CannotDecide);
        assert_eq!(outcome.reason.as_deref(), Some("n-mismatch"));
    }

    #[test]
    fn the_sample_is_a_seeded_thousand_and_the_same_every_time() {
        let reports = |count: usize| -> GitSide {
            GitSide {
                commits: 1,
                reports: (0..count)
                    .map(|index| Report {
                        key: format!("case:f.rs:{index}-{index}"),
                        correct: index % 10 != 0,
                    })
                    .collect(),
                storage: vec![40, 4000, 400, 40000, 4],
                ..GitSide::default()
            }
        };
        let first = git_score(reports(3000), 20_261_212);
        let again = git_score(reports(3000), 20_261_212);
        let other = git_score(reports(3000), 7);
        assert_eq!((first.reports, first.sampled), (3000, 1000));
        assert_eq!(first.correct, again.correct);
        assert!(
            first.correct > 850 && first.correct < 950,
            "{}",
            first.correct
        );
        assert_ne!(first.correct, other.correct);
        assert_eq!(first.storage_p95, Some(40000));
        assert_eq!(first.storage_max, 40000);
        let few = git_score(reports(30), 20_261_212);
        assert_eq!(few.sampled, 30);
    }

    #[test]
    fn nearest_rank_p95_picks_the_ceiling_rank() {
        let hundred: Vec<u64> = (1..=100).collect();
        assert_eq!(nearest_rank_95(&hundred), Some(95));
        let twenty: Vec<u64> = (1..=20).collect();
        assert_eq!(nearest_rank_95(&twenty), Some(19));
        assert_eq!(nearest_rank_95(&[7]), Some(7));
        assert_eq!(nearest_rank_95(&[]), None);
    }

    #[test]
    fn runs_group_consecutive_lines() {
        let lines: BTreeSet<usize> = [3, 4, 5, 9, 11, 12].into_iter().collect();
        let runs = runs_of("f.rs", &lines);
        let spans: Vec<(usize, usize)> = runs.iter().map(|run| (run.start, run.end)).collect();
        assert_eq!(spans, vec![(3, 5), (9, 9), (11, 12)]);
    }

    fn synthetic_repo(root: &Path) -> (PathBuf, PathBuf, String, String) {
        let work = root.join("work");
        fs::create_dir_all(work.join("src")).unwrap();
        git_in(&work, &["init", "-q", "-b", "main"]);
        let parent_lines: String = (1..=20)
            .map(|number| format!("line {number:02}\n"))
            .collect();
        fs::write(work.join("src/a.rs"), parent_lines).unwrap();
        let old_lines: String = (1..=10)
            .map(|number| format!("old line {number:02}\n"))
            .collect();
        fs::write(work.join("src/old.rs"), old_lines).unwrap();
        let parent = commit_all(&work, "parent");
        let mut child_lines: Vec<String> =
            (1..=20).map(|number| format!("line {number:02}")).collect();
        child_lines[4] = "changed 05".to_string();
        child_lines[5] = "changed 06".to_string();
        child_lines.insert(10, "added one".to_string());
        child_lines.insert(11, "added two".to_string());
        child_lines.retain(|line| line != "line 15");
        fs::write(
            work.join("src/a.rs"),
            format!("{}\n", child_lines.join("\n")),
        )
        .unwrap();
        fs::remove_file(work.join("src/old.rs")).unwrap();
        let new_lines: String = (1..=10)
            .map(|number| {
                if number == 3 {
                    "new line 03 changed\n".to_string()
                } else {
                    format!("old line {number:02}\n")
                }
            })
            .collect();
        fs::write(work.join("src/new.rs"), new_lines).unwrap();
        let child = commit_all(&work, "child");
        let clones = root.join("clones");
        fs::create_dir_all(&clones).unwrap();
        bare_clone(&work, &clones.join("syn.git"));
        assert_eq!(rev_of(&work, "HEAD^"), parent);
        (work, clones, parent, child)
    }

    fn synthetic_corpus(dir: &Path, parent: &str, child: &str) {
        let commits = [
            json!({"repo": "syn", "parent": parent, "commit": child, "categories": ["unrelated"]}),
        ];
        let row = |id: &str, file: &str, start: u64, end: u64| json!({"id": id, "repo": "syn", "commit": child, "file": file, "start": start, "end": end, "chain": null});
        let claims = [
            row("a", "src/a.rs", 4, 6),
            row("b", "src/a.rs", 12, 14),
            row("c", "src/a.rs", 16, 17),
            row("d", "src/a.rs", 5, 6),
            row("f", "src/old.rs", 9, 10),
        ];
        let truth = [
            json!({"claim": "a", "file": "src/a.rs", "start": 4, "end": 4}),
            json!({"claim": "b", "file": "src/a.rs", "start": 14, "end": 16}),
            json!({"claim": "c", "file": "src/a.rs", "start": 17, "end": 18}),
            json!({"claim": "d", "file": "src/a.rs", "start": 5, "end": 6}),
            json!({"claim": "f", "file": "src/new.rs", "start": 9, "end": 10}),
        ];
        write_corpus(dir, &commits, &claims, &truth, &[]);
    }

    #[test]
    fn the_oracle_over_a_real_clone_reports_exactly_the_uncovered_lines() {
        let root = scratch("score-git-oracle");
        let (_, clones, parent, child) = synthetic_repo(&root);
        let corpus_dir = root.join("corpus");
        fs::create_dir_all(&corpus_dir).unwrap();
        synthetic_corpus(&corpus_dir, &parent, &child);
        let part = run(&options(&corpus_dir, &clones, Some("oracle"))).unwrap();
        assert_eq!(part.reason.as_deref(), Some("n-mismatch"));
        let uncovered = &part.metrics["uncovered_change"];
        assert_eq!(uncovered["commits"], json!(1));
        assert_eq!(uncovered["reports"], json!(2));
        assert_eq!(uncovered["truth_lines"], json!(3));
        assert_eq!(uncovered["found_lines"], json!(3));
        assert_eq!(uncovered["precision"], json!(1.0));
        assert_eq!(uncovered["recall"], json!(1.0));
        assert_eq!(part.metrics["line_map"]["bytes_p95"], json!(4 * (21 + 10)));
        assert_eq!(part.metrics["clones"]["present"], json!(true));
    }

    fn sut_script(dir: &Path, reply: &Value) -> String {
        let path = dir.join("sut.sh");
        fs::write(
            &path,
            format!("#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{reply}'\n"),
        )
        .unwrap();
        format!("sh {}", path.display())
    }

    #[test]
    fn a_command_is_scored_against_the_same_truth_as_the_oracle() {
        let root = scratch("score-git-command");
        let (_, clones, parent, child) = synthetic_repo(&root);
        let corpus_dir = root.join("corpus");
        fs::create_dir_all(&corpus_dir).unwrap();
        synthetic_corpus(&corpus_dir, &parent, &child);
        let perfect = json!({
            "claims": [
                {"id": "a", "file": "src/a.rs", "start": 4, "end": 4},
                {"id": "b", "file": "src/a.rs", "start": 14, "end": 16},
                {"id": "c", "file": "src/a.rs", "start": 17, "end": 18},
                {"id": "d", "file": "src/a.rs", "start": 5, "end": 6},
                {"id": "f", "file": "src/new.rs", "start": 9, "end": 10}
            ],
            "uncovered": [
                {"file": "src/a.rs", "start": 11, "end": 12},
                {"file": "src/new.rs", "start": 3, "end": 3}
            ]
        });
        let command = sut_script(&root, &perfect);
        let part = run(&options(&corpus_dir, &clones, Some(&command))).unwrap();
        assert_eq!(part.metrics["single_commit"]["precision"], json!(1.0));
        assert_eq!(part.metrics["single_commit"]["recall"], json!(1.0));
        assert_eq!(part.metrics["uncovered_change"]["precision"], json!(1.0));
        assert_eq!(part.metrics["uncovered_change"]["recall"], json!(1.0));
        assert_eq!(part.bin.as_deref(), Some("sh"));

        let sloppy = json!({
            "claims": [
                {"id": "a", "file": "src/a.rs", "start": 4, "end": 4},
                {"id": "b", "file": "src/a.rs", "start": 13, "end": 15},
                {"id": "c", "deleted": true},
                {"id": "d", "file": "src/a.rs", "start": 5, "end": 6},
                {"id": "f", "file": "src/old.rs", "start": 9, "end": 10}
            ],
            "uncovered": [
                {"file": "src/a.rs", "start": 11, "end": 13},
                {"file": "src/new.rs", "start": 3, "end": 3}
            ]
        });
        let command = sut_script(&root, &sloppy);
        let part = run(&options(&corpus_dir, &clones, Some(&command))).unwrap();
        let single = &part.metrics["single_commit"];
        assert_eq!(
            (
                single["tp"].clone(),
                single["fp"].clone(),
                single["fn"].clone()
            ),
            (json!(2), json!(2), json!(3))
        );
        assert_eq!(single["anchored"], json!(4));
        assert_eq!(part.metrics["uncovered_change"]["correct"], json!(1));
        assert_eq!(part.metrics["uncovered_change"]["sampled"], json!(2));
        assert_eq!(part.metrics["uncovered_change"]["found_lines"], json!(3));
    }

    #[test]
    fn a_missing_program_with_clones_is_sut_absent_and_a_crash_is_sut_error() {
        let root = scratch("score-git-absent");
        let (_, clones, parent, child) = synthetic_repo(&root);
        let corpus_dir = root.join("corpus");
        fs::create_dir_all(&corpus_dir).unwrap();
        synthetic_corpus(&corpus_dir, &parent, &child);
        let absent = run(&options(
            &corpus_dir,
            &clones,
            Some("/nonexistent/reanchor-tool"),
        ))
        .unwrap();
        assert_eq!(absent.reason.as_deref(), Some("sut-absent"));
        let crash = run(&options(
            &corpus_dir,
            &clones,
            Some("cat >/dev/null; exit 9"),
        ))
        .unwrap();
        assert!(crash.reason.unwrap().starts_with("sut-error"));
        let no_clones = run(&options(
            &corpus_dir,
            &root.join("elsewhere"),
            Some("sh -c true"),
        ))
        .unwrap();
        assert_eq!(no_clones.reason.as_deref(), Some("clones-absent"));
    }

    #[test]
    fn the_command_sees_the_touched_files_of_both_sides() {
        let root = scratch("score-git-trees");
        let (_, clones, parent, child) = synthetic_repo(&root);
        let corpus_dir = root.join("corpus");
        fs::create_dir_all(&corpus_dir).unwrap();
        synthetic_corpus(&corpus_dir, &parent, &child);
        let seen = root.join("seen.txt");
        let script = root.join("probe.sh");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\ninput=$(cat)\nbefore=$(printf '%s' \"$input\" | sed 's/.*\"before\":\"\\([^\"]*\\)\".*/\\1/')\nafter=$(printf '%s' \"$input\" | sed 's/.*\"after\":\"\\([^\"]*\\)\".*/\\1/')\n(cd \"$before\" && find . -type f | sort; cd \"$after\" && find . -type f | sort) > {}\nprintf '%s\\n' '{{\"claims\":[]}}'\n",
                seen.display()
            ),
        )
        .unwrap();
        let command = format!("sh {}", script.display());
        let part = run(&options(&corpus_dir, &clones, Some(&command))).unwrap();
        assert_eq!(part.reason.as_deref(), Some("n-mismatch"));
        let listing = fs::read_to_string(&seen).unwrap();
        let files: Vec<&str> = listing.lines().collect();
        assert_eq!(
            files,
            vec!["./src/a.rs", "./src/old.rs", "./src/a.rs", "./src/new.rs"]
        );
    }
}
