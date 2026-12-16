use std::path::{Path, PathBuf};
use std::str::FromStr;

pub const MIN_LINES: usize = 50;
pub const MAX_LINES: usize = 400;
pub const MAX_SEED: u64 = 9_007_199_254_740_991;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Store,
    History,
}

#[derive(Debug)]
pub struct Config {
    pub mode: Mode,
    pub modules: usize,
    pub covered_lines: usize,
    pub steps: usize,
    pub seed: u64,
    pub napl: Option<PathBuf>,
    pub rev: Option<String>,
    pub name: String,
    pub keep: bool,
    pub generate_only: bool,
    pub gc_every: Option<usize>,
    pub gc_from_sut: bool,
    pub gc_label: String,
    pub checkpoint_every: usize,
    pub window: Option<usize>,
    pub max_seconds: Option<u64>,
    pub command_timeout: u64,
}

fn number<T: FromStr>(flag: &str, value: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("{flag} needs a whole number, got `{value}`"))
}

fn gc_schedule(value: &str) -> Result<(Option<usize>, String), String> {
    match value {
        "shipped" => Ok((None, "shipped".to_string())),
        "never" => Ok((None, "never".to_string())),
        other => {
            let count = other.strip_prefix("every:").ok_or_else(|| {
                format!("--gc-schedule takes shipped, never or every:<n>, got `{other}`")
            })?;
            let every: usize = number("--gc-schedule every:<n>", count)?;
            if every == 0 {
                return Err("--gc-schedule every:<n> needs n of at least 1".to_string());
            }
            Ok((Some(every), format!("every:{every}")))
        }
    }
}

