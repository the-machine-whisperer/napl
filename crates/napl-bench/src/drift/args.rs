pub const DEFAULT_SEED: u64 = 20_261_212;

const VALUE_FLAGS: [&str; 6] = [
    "--corpus",
    "--clones",
    "--reanchor",
    "--semantic",
    "--verdicts",
    "--seed",
];

pub const HELP: &str = "napl-bench drift [--corpus <dir>] [--reanchor <oracle|null|command>] [--clones <dir>] [--seed <n>]
                 [--semantic <labels.csv> --verdicts <verdicts.csv>]

V-27, S-05 and S-06. Prints one rig summary line (v1) last on stdout and exits 0 (pass), 1 (fail), 3 (cannot-decide).

  --corpus <dir>      the drift corpus v1 (default fixtures/drift)
  --reanchor <spec>   the re-anchorer under test. `oracle` answers from truth.jsonl, `null` answers nothing. Anything
                      else is a shell command that the rig starts once per case. Without it the S-05 run is
                      cannot-decide: sut-absent.
  --clones <dir>      bare clones <dir>/<repo id>.git (default target/rigs/drift). Needed to run a command, to score
                      uncovered-change and to measure line-map storage. Without them those parts are cannot-decide:
                      clones-absent.
  --seed <n>          seed of the uncovered-change sample (default 20261212)
  --semantic <csv>    the S-06 labels, header `item,label`, one adjudicated label per pair
  --verdicts <csv>    the judge's verdicts, header `item,run,verdict`, exactly 3 runs per pair
  --help              this text

Labels and verdicts are consistent, code-deviates, spec-outdated or unclear. An item's verdict is the one that at least 2
of its 3 runs agree on, and unclear when no verdict has 2. A flip is an item whose 3 runs are not all the same.

The planning counts (S-05: 2,361 and 2,231 of 2,500, 415 of 500, 486 of 500, 888 of 1,000; S-06: 75, 19, 12, 15, 9, 25
and 14 as in 02) are applied only when the corpus holds the n pinned in Z-6 (S-06: 100 labelled pairs, and the class n
of each precision and recall bar). Any other n is cannot-decide: n-mismatch, with the counts measured and no threshold
given. The S-05 precision, recall and chain bars run over the surviving or anchored claims, so they compare hits/n with
k/n of the plan.

The command protocol. The rig writes one JSON line to the command's stdin and reads the last line of its stdout:

  request  {\"v\":1,\"op\":\"reanchor\",\"case\":<id>,\"kind\":\"commit\"|\"chain\",\"repo\":<id>,\"base\":<rev>,\"head\":<rev>,
            \"via\":[<sha>...],\"before\":<dir>,\"after\":<dir>,\"claims\":[{\"id\",\"file\",\"start\",\"end\"}...]}
  reply    {\"claims\":[{\"id\",\"file\",\"start\",\"end\"} or {\"id\",\"deleted\":true}...],
            \"uncovered\":[{\"file\",\"start\",\"end\"}...]}

`before` holds the files the diff touches as of `base`, `after` the same as of `head`, at their paths. Claim lines are
1-based and inclusive at `base`. A claim missing from the reply counts as lost. `uncovered` lists, for the files that hold claims, the changed lines at
`head` that no claim covers (commit cases only) and may be left out. Exit 126 or 127 is cannot-decide: sut-absent, any
other failure is cannot-decide: sut-error.";

#[derive(Debug)]
pub struct Options {
    pub corpus: String,
    pub clones: String,
    pub reanchor: Option<String>,
    pub semantic: Option<String>,
    pub verdicts: Option<String>,
    pub seed: u64,
    pub help: bool,
}

fn split_flag(argument: &str) -> (&str, Option<&str>) {
    if argument.starts_with("--") {
        match argument.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (argument, None),
        }
    } else {
        (argument, None)
    }
}

pub fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        corpus: "fixtures/drift".to_string(),
        clones: "target/rigs/drift".to_string(),
        reanchor: None,
        semantic: None,
        verdicts: None,
        seed: DEFAULT_SEED,
        help: false,
    };
    let mut index = 0;
    while index < args.len() {
        let (flag, inline) = split_flag(&args[index]);
        index += 1;
        if flag == "--help" {
            options.help = true;
            continue;
        }
        if !VALUE_FLAGS.contains(&flag) {
            return Err(format!("unknown flag `{flag}`"));
        }
        let value = match inline {
            Some(value) => value.to_string(),
            None => {
                let next = args.get(index).filter(|next| !next.starts_with("--"));
                index += 1;
                next.cloned()
                    .ok_or_else(|| format!("{flag} needs a value"))?
            }
        };
        match flag {
            "--corpus" => options.corpus = value,
            "--clones" => options.clones = value,
            "--reanchor" => options.reanchor = Some(value),
            "--semantic" => options.semantic = Some(value),
            "--verdicts" => options.verdicts = Some(value),
            "--seed" => {
                options.seed = value
                    .parse()
                    .map_err(|_| format!("--seed needs a non-negative integer, got `{value}`"))?;
            }
            other => return Err(format!("unknown flag `{other}`")),
        }
    }
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn defaults_point_at_the_committed_corpus() {
        let options = parse(&[]).unwrap();
        assert_eq!(options.corpus, "fixtures/drift");
        assert_eq!(options.clones, "target/rigs/drift");
        assert_eq!(options.seed, 20_261_212);
        assert!(options.reanchor.is_none() && options.semantic.is_none() && !options.help);
    }

    #[test]
    fn flags_take_a_value_in_either_form() {
        let options = parse(&args(&[
            "--corpus",
            "c",
            "--reanchor=node tool.ts --a=b",
            "--semantic",
            "l.csv",
            "--verdicts=v.csv",
            "--seed",
            "5",
            "--clones=k",
        ]))
        .unwrap();
        assert_eq!(options.corpus, "c");
        assert_eq!(options.reanchor.as_deref(), Some("node tool.ts --a=b"));
        assert_eq!(options.semantic.as_deref(), Some("l.csv"));
        assert_eq!(options.verdicts.as_deref(), Some("v.csv"));
        assert_eq!(options.seed, 5);
        assert_eq!(options.clones, "k");
    }

    #[test]
    fn a_command_with_spaces_is_one_value() {
        let options = parse(&args(&["--reanchor", "node tool.ts --fast"])).unwrap();
        assert_eq!(options.reanchor.as_deref(), Some("node tool.ts --fast"));
    }

    #[test]
    fn bad_flags_are_refused() {
        assert!(parse(&args(&["--wat", "x"])).is_err());
        assert!(parse(&args(&["--corpus"])).is_err());
        assert!(parse(&args(&["--corpus", "--semantic", "l.csv"])).is_err());
        assert!(parse(&args(&["--seed", "many"])).is_err());
        assert!(parse(&args(&["--seed", "-3"])).is_err());
        assert!(parse(&args(&["stray"])).is_err());
    }

    #[test]
    fn help_is_a_flag() {
        assert!(parse(&args(&["--help"])).unwrap().help);
    }
}
