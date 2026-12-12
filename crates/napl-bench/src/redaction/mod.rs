mod checks;
mod corpus;
mod protocol;
mod rules;
mod runner;
mod score;
mod template;
mod verify;

mod rng;

use crate::summary::{usage_error, Status, Summary, Sut};
use corpus::{fingerprint, generate, load, load_classes, Corpus, Generated};
use rules::Reference;
use runner::{run_rules, Failure};
use serde_json::{json, Map, Value};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

const RIG: &str = "V-21";

const SELF_TEST_RIG: &str = "V-21.self-test";

const DEFAULT_CORPUS: &str = "fixtures/redaction";

const DEFAULT_TIMEOUT_SECONDS: u64 = 120;

const USAGE: &str = "usage: napl-bench redaction [--corpus <dir>] [--seed <n>] [--rules <command>] [--timeout-secs <n>]\n       napl-bench redaction --self-test [--corpus <dir>] [--seed <n>]\n       napl-bench redaction --emit [--corpus <dir>] [--seed <n>]\n       napl-bench redaction --reference-rules [--corpus <dir>]";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Score,
    SelfTest,
    Emit,
    ReferenceRules,
}

#[derive(Debug)]
struct Options {
    mode: Mode,
    corpus: PathBuf,
    rules: Option<String>,
    seed: Option<u64>,
    timeout: Duration,
}

fn set_mode(current: &mut Option<Mode>, mode: Mode) -> Result<(), String> {
    match current.replace(mode) {
        Some(_) => {
            Err("choose at most one of --self-test, --emit and --reference-rules".to_string())
        }
        None => Ok(()),
    }
}

fn number(flag: &str, value: Option<&String>) -> Result<u64, String> {
    value
        .ok_or_else(|| format!("{flag} needs a value"))?
        .parse::<u64>()
        .map_err(|_| format!("{flag} needs a non-negative integer"))
}

fn parse_options(args: &[String]) -> Result<Options, String> {
    let mut mode = None;
    let mut corpus = PathBuf::from(DEFAULT_CORPUS);
    let mut rules = None;
    let mut seed = None;
    let mut timeout = DEFAULT_TIMEOUT_SECONDS;
    let mut remaining = args.iter();
    while let Some(flag) = remaining.next() {
        match flag.as_str() {
            "--self-test" => set_mode(&mut mode, Mode::SelfTest)?,
            "--emit" => set_mode(&mut mode, Mode::Emit)?,
            "--reference-rules" => set_mode(&mut mode, Mode::ReferenceRules)?,
            "--corpus" => {
                corpus = PathBuf::from(remaining.next().ok_or("--corpus needs a directory")?)
            }
            "--rules" => rules = Some(remaining.next().ok_or("--rules needs a command")?.clone()),
            "--seed" => seed = Some(number("--seed", remaining.next())?),
            "--timeout-secs" => timeout = number("--timeout-secs", remaining.next())?,
            other => return Err(format!("unknown flag `{other}`")),
        }
    }
    let mode = mode.unwrap_or(Mode::Score);
    if rules.is_some() && mode != Mode::Score {
        return Err("--rules applies to a scoring run only".to_string());
    }
    if mode == Mode::ReferenceRules && seed.is_some() {
        return Err("--seed does not apply to --reference-rules".to_string());
    }
    Ok(Options {
        mode,
        corpus,
        rules,
        seed,
        timeout: Duration::from_secs(timeout),
    })
}

fn bad_usage(message: &str) -> ExitCode {
    eprintln!("{USAGE}");
    usage_error(message)
}

fn corpus_metrics(corpus: &Corpus, generated: &Generated) -> Map<String, Value> {
    let mut metrics = Map::new();
    metrics.insert("items".to_string(), json!(generated.items.len()));
    metrics.insert(
        "amendment_sentences".to_string(),
        json!(generated.sentences.len()),
    );
    metrics.insert(
        "amendments_substitute".to_string(),
        json!(corpus.amendments.substitute),
    );
    metrics.insert("corpus_sha256".to_string(), json!(fingerprint(generated)));
    metrics
}

