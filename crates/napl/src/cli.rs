//! The command line contract: declared grammars, help, and strict parsing.
//!
//! Every command the registry serves declares its full grammar in its
//! [`CommandSpec`]: name, a one-line summary, the exact usage line, and the
//! closed table of flags it accepts, each with arity and meaning. The dispatch
//! loop owns two behaviors ahead of every command, so no command can get them
//! wrong: help is answered before the command runs and is a pure read, and any
//! flag the command's table does not name is a usage error before the command
//! executes. Exit 2 is the pinned usage-error code for the whole binary.
//!
//! The parser behind the contract is clap's builder API, constructed at dispatch
//! from the registry: [`clap_command_for`] turns one [`CommandSpec`] into one
//! `clap::Command`, so the registry stays the single source of grammar and clap
//! is only its execution engine. There are no derive macros and no per-command
//! clap declarations anywhere. clap's own renderings are never emitted: every
//! parse failure is caught and served as the canonical JSON usage error below,
//! byte-shaped by this contract alone. `--flag value` and `--flag=value` reduce
//! to the same normalized argument vector before any command body reads an
//! argument, so the two spellings cannot produce different output. A flag may
//! also declare one short spelling, which normalizes to the same long name;
//! clustering several short flags into one token is outside the contract, so a
//! clustered token is simply an undeclared flag.
//!
//! The registry pre-pass, not clap, is what refuses an undeclared flag: the
//! canonical JSON payload with its nearest-name suggestion is pinned by this
//! contract, and clap normalizes spellings and values behind it.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use clap::{Arg, ArgAction};
use serde_json::{json, Value};

use crate::canon::canonical_bytes;
use crate::error::{error, error_payload, outcome_exit_code, CompilerError, OutcomeCode, Result};
use crate::workspace::require_workspace_root;

/// How many arguments a flag consumes beyond its own token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlagArity {
    /// A bare switch: present or absent, never followed by a value.
    Switch,
    /// A flag that takes exactly one value, as `--name value` or `--name=value`.
    Value,
}

/// One entry in a command's closed flag table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlagSpec {
    pub name: &'static str,
    pub arity: FlagArity,
    pub meaning: &'static str,
    /// The one short spelling this flag also answers to, written with its single
    /// dash, or `None`. A flag has at most one, and clustering several short
    /// flags into a single token is outside the contract.
    pub short: Option<&'static str>,
}

/// A switch flag: present or absent.
pub const fn switch(name: &'static str, meaning: &'static str) -> FlagSpec {
    FlagSpec {
        name,
        arity: FlagArity::Switch,
        meaning,
        short: None,
    }
}

/// A switch flag that also answers to one short spelling, as `-r` does for
/// `--raw-output`. The short form normalizes to the long name before any command
/// body reads an argument, so the two spellings cannot behave differently.
pub const fn switch_short(
    name: &'static str,
    short: &'static str,
    meaning: &'static str,
) -> FlagSpec {
    FlagSpec {
        name,
        arity: FlagArity::Switch,
        meaning,
        short: Some(short),
    }
}

/// A flag that takes one value.
pub const fn value(name: &'static str, meaning: &'static str) -> FlagSpec {
    FlagSpec {
        name,
        arity: FlagArity::Value,
        meaning,
        short: None,
    }
}

/// The `--workspace` flag, declared by every command that resolves a workspace.
pub const WORKSPACE_FLAG: FlagSpec = value(
    "--workspace",
    "the workspace root to operate on, instead of discovering it from the current directory",
);

/// The help flags the dispatch loop answers ahead of every command.
pub const HELP_FLAGS: [&str; 2] = ["--help", "-h"];

/// The flag that prints the toolchain version when it is the whole invocation.
pub const VERSION_FLAG: &str = "--version";

/// Force the human rendering of help, whatever stdout is.
pub const HUMAN_FLAG: &str = "--human";

/// Force the canonical JSON rendering of help, whatever stdout is.
pub const JSON_FLAG: &str = "--json";

/// Which rendering a help answer takes.
///
/// Help speaks human by default and machine on request. A terminal reads the
/// text; a pipe reads the canonical JSON registry byte for byte as it always
/// has, so nothing that parses napl output ever sees prose. Both renderings are
/// built from the one registry, so they can never disagree about a flag.
pub(crate) fn wants_human(args: &[String]) -> bool {
    if args.iter().any(|arg| arg == JSON_FLAG) {
        return false;
    }
    if args.iter().any(|arg| arg == HUMAN_FLAG) {
        return true;
    }
    std::io::IsTerminal::is_terminal(&std::io::stdout())
}