pub fn rev_from_name(bin: &Path) -> Option<String> {
    let stem = bin.file_name()?.to_string_lossy().into_owned();
    let tail = stem.rsplit('-').next()?;
    let valid = (7..=64).contains(&tail.len())
        && tail
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    (stem.contains('-') && valid).then(|| tail.to_string())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

pub fn parse(mode: Mode, args: &[String]) -> Result<Config, String> {
    let mut modules: usize = 7;
    let mut covered: Option<usize> = None;
    let mut steps: usize = if mode == Mode::Store { 100 } else { 50 };
    let mut seed: u64 = 1;
    let mut napl: Option<PathBuf> = None;
    let mut rev: Option<String> = None;
    let mut name: Option<String> = None;
    let mut keep = false;
    let mut generate_only = false;
    let mut schedule = gc_schedule("shipped")?;
    let mut checkpoint_every: usize = 1000;
    let mut window: Option<usize> = None;
    let mut max_seconds: Option<u64> = None;
    let mut command_timeout: u64 = 3600;
    let steps_flag = if mode == Mode::Store {
        "--transitions"
    } else {
        "--amendments"
    };
    let mut cursor = args.iter();
    while let Some(flag) = cursor.next() {
        let flag = flag.as_str();
        match flag {
            "--keep" => keep = true,
            "--generate-only" => generate_only = true,
            _ => {
                let value = cursor
                    .next()
                    .ok_or_else(|| format!("{flag} needs a value"))?;
                match flag {
                    "--modules" => modules = number(flag, value)?,
                    "--covered-lines" => covered = Some(number(flag, value)?),
                    "--seed" => seed = number(flag, value)?,
                    "--napl" => napl = Some(PathBuf::from(value)),
                    "--rev" => rev = Some(value.clone()),
                    "--name" => name = Some(value.clone()),
                    "--checkpoint-every" => checkpoint_every = number(flag, value)?,
                    "--window" => window = Some(number(flag, value)?),
                    "--max-seconds" => max_seconds = Some(number(flag, value)?),
                    "--command-timeout" => command_timeout = number(flag, value)?,
                    "--gc-schedule" if mode == Mode::History => schedule = gc_schedule(value)?,
                    other if other == steps_flag => steps = number(flag, value)?,
                    other => return Err(format!("unknown flag `{other}` for this subcommand")),
                }
            }
        }
    }
    if modules == 0 {
        return Err("--modules needs at least 1".to_string());
    }
    if steps == 0 {
        return Err(format!("{steps_flag} needs at least 1"));
    }
    if checkpoint_every == 0 || window == Some(0) || command_timeout == 0 {
        return Err(
            "--checkpoint-every, --window and --command-timeout need at least 1".to_string(),
        );
    }
    if seed > MAX_SEED {
        return Err(format!("--seed must not exceed {MAX_SEED}"));
    }
    let covered_lines = covered.unwrap_or(modules * 250);
    if covered_lines < modules * MIN_LINES || covered_lines > modules * MAX_LINES {
        return Err(format!(
            "--covered-lines {covered_lines} cannot give every one of {modules} modules between {MIN_LINES} and {MAX_LINES} lines"
        ));
    }
    let name = name.unwrap_or_else(|| {
        let kind = if mode == Mode::Store {
            "store"
        } else {
            "history"
        };
        format!("{kind}-m{modules}-n{steps}-s{seed}")
    });
    if !valid_name(&name) {
        return Err(format!("--name `{name}` must be letters, digits, dash, underscore or dot, and not start with a dot"));
    }
    let rev = rev.or_else(|| napl.as_deref().and_then(rev_from_name));
    let gc_from_sut = mode == Mode::Store || schedule.1 == "shipped";
    let (gc_every, gc_label) = if mode == Mode::Store {
        (Some(checkpoint_every), format!("every:{checkpoint_every}"))
    } else {
        schedule
    };
    Ok(Config {
        mode,
        modules,
        covered_lines,
        steps,
        seed,
        napl,
        rev,
        name,
        keep,
        generate_only,
        gc_every,
        gc_from_sut,
        gc_label,
        checkpoint_every: gc_every.unwrap_or(checkpoint_every),
        window,
        max_seconds,
        command_timeout,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn the_reference_invocation_parses_with_its_stated_sizes() {
        let config = parse(
            Mode::Store,
            &words(
                "--modules 200 --transitions 10000 --covered-lines 50000 --napl /x/napl-4cda05c",
            ),
        )
        .unwrap();
        assert_eq!(
            (config.modules, config.steps, config.covered_lines),
            (200, 10_000, 50_000)
        );
        assert_eq!(config.rev.as_deref(), Some("4cda05c"));
        assert_eq!(config.seed, 1);
        assert_eq!(config.name, "store-m200-n10000-s1");
        assert_eq!(config.checkpoint_every, 1000);
    }

    #[test]
    fn the_defaults_are_the_reduced_size_and_a_quarter_thousand_lines_per_module() {
        let store = parse(Mode::Store, &[]).unwrap();
        assert_eq!(
            (store.modules, store.steps, store.covered_lines),
            (7, 100, 1750)
        );
        let history = parse(Mode::History, &[]).unwrap();
        assert_eq!((history.modules, history.steps), (7, 50));
        assert_eq!(history.gc_every, None);
        assert!(history.gc_from_sut && store.gc_from_sut);
        assert_eq!(history.gc_label, "shipped");
    }

    #[test]
    fn the_history_schedule_takes_shipped_never_or_every() {
        assert_eq!(
            parse(Mode::History, &words("--gc-schedule never"))
                .unwrap()
                .gc_every,
            None
        );
        assert_eq!(
            parse(Mode::History, &words("--gc-schedule every:25"))
                .unwrap()
                .gc_every,
            Some(25)
        );
        assert!(
            !parse(Mode::History, &words("--gc-schedule every:25"))
                .unwrap()
                .gc_from_sut
        );
        assert!(parse(Mode::History, &words("--gc-schedule every:0")).is_err());
        assert!(parse(Mode::History, &words("--gc-schedule weekly")).is_err());
        assert!(parse(Mode::Store, &words("--gc-schedule never")).is_err());
    }

    #[test]
    fn each_subcommand_accepts_only_its_own_step_flag() {
        assert!(parse(Mode::Store, &words("--amendments 5")).is_err());
        assert!(parse(Mode::History, &words("--transitions 5")).is_err());
        assert_eq!(
            parse(Mode::History, &words("--amendments 5"))
                .unwrap()
                .steps,
            5
        );
    }

    #[test]
    fn bad_numbers_missing_values_and_unknown_flags_are_usage_errors() {
        assert!(parse(Mode::Store, &words("--modules many")).is_err());
        assert!(parse(Mode::Store, &words("--modules")).is_err());
        assert!(parse(Mode::Store, &words("--bogus 1")).is_err());
        assert!(parse(Mode::Store, &words("--modules 0")).is_err());
        assert!(parse(Mode::Store, &words("--transitions 0")).is_err());
        assert!(parse(Mode::Store, &words("--window 0")).is_err());
        assert!(parse(Mode::Store, &words("--seed 9007199254740992")).is_err());
    }

    #[test]
    fn covered_lines_must_fit_fifty_to_four_hundred_per_module() {
        assert!(parse(Mode::Store, &words("--modules 2 --covered-lines 99")).is_err());
        assert!(parse(Mode::Store, &words("--modules 2 --covered-lines 801")).is_err());
        assert!(parse(Mode::Store, &words("--modules 2 --covered-lines 100")).is_ok());
        assert!(parse(Mode::Store, &words("--modules 2 --covered-lines 800")).is_ok());
    }

    #[test]
    fn a_run_name_cannot_escape_the_rig_directory() {
        assert!(parse(Mode::Store, &words("--name ../escape")).is_err());
        assert!(parse(Mode::Store, &words("--name a/b")).is_err());
        assert!(parse(Mode::Store, &words("--name .hidden")).is_err());
        assert!(parse(Mode::Store, &words("--name run_1.a-b")).is_ok());
    }

    #[test]
    fn the_revision_comes_from_the_flag_or_the_binary_name() {
        assert_eq!(
            rev_from_name(Path::new("/e/napl-4cda05c")),
            Some("4cda05c".to_string())
        );
        assert_eq!(rev_from_name(Path::new("/e/napl")), None);
        assert_eq!(rev_from_name(Path::new("/e/napl-default")), None);
        assert_eq!(rev_from_name(Path::new("/e/napl-4CDA05C")), None);
        let flagged = parse(Mode::Store, &words("--napl /e/napl-4cda05c --rev abcdef0")).unwrap();
        assert_eq!(flagged.rev.as_deref(), Some("abcdef0"));
    }

    #[test]
    fn flags_that_take_no_value_are_switches() {
        let config = parse(
            Mode::Store,
            &words("--keep --generate-only --max-seconds 60 --window 5"),
        )
        .unwrap();
        assert!(config.keep && config.generate_only);
        assert_eq!((config.max_seconds, config.window), (Some(60), Some(5)));
    }
}