fn cannot_decide(
    reason: &str,
    metrics: Map<String, Value>,
    seed: u64,
    bin: Option<String>,
) -> ExitCode {
    Summary {
        rig: RIG.to_string(),
        status: Status::CannotDecide,
        reason: Some(reason.to_string()),
        metrics,
        thresholds: Map::new(),
        sut: Sut { bin, rev: None },
        seed: Some(seed),
    }
    .emit()
}

fn run_score(options: &Options) -> ExitCode {
    let corpus = match load(&options.corpus, options.seed) {
        Ok(corpus) => corpus,
        Err(reason) => return bad_usage(&reason),
    };
    let generated = match generate(&corpus) {
        Ok(generated) => generated,
        Err(reason) => return bad_usage(&reason),
    };
    let mut metrics = corpus_metrics(&corpus, &generated);
    let undersized = verify::floor_failures(&corpus, &generated);
    if !undersized.is_empty() {
        return cannot_decide(
            &format!("corpus-undersized: {}", undersized.join("; ")),
            metrics,
            corpus.seed,
            None,
        );
    }
    let Some(command) = &options.rules else {
        return cannot_decide("sut-absent", metrics, corpus.seed, None);
    };
    let bin = command.split_whitespace().next().map(str::to_string);
    let texts: Vec<String> = generated
        .items
        .iter()
        .map(|item| item.text.clone())
        .chain(
            generated
                .sentences
                .iter()
                .map(|sentence| sentence.text.clone()),
        )
        .collect();
    let hits = match run_rules(command, &texts, options.timeout) {
        Ok(hits) => hits,
        Err(Failure::Absent(detail)) => {
            eprintln!("napl-bench: {detail}");
            return cannot_decide("sut-absent", metrics, corpus.seed, bin);
        }
        Err(Failure::Protocol(detail)) => {
            eprintln!("napl-bench: {detail}");
            return cannot_decide(
                &format!("rules-protocol: {detail}"),
                metrics,
                corpus.seed,
                bin,
            );
        }
        Err(Failure::Infra(detail)) => {
            eprintln!("napl-bench: {detail}");
            return cannot_decide("infra", metrics, corpus.seed, bin);
        }
    };
    let outcome = score::score(&generated.items, &generated.sentences, &hits);
    for (class, count) in outcome.metrics["missed_by_class"]
        .as_object()
        .into_iter()
        .flatten()
    {
        eprintln!("napl-bench: missed {count} of class {class}");
    }
    for (class, count) in outcome.metrics["flagged_by_class"]
        .as_object()
        .into_iter()
        .flatten()
    {
        eprintln!("napl-bench: flagged {count} clean items of class {class}");
    }
    metrics.extend(outcome.metrics);
    let passed = outcome.failures.is_empty();
    Summary {
        rig: RIG.to_string(),
        status: if passed { Status::Pass } else { Status::Fail },
        reason: if passed {
            None
        } else {
            Some(outcome.failures.join("; "))
        },
        metrics,
        thresholds: outcome.thresholds,
        sut: Sut { bin, rev: None },
        seed: Some(corpus.seed),
    }
    .emit()
}

fn run_self_test(options: &Options) -> ExitCode {
    let report = verify::run_checks(&options.corpus, options.seed);
    let mut failed = Vec::new();
    for check in &report.checks {
        match &check.result {
            Ok(detail) => eprintln!("ok   {}: {detail}", check.name),
            Err(reason) => {
                eprintln!("FAIL {}: {reason}", check.name);
                failed.push(check.name);
            }
        }
    }
    let passed = failed.is_empty();
    Summary {
        rig: SELF_TEST_RIG.to_string(),
        status: if passed { Status::Pass } else { Status::Fail },
        reason: if passed {
            None
        } else {
            Some(format!("failed checks: {}", failed.join(", ")))
        },
        metrics: report.metrics,
        thresholds: Map::new(),
        sut: Sut::default(),
        seed: report.seed,
    }
    .emit()
}