/// Render one help answer under whichever rendering the invocation asks for.
fn help_result(args: &[String], value: Value, human: String) -> CliResult {
    if wants_human(args) {
        return CliResult {
            stdout: human.into_bytes(),
            exit_code: 0,
        };
    }
    ok_bytes(&value)
}

/// The human rendering of `napl help`: the binary's usage line and every
/// registered command with its summary, aligned.
pub fn render_help_all(registry: &[CommandSpec]) -> String {
    let mut listed: Vec<&CommandSpec> = registry.iter().collect();
    listed.sort_by_key(|spec| spec.name);
    let width = listed
        .iter()
        .map(|spec| spec.name.chars().count())
        .max()
        .unwrap_or(0);
    let mut out = format!("usage: {BINARY_USAGE}\n\ncommands:\n");
    for spec in &listed {
        out.push_str(&format!(
            "  {:width$}  {}\n",
            spec.name,
            spec.summary,
            width = width
        ));
    }
    out.push_str(
        "\nrun `napl help <command>` for one command's usage, flags, and a worked example.\n",
    );
    out
}

/// The human rendering of per-command help: the summary, the exact usage line,
/// the flag table with meanings, and the one worked example.
pub fn render_help_command(spec: &CommandSpec) -> String {
    let mut flags: Vec<&FlagSpec> = spec.flags.iter().collect();
    flags.sort_by_key(|flag| flag.name);
    let spellings: Vec<String> = flags
        .iter()
        .map(|flag| {
            let mut spelling = match flag.short {
                Some(short) => format!("{}, {}", short, flag.name),
                None => flag.name.to_string(),
            };
            if flag.arity == FlagArity::Value {
                spelling.push_str(" <value>");
            }
            spelling
        })
        .collect();
    let width = spellings
        .iter()
        .map(|spelling| spelling.chars().count())
        .max()
        .unwrap_or(0);

    let mut out = format!(
        "{}  {}\n\nusage:\n  {}\n",
        spec.name, spec.summary, spec.usage
    );
    if !flags.is_empty() {
        out.push_str("\nflags:\n");
        for (flag, spelling) in flags.iter().zip(spellings.iter()) {
            out.push_str(&format!(
                "  {:width$}  {}\n",
                spelling,
                flag.meaning,
                width = width
            ));
        }
    }
    out.push_str(&format!("\nexample:\n  {}\n", spec.example));
    for (name, contract) in command_contracts(spec.name) {
        out.push_str(&render_contract(name, &contract));
    }
    out
}

/// The exit code every usage error in the binary uses.
pub const USAGE_EXIT_CODE: i32 = 2;

/// The top-level usage line, used when no command was named.
pub const BINARY_USAGE: &str = "napl <command> [arguments]";

