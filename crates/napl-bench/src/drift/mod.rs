mod anchor;
mod args;
mod bars;
mod corpus;
mod git;
mod part;
mod score;
mod semantic;
mod sut;

use crate::summary::{usage_error, Summary};
use std::process::ExitCode;

pub fn run(args: &[String]) -> ExitCode {
    let options = match args::parse(args) {
        Ok(options) => options,
        Err(message) => return usage_error(&message),
    };
    if options.help {
        println!("{}", args::HELP);
        return ExitCode::SUCCESS;
    }
    match execute(&options) {
        Ok(summary) => summary.emit(),
        Err(message) => usage_error(&message),
    }
}

fn execute(options: &args::Options) -> Result<Summary, String> {
    if options.verdicts.is_some() && options.semantic.is_none() {
        return Err("--verdicts goes with --semantic".to_string());
    }
    let mut parts = Vec::new();
    if options.reanchor.is_some() || options.semantic.is_none() {
        parts.push(score::run(options)?);
    }
    if let Some(labels) = &options.semantic {
        parts.push(semantic::run(labels, options.verdicts.as_deref())?);
    }
    let seed = parts
        .iter()
        .any(|part| part.name == "s05")
        .then_some(options.seed);
    Ok(part::merge(parts, seed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drift::corpus::tests::{four_claim_corpus, scratch};
    use crate::summary::Status;
    use std::fs;

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn no_arguments_is_the_sut_absent_line() {
        let summary = execute(&args::parse(&[]).unwrap()).unwrap();
        assert_eq!(summary.status, Status::CannotDecide);
        assert_eq!(summary.reason.as_deref(), Some("sut-absent"));
        assert_eq!(summary.rig, "V-27");
        let line = summary.to_line();
        assert!(line.contains(r#""reason":"sut-absent""#), "{line}");
    }

    #[test]
    fn verdicts_without_semantic_is_a_usage_error() {
        let options = args::parse(&strings(&["--verdicts", "v.csv"])).unwrap();
        assert!(execute(&options).is_err());
    }

    #[test]
    fn a_corpus_that_cannot_be_read_is_a_usage_error_not_a_line() {
        let dir = scratch("mod-unreadable");
        let options = args::parse(&strings(&[
            "--corpus",
            dir.join("nowhere").to_str().unwrap(),
            "--reanchor",
            "oracle",
        ]))
        .unwrap();
        assert!(execute(&options).is_err());
    }

    #[test]
    fn the_semantic_mode_alone_does_not_ask_for_a_reanchorer() {
        let dir = scratch("mod-semantic-only");
        let labels = dir.join("labels.csv");
        let verdicts = dir.join("verdicts.csv");
        fs::write(&labels, "item,label\np1,consistent\n").unwrap();
        fs::write(
            &verdicts,
            "item,run,verdict\np1,1,consistent\np1,2,consistent\np1,3,consistent\n",
        )
        .unwrap();
        let options = args::parse(&strings(&[
            "--semantic",
            labels.to_str().unwrap(),
            "--verdicts",
            verdicts.to_str().unwrap(),
        ]))
        .unwrap();
        let summary = execute(&options).unwrap();
        assert_eq!(summary.reason.as_deref(), Some("n-mismatch"));
        assert!(summary.metrics.contains_key("s06") && !summary.metrics.contains_key("s05"));
        assert_eq!(summary.seed, None);
    }

    #[test]
    fn both_modes_in_one_run_report_both_parts_under_one_line() {
        let dir = scratch("mod-both");
        four_claim_corpus(&dir);
        let labels = dir.join("labels.csv");
        let verdicts = dir.join("verdicts.csv");
        fs::write(&labels, "item,label\np1,consistent\n").unwrap();
        fs::write(
            &verdicts,
            "item,run,verdict\np1,1,consistent\np1,2,consistent\np1,3,consistent\n",
        )
        .unwrap();
        let options = args::parse(&strings(&[
            "--corpus",
            dir.to_str().unwrap(),
            "--reanchor",
            "oracle",
            "--clones",
            dir.join("none").to_str().unwrap(),
            "--semantic",
            labels.to_str().unwrap(),
            "--verdicts",
            verdicts.to_str().unwrap(),
        ]))
        .unwrap();
        let summary = execute(&options).unwrap();
        assert_eq!(summary.status, Status::CannotDecide);
        assert_eq!(
            summary.reason.as_deref(),
            Some("s05: n-mismatch; s06: n-mismatch")
        );
        assert!(summary.metrics.contains_key("s05") && summary.metrics.contains_key("s06"));
        assert_eq!(summary.seed, Some(20_261_212));
        assert!(!summary.to_line().contains('\n'));
    }
}