fn run_emit(options: &Options) -> ExitCode {
    let generated = match load(&options.corpus, options.seed).and_then(|corpus| generate(&corpus)) {
        Ok(generated) => generated,
        Err(reason) => return bad_usage(&reason),
    };
    let mut out = io::stdout().lock();
    let offset = generated.items.len();
    let items = generated.items.iter().map(|item| {
        json!({"kind": "item", "id": item.id, "tier": item.tier.label(), "class": item.class, "text": item.text})
    });
    let sentences = generated.sentences.iter().map(|sentence| {
        let planted = sentence
            .planted
            .as_ref()
            .map(|planted| json!({"class": planted.class, "start": planted.start, "end": planted.end}));
        json!({"kind": "sentence", "id": offset + sentence.id, "text": sentence.text, "planted": planted})
    });
    for line in items.chain(sentences) {
        if writeln!(out, "{line}").is_err() {
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}

fn run_reference_rules(options: &Options) -> ExitCode {
    let classes = match load_classes(&options.corpus) {
        Ok(classes) => classes,
        Err(reason) => return bad_usage(&reason),
    };
    let reference = Reference::from_classes(&classes);
    let mut out = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else {
            return bad_usage("standard input is not readable text");
        };
        if line.trim().is_empty() {
            continue;
        }
        let (id, text) = match protocol::parse_request(&line) {
            Ok(request) => request,
            Err(reason) => return bad_usage(&reason),
        };
        if writeln!(
            out,
            "{}",
            protocol::response_line(id, &reference.scan(&text))
        )
        .is_err()
        {
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}

pub fn run(args: &[String]) -> ExitCode {
    let options = match parse_options(args) {
        Ok(options) => options,
        Err(message) => return bad_usage(&message),
    };
    match options.mode {
        Mode::Score => run_score(&options),
        Mode::SelfTest => run_self_test(&options),
        Mode::Emit => run_emit(&options),
        Mode::ReferenceRules => run_reference_rules(&options),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_string()).collect()
    }

    #[test]
    fn the_default_run_scores_the_standard_corpus_directory() {
        let options = parse_options(&[]).unwrap();
        assert_eq!(options.mode, Mode::Score);
        assert_eq!(options.corpus, PathBuf::from("fixtures/redaction"));
        assert!(options.rules.is_none() && options.seed.is_none());
    }

    #[test]
    fn every_flag_is_read() {
        let options = parse_options(&args(&[
            "--corpus",
            "x",
            "--rules",
            "tool --flag",
            "--seed",
            "9",
            "--timeout-secs",
            "5",
        ]))
        .unwrap();
        assert_eq!(options.corpus, PathBuf::from("x"));
        assert_eq!(options.rules.as_deref(), Some("tool --flag"));
        assert_eq!(
            (options.seed, options.timeout),
            (Some(9), Duration::from_secs(5))
        );
        assert_eq!(
            parse_options(&args(&["--self-test"])).unwrap().mode,
            Mode::SelfTest
        );
        assert_eq!(parse_options(&args(&["--emit"])).unwrap().mode, Mode::Emit);
        assert_eq!(
            parse_options(&args(&["--reference-rules"])).unwrap().mode,
            Mode::ReferenceRules
        );
    }

    #[test]
    fn bad_flag_combinations_are_usage_errors() {
        for bad in [
            vec!["--bogus"],
            vec!["--corpus"],
            vec!["--rules"],
            vec!["--seed"],
            vec!["--seed", "x"],
            vec!["--seed", "-1"],
            vec!["--self-test", "--emit"],
            vec!["--self-test", "--rules", "x"],
            vec!["--reference-rules", "--seed", "1"],
        ] {
            assert!(parse_options(&args(&bad)).is_err(), "{bad:?}");
        }
    }
}