/// A command's full declared grammar.
#[derive(Clone, Copy)]
pub struct CommandSpec {
    pub name: &'static str,
    /// One line saying what the command does.
    pub summary: &'static str,
    /// The exact usage line a usage error restates.
    pub usage: &'static str,
    /// The closed table of flags this command accepts.
    pub flags: &'static [FlagSpec],
    /// One worked example: a complete command line a reader can run. It is part
    /// of the declared grammar like everything else here, so the human help
    /// rendering has an example to show without inventing one.
    pub example: &'static str,
    /// True when the command forwards its arguments verbatim to another
    /// program, so its grammar is that program's and strict parsing does not
    /// apply. Help is still answered ahead of it.
    pub passthrough: bool,
    pub run: fn(&Path, &[String]) -> Result<CliResult>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliResult {
    pub stdout: Vec<u8>,
    pub exit_code: i32,
}

pub fn run_cli(cwd: &Path, args: &[String]) -> CliResult {
    match dispatch(cwd, args) {
        Ok(result) => result,
        Err(err) if err.code == OutcomeCode::Usage => {
            emit_usage(&usage_json(None, &err.detail, None, None))
        }
        Err(err) => CliResult {
            stdout: canonical_bytes(&error_payload(&err, false, false)),
            exit_code: outcome_exit_code(err.code),
        },
    }
}

fn dispatch(cwd: &Path, args: &[String]) -> Result<CliResult> {
    if args == [VERSION_FLAG] {
        return Ok(CliResult {
            stdout: format!("napl {}\n", env!("CARGO_PKG_VERSION")).into_bytes(),
            exit_code: 0,
        });
    }
    let registry = crate::registry();
    let Some(command) = command_word(args) else {
        if args.iter().any(|arg| is_help_token(arg)) {
            return Ok(help_result(
                args,
                help_all_json(&registry),
                render_help_all(&registry),
            ));
        }
        return Ok(emit_usage(&usage_json(
            None,
            "no command given",
            None,
            None,
        )));
    };
    if command == "help" {
        return Ok(help_command_or_all(&registry, args));
    }
    let Some(spec) = registry.iter().find(|spec| spec.name == command).copied() else {
        let names = command_names(&registry);
        return Ok(emit_usage(&usage_json(
            None,
            &format!("unknown command {command:?}"),
            Some(&command),
            nearest(&command, &names).as_deref(),
        )));
    };
    if wants_help(&spec, args) {
        return Ok(help_result(
            args,
            help_command_json(&spec),
            render_help_command(&spec),
        ));
    }
    let arguments: Vec<String> = if spec.passthrough {
        args.to_vec()
    } else {
        if let Some(problem) = strict_parse(&spec, args) {
            return Ok(emit_usage(&problem));
        }
        match normalize_arguments(&spec, args) {
            Ok(normalized) => normalized,
            Err(problem) => return Ok(emit_usage(&problem)),
        }
    };
    if let Some(answered) = crate::requires::guard(spec.name, cwd, &arguments) {
        return Ok(answered);
    }
    match (spec.run)(cwd, &arguments) {
        Err(err) if err.code == OutcomeCode::Usage => Ok(emit_usage(&usage_json(
            Some(&spec),
            &err.detail,
            None,
            None,
        ))),
        other => other,
    }
}

/// Judge one written `napl` invocation against the live command grammar without
/// running anything: the command word must be declared and every flag it carries
/// must be one the command's own table declares. This is what keeps a published
/// example from rotting past the grammar it demonstrates.
pub fn check_invocation(line: &str) -> std::result::Result<(), String> {
    let tokens = tokenize_invocation(line)?;
    let mut tokens = tokens.into_iter();
    match tokens.next().as_deref() {
        Some("napl") => {}
        other => return Err(format!("the invocation names {other:?} rather than napl")),
    }
    let args: Vec<String> = tokens.collect();
    let registry = crate::registry();
    let Some(command) = command_word(&args) else {
        if args.iter().any(|arg| is_help_token(arg)) {
            return Ok(());
        }
        return Err("the invocation names no command".to_string());
    };
    if command == "help" {
        return Ok(());
    }
    let Some(spec) = registry.iter().find(|spec| spec.name == command).copied() else {
        return Err(format!("unknown command {command:?}"));
    };
    if spec.passthrough || wants_help(&spec, &args) {
        return Ok(());
    }
    match strict_parse(&spec, &args) {
        Some(problem) => Err(problem["detail"]
            .as_str()
            .unwrap_or("the invocation does not parse")
            .to_string()),
        None => Ok(()),
    }
}

/// Split a written command line into tokens, honoring single and double quotes
/// so a jq expression written the way a reader would type it stays one argument.
fn tokenize_invocation(line: &str) -> std::result::Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut open: Option<char> = None;
    let mut started = false;
    for ch in line.chars() {
        match open {
            Some(quote) if ch == quote => open = None,
            Some(_) => current.push(ch),
            None if ch == '\'' || ch == '"' => {
                open = Some(ch);
                started = true;
            }
            None if ch.is_whitespace() => {
                if started {
                    out.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            None => {
                current.push(ch);
                started = true;
            }
        }
    }
    if open.is_some() {
        return Err("the invocation has an unclosed quote".to_string());
    }
    if started {
        out.push(current);
    }
    Ok(out)
}

/// The first non-flag token, which names the command. Flag values are skipped
/// so `napl --workspace /w status` still names `status`.
fn command_word(args: &[String]) -> Option<String> {
    positionals_from(args, 0).into_iter().next()
}

fn is_help_token(arg: &str) -> bool {
    HELP_FLAGS.contains(&arg)
}

/// True when a help flag appears among the command's arguments. Flag values are
/// skipped, so a `-h` that is the value of a declared flag is not a help request.
fn wants_help(spec: &CommandSpec, args: &[String]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            return false;
        }
        if is_help_token(arg) {
            return true;
        }
        if let Some(flag) = declared_flag(spec, arg) {
            if flag.arity == FlagArity::Value && !arg.contains('=') {
                index += 2;
                continue;
            }
        }
        index += 1;
    }
    false
}

/// The flag table entry an argument names, if the command declares it, under
/// either its long spelling or its one short spelling.
fn declared_flag(spec: &CommandSpec, arg: &str) -> Option<&'static FlagSpec> {
    let name = arg.split('=').next().unwrap_or(arg);
    spec.flags
        .iter()
        .find(|flag| flag.name == name || flag.short == Some(name))
}

/// Refuse any `--flag` the command's table does not name, before it executes.
///
/// The refusal names the unknown flag, lists the valid ones, suggests the
/// nearest declared flag when one is close, and restates the exact usage line,
/// so the error itself teaches the grammar.
fn strict_parse(spec: &CommandSpec, args: &[String]) -> Option<Value> {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            return None;
        }
        if !arg.starts_with('-') || arg == "-" {
            index += 1;
            continue;
        }
        if is_help_token(arg.split('=').next().unwrap_or(arg)) {
            index += 1;
            continue;
        }
        match declared_flag(spec, arg) {
            Some(flag) => {
                if flag.arity == FlagArity::Value && !arg.contains('=') {
                    if index + 1 >= args.len() {
                        return Some(usage_json(
                            Some(spec),
                            &format!("{} needs a value", flag.name),
                            None,
                            None,
                        ));
                    }
                    index += 2;
                    continue;
                }
                if flag.arity == FlagArity::Switch && arg.contains('=') {
                    return Some(usage_json(
                        Some(spec),
                        &format!("{} takes no value", flag.name),
                        None,
                        None,
                    ));
                }
                index += 1;
            }
            None => {
                let unknown = arg.split('=').next().unwrap_or(arg).to_string();
                let names: Vec<String> = spec
                    .flags
                    .iter()
                    .map(|flag| flag.name.to_string())
                    .collect();
                return Some(usage_json(
                    Some(spec),
                    &format!("unknown flag {unknown:?} for command {:?}", spec.name),
                    Some(&unknown),
                    nearest(&unknown, &names).as_deref(),
                ));
            }
        }
    }
    None
}

/// The clap argument id the operands of a command collect under. It is not a
/// spelling any user types; the leading underscores keep it out of the flag
/// namespace the registry declares.
const OPERANDS: &str = "__operands";

/// The `clap::Command` one registry entry declares, constructed here and nowhere
/// else. Every fact comes from the [`CommandSpec`]: the name, the summary, the
/// exact usage line, and the closed flag table with each flag's arity. clap's own
/// help and error output is disabled, because the contract renders both itself.
///
/// Value flags accept hyphen-leading values, because the value of a declared flag
/// is a value and never a flag to validate. Operands deliberately do not: a
/// permissive operand would swallow `--flag=value` whole and hand a command a
/// spelling that must parse as a flag, so `-` for stdin stays an operand by being
/// a value clap already accepts, and anything genuinely hyphen-leading is written
/// after `--`, which the grammar takes as the operand escape.
pub fn clap_command_for(spec: &CommandSpec) -> clap::Command {
    let mut command = clap::Command::new(spec.name)
        .no_binary_name(true)
        .disable_help_flag(true)
        .disable_help_subcommand(true)
        .disable_version_flag(true)
        .about(spec.summary)
        .override_usage(spec.usage);
    for flag in spec.flags {
        let id = flag_id(flag.name);
        let mut arg = Arg::new(id).long(id).help(flag.meaning);
        if let Some(letter) = flag.short.and_then(|short| short.chars().nth(1)) {
            arg = arg.short(letter);
        }
        command = command.arg(match flag.arity {
            FlagArity::Switch => arg.action(ArgAction::SetTrue),
            FlagArity::Value => arg
                .action(ArgAction::Append)
                .num_args(1)
                .allow_hyphen_values(true)
                .value_name("value"),
        });
    }
    command.arg(Arg::new(OPERANDS).num_args(0..).value_name("arguments"))
}

/// The whole registry as one clap command tree: the binary with one subcommand
/// per registered command. This is what `napl completions` generates from, so a
/// completion script is derived from the same declarations help and parsing use
/// and can never drift from them.
pub fn clap_root(registry: &[CommandSpec]) -> clap::Command {
    let mut listed: Vec<&CommandSpec> = registry.iter().collect();
    listed.sort_by_key(|spec| spec.name);
    let mut root = clap::Command::new("napl")
        .disable_help_flag(true)
        .disable_help_subcommand(true)
        .disable_version_flag(true)
        .override_usage(BINARY_USAGE);
    for spec in listed {
        root = root.subcommand(clap_command_for(spec).no_binary_name(false));
    }
    root
}

/// The clap argument id for a declared flag: its spelling without the dashes,
/// which is also the long spelling clap registers, so `--old-string` is the only
/// way to write it and the id never invents a second name.
fn flag_id(name: &'static str) -> &'static str {
    name.trim_start_matches('-')
}

/// Parse a command's arguments with clap and reduce them to one normalized
/// vector: the command word, then every operand in order, then every flag in
/// declared order as a separated `--name value` pair.
///
/// Reduction is where the conventional spellings converge. `--module=leaf` and
/// `--module leaf` both arrive here as different tokens and both leave as the
/// same two, so a command body reads one shape and byte-identical output for the
/// two spellings is a property of the parser rather than a promise each command
/// keeps. Failure is the canonical JSON usage error, never clap's rendering.
fn normalize_arguments(
    spec: &CommandSpec,
    args: &[String],
) -> std::result::Result<Vec<String>, Value> {
    let (word, rest) = split_command_word(args);
    let matches = clap_command_for(spec)
        .try_get_matches_from(rest)
        .map_err(|err| clap_usage(spec, args, &err))?;
    let mut out: Vec<String> = vec![word];
    if let Some(values) = matches.get_many::<String>(OPERANDS) {
        out.extend(values.cloned());
    }
    for flag in spec.flags {
        let id = flag_id(flag.name);
        match flag.arity {
            FlagArity::Switch => {
                if matches.get_flag(id) {
                    out.push(flag.name.to_string());
                }
            }
            FlagArity::Value => {
                if let Some(values) = matches.get_many::<String>(id) {
                    for given in values {
                        out.push(flag.name.to_string());
                        out.push(given.clone());
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Split the command word out of the arguments, leaving what clap parses.
///
/// The command word is the first operand, which is not always the first token: a
/// flag the command declares may precede it, as in `napl --workspace /w status`.
fn split_command_word(args: &[String]) -> (String, Vec<String>) {
    let mut rest: Vec<String> = Vec::new();
    let mut word: Option<String> = None;
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        if word.is_none() && !is_flag(arg) && arg != "--" {
            word = Some(arg.clone());
            continue;
        }
        rest.push(arg.clone());
        if word.is_none() && is_flag(arg) && !is_switch(arg) && !arg.contains('=') {
            if let Some(value) = iter.next() {
                rest.push(value.clone());
            }
        }
    }
    (word.unwrap_or_default(), rest)
}

/// Translate one clap parse failure into the canonical JSON usage error.
///
/// Nothing clap wrote is read: the outcome is classified by kind and the detail
/// is this contract's own sentence, so the bytes a caller sees are the bytes the
/// contract pins whatever clap's messages say this release.
fn clap_usage(spec: &CommandSpec, args: &[String], err: &clap::Error) -> Value {
    use clap::error::ErrorKind;
    if matches!(
        err.kind(),
        ErrorKind::UnknownArgument | ErrorKind::InvalidSubcommand | ErrorKind::NoEquals
    ) {
        let unknown = undeclared_token(spec, args);
        let names: Vec<String> = spec
            .flags
            .iter()
            .map(|flag| flag.name.to_string())
            .collect();
        return usage_json(
            Some(spec),
            &format!("unknown flag {unknown:?} for command {:?}", spec.name),
            Some(&unknown),
            nearest(&unknown, &names).as_deref(),
        );
    }
    let detail = match err.kind() {
        ErrorKind::InvalidValue | ErrorKind::TooFewValues | ErrorKind::WrongNumberOfValues => {
            "a declared flag was given no value, or a value its grammar does not accept"
        }
        ErrorKind::MissingRequiredArgument => "a required argument is missing",
        ErrorKind::TooManyValues => "a declared flag was given more values than it accepts",
        ErrorKind::ArgumentConflict => "two of the given arguments cannot be used together",
        ErrorKind::InvalidUtf8 => "an argument is not valid UTF-8",
        _ => "the arguments do not parse under this command's declared grammar",
    };
    usage_json(Some(spec), detail, None, None)
}

/// The first `--` token the command's table does not declare, which is the token
/// a caller means when clap reports an unknown argument. Falling back to the
/// whole failing invocation would name nothing, so an absent token reads as the
/// empty spelling and the suggestion machinery simply finds nothing near it.
fn undeclared_token(spec: &CommandSpec, args: &[String]) -> String {
    for arg in args {
        if arg == "--" {
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            continue;
        }
        let name = arg.split('=').next().unwrap_or(arg);
        if is_help_token(name) {
            continue;
        }
        if declared_flag(spec, name).is_none() {
            return name.to_string();
        }
    }
    String::new()
}

/// The nearest candidate by edit distance, when one is close enough to mean it.
fn nearest(given: &str, candidates: &[String]) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for candidate in candidates {
        let distance = edit_distance(given, candidate);
        if best.as_ref().is_none_or(|(seen, _)| distance < *seen) {
            best = Some((distance, candidate.clone()));
        }
    }
    let (distance, candidate) = best?;
    let ceiling = std::cmp::max(2, given.chars().count() / 3);
    (distance <= ceiling).then_some(candidate)
}

/// Levenshtein distance over characters.
fn edit_distance(left: &str, right: &str) -> usize {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current: Vec<usize> = vec![0; right.len() + 1];
    for (i, l) in left.iter().enumerate() {
        current[0] = i + 1;
        for (j, r) in right.iter().enumerate() {
            let cost = usize::from(l != r);
            current[j + 1] = std::cmp::min(
                std::cmp::min(current[j] + 1, previous[j + 1] + 1),
                previous[j] + cost,
            );
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

fn command_names(registry: &[CommandSpec]) -> Vec<String> {
    let mut names: Vec<String> = registry.iter().map(|spec| spec.name.to_string()).collect();
    names.sort();
    names.dedup();
    names
}

/// `napl help` and `napl help <command>`.
fn help_command_or_all(registry: &[CommandSpec], args: &[String]) -> CliResult {
    let topic = positionals_from(args, 1).into_iter().next();
    let Some(topic) = topic else {
        return help_result(args, help_all_json(registry), render_help_all(registry));
    };
    match registry.iter().find(|spec| spec.name == topic) {
        Some(spec) => help_result(args, help_command_json(spec), render_help_command(spec)),
        None => {
            let names = command_names(registry);
            emit_usage(&usage_json(
                None,
                &format!("unknown command {topic:?}"),
                Some(&topic),
                nearest(&topic, &names).as_deref(),
            ))
        }
    }
}

/// The canonical body `napl help` prints: every registered command with its
/// one-line summary.
pub fn help_all_json(registry: &[CommandSpec]) -> Value {
    let mut listed: Vec<&CommandSpec> = registry.iter().collect();
    listed.sort_by_key(|spec| spec.name);
    let commands: Vec<Value> = listed
        .iter()
        .map(|spec| {
            json!({
                "name": spec.name,
                "summary": spec.summary,
                "usage": spec.usage,
            })
        })
        .collect();
    json!({
        "commands": commands,
        "contractVersion": crate::version::CONTRACT_VERSION,
        "usage": BINARY_USAGE,
    })
}

/// The canonical body per-command help prints: the summary, the exact usage
/// line, the closed flag table with arity and meaning, and any structured
/// contract the command's flags carry.
pub fn help_command_json(spec: &CommandSpec) -> Value {
    let mut out = json!({
        "command": spec.name,
        "contractVersion": crate::version::CONTRACT_VERSION,
        "flags": flag_table_json(spec),
        "summary": spec.summary,
        "usage": spec.usage,
    });
    if let Some(object) = out.as_object_mut() {
        for (name, contract) in command_contracts(spec.name) {
            object.insert(name.to_string(), contract);
        }
    }
    out
}

/// The structured contracts a command's flags carry, served by help exactly as a
/// refusal serves them.
///
/// A contract learnable only from a refusal is a contract learned by trial and
/// error. `help add` serves the same complete attribution map contract and worked
/// example a bad `--attribution` file earns, and the capture verbs serve the
/// `--ref` contract the same way, so the grammar is readable before the first
/// attempt rather than after it.
fn command_contracts(name: &str) -> Vec<(&'static str, Value)> {
    match name {
        "add" => vec![("attributionMap", crate::attribution::map_contract())],
        "edit" | "write" => vec![("reference", crate::capture::ref_contract())],
        _ => Vec::new(),
    }
}

/// The human rendering of a structured contract: every field with its meaning
/// and the one complete worked example, so the two renderings teach the same
/// grammar from the same source.
fn render_contract(title: &str, contract: &Value) -> String {
    let mut out = format!("\n{title}:\n");
    if let Some(shape) = contract["shape"].as_str() {
        out.push_str(&format!("  shape: {shape}\n"));
    }
    if let Some(spellings) = contract["spellings"].as_str() {
        out.push_str(&format!("  spellings: {spellings}\n"));
    }
    for field in contract["fields"].as_array().into_iter().flatten() {
        let required = if field["required"].as_bool().unwrap_or(false) {
            "required"
        } else {
            "optional"
        };
        out.push_str(&format!(
            "  {} ({})  {}\n",
            field["name"].as_str().unwrap_or_default(),
            required,
            field["meaning"].as_str().unwrap_or_default()
        ));
    }
    let example = match &contract["example"] {
        Value::String(text) => text.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    };
    out.push_str("\n  example:\n");
    for line in example.lines() {
        out.push_str(&format!("    {line}\n"));
    }
    out
}

fn flag_table_json(spec: &CommandSpec) -> Vec<Value> {
    let mut flags: Vec<&FlagSpec> = spec.flags.iter().collect();
    flags.sort_by_key(|flag| flag.name);
    flags
        .iter()
        .map(|flag| {
            json!({
                "arity": match flag.arity {
                    FlagArity::Switch => 0,
                    FlagArity::Value => 1,
                },
                "meaning": flag.meaning,
                "name": flag.name,
                "short": flag.short.map_or(Value::Null, |short| json!(short)),
            })
        })
        .collect()
}

/// The canonical body of a usage error: what was wrong, the exact usage line,
/// the valid flags, and the nearest declared flag when one is close.
pub fn usage_json(
    spec: Option<&CommandSpec>,
    detail: &str,
    unknown: Option<&str>,
    suggestion: Option<&str>,
) -> Value {
    let mut payload = serde_json::Map::new();
    payload.insert(
        "contractVersion".into(),
        json!(crate::version::CONTRACT_VERSION),
    );
    payload.insert("detail".into(), json!(detail));
    payload.insert("exitCode".into(), json!(USAGE_EXIT_CODE));
    payload.insert("outcome".into(), json!("usage"));
    match spec {
        Some(spec) => {
            payload.insert("command".into(), json!(spec.name));
            payload.insert("usage".into(), json!(spec.usage));
            payload.insert("validFlags".into(), json!(flag_table_json(spec)));
        }
        None => {
            payload.insert("command".into(), Value::Null);
            payload.insert("usage".into(), json!(BINARY_USAGE));
            payload.insert(
                "validCommands".into(),
                json!(command_names(&crate::registry())),
            );
        }
    }
    payload.insert(
        "unknown".into(),
        unknown.map_or(Value::Null, |name| json!(name)),
    );
    payload.insert(
        "suggestion".into(),
        suggestion.map_or(Value::Null, |name| json!(name)),
    );
    Value::Object(payload)
}

/// Write a usage error to stderr as canonical JSON and exit with the pinned
/// usage-error code. Nothing goes to stdout, so a caller piping output never
/// mistakes a refusal for a result.
fn emit_usage(payload: &Value) -> CliResult {
    let bytes = canonical_bytes(payload);
    let stderr = std::io::stderr();
    let mut lock = stderr.lock();
    let _ = lock.write_all(&bytes);
    let _ = lock.flush();
    CliResult {
        stdout: Vec::new(),
        exit_code: USAGE_EXIT_CODE,
    }
}

/// The canonical body of a prerequisite refusal: a command whose meaning requires
/// a committed head, run in a workspace that has none.
///
/// An empty success shape would be a lie here, because nothing was compared: the
/// payload names what is missing and the exact sequence that creates it, from
/// `napl init` through writing a prompt beside `.napl`, `add`, and `commit`.
pub fn prerequisite_json(command: &str) -> Value {
    json!({
        "command": command,
        "contractVersion": crate::version::CONTRACT_VERSION,
        "detail": format!(
            "{command} needs a committed head to compare against, and this workspace has none"
        ),
        "exitCode": USAGE_EXIT_CODE,
        "missing": "head",
        "outcome": "prerequisite",
        "sequence": [
            {
                "command": "napl init",
                "step": "init",
            },
            {
                "command": "napl write <name>.napl < prompt",
                "step": "prompt",
            },
            {
                "command": "napl add --module <name>",
                "step": "add",
            },
            {
                "command": "napl commit --staged <record>",
                "step": "commit",
            },
        ],
    })
}

/// Write a prerequisite refusal to stderr as canonical JSON under the pinned
/// usage-error code, so a caller piping stdout never reads a refusal as a result.
pub fn emit_prerequisite(command: &str) -> CliResult {
    emit_usage(&prerequisite_json(command))
}

fn ok_bytes(value: &Value) -> CliResult {
    CliResult {
        stdout: canonical_bytes(value),
        exit_code: 0,
    }
}

pub(crate) fn ok(value: &Value) -> Result<CliResult> {
    Ok(ok_bytes(value))
}

/// A usage failure raised from inside a command body: a missing required flag,
/// a missing positional, a malformed value. It carries the pinned usage code and
/// the dispatch loop restates the command's exact usage line around it.
pub(crate) fn usage(detail: &str) -> CompilerError {
    error(OutcomeCode::Usage, detail.to_string())
}

pub(crate) fn resolve_workspace(cwd: &Path, args: &[String]) -> Result<PathBuf> {
    match flag(args, "--workspace")? {
        Some(explicit) => Ok(PathBuf::from(explicit)),
        None => require_workspace_root(cwd),
    }
}

fn is_flag(arg: &str) -> bool {
    arg.starts_with("--")
}

/// True when a flag name is declared as a switch by some command in the
/// registry, so the argument walk knows it consumes no value. Switch names are
/// unique across the registry by construction; a name declared as a switch
/// anywhere is a switch everywhere.
fn is_switch(arg: &str) -> bool {
    let name = arg.split('=').next().unwrap_or(arg);
    if HELP_FLAGS.contains(&name) || name == HUMAN_FLAG || name == JSON_FLAG {
        return true;
    }
    crate::registry().iter().any(|spec| {
        spec.flags
            .iter()
            .any(|flag| flag.name == name && flag.arity == FlagArity::Switch)
    })
}

pub(crate) fn positional(args: &[String], index: usize) -> Result<String> {
    positionals_from(args, 0)
        .get(index)
        .cloned()
        .ok_or_else(|| usage(&format!("missing positional argument {index}")))
}

pub(crate) fn positionals_from(args: &[String], skip: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if is_flag(arg) {
            if !is_switch(arg) && !arg.contains('=') {
                iter.next();
            }
            continue;
        }
        out.push(arg.clone());
    }
    out.into_iter().skip(skip).collect()
}

pub(crate) fn has_switch(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg == name)
}

pub(crate) fn flag(args: &[String], name: &str) -> Result<Option<String>> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == name {
            return iter
                .next()
                .cloned()
                .map(Some)
                .ok_or_else(|| usage(&format!("{name} needs a value")));
        }
        if let Some(value) = arg.strip_prefix(&format!("{name}=")) {
            return Ok(Some(value.to_string()));
        }
    }
    Ok(None)
}

pub(crate) fn repeated_flag(args: &[String], name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == name {
            if let Some(value) = iter.next() {
                out.push(value.clone());
            }
        } else if let Some(value) = arg.strip_prefix(&format!("{name}=")) {
            out.push(value.to_string());
        }
    }
    out
}

pub(crate) fn require_flag(args: &[String], name: &str) -> Result<String> {
    flag(args, name)?.ok_or_else(|| usage(&format!("{name} is required")))
}
