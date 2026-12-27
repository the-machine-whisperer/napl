//! `napl q` and the query module's command table.
//!
//! `napl q` is shaped exactly like jq and IS jq: expressions are evaluated by an
//! embedded jq engine (the jaq crate) against the canonical document, stdin, or
//! a JSON file. Everything here is a pure read over committed records: no store
//! writes, no locks, no clock, no randomness, no network. Impure builtins are
//! refused at expression compile time so an expression is a pure function of its
//! input; a compiled-in 64 MiB output ceiling surfaces as `resource-limit`.

use std::io::Read as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use jaq_core::load::{Arena, Error as LoadError, File, Loader};
use jaq_core::{data, unwrap_valr, Compiler, Ctx, Vars};
use jaq_json::Val;
use serde_json::{json, Value};

use crate::canon::canonical_bytes;
use crate::cli::{
    flag, has_switch, resolve_workspace, switch, switch_short, value, CliResult, CommandSpec,
    FlagSpec, WORKSPACE_FLAG,
};
use crate::document::build_document_for;
use crate::error::Result;
use crate::records::Audience;

/// The compiled-in output ceiling: exceeding it is `resource-limit`.
pub const OUTPUT_CEILING_BYTES: usize = 64 * 1024 * 1024;

/// Switches `napl q` accepts after the command word. They are not operands, so
/// the argv grammar keeps its exactly-three forms and one-input rule. The short
/// spellings `-r` and `-c` normalize to `--raw-output` and `--compact-output`
/// before this body sees it, so only the long names appear here.
const Q_SWITCHES: [&str; 4] = [
    "--compact-output",
    "--raw-output",
    "--shareable",
    "--working-tree",
];

/// Impure builtins the argv pre-scan names explicitly, so a well-known name is
/// refused with a message that names it. These mirror the prompt's enumerated
/// list; the real guarantee is the reachability filter below, which removes
/// every impure builtin from the compiled set regardless of this list.
const IMPURE_BUILTINS: [&str; 7] = [
    "env",
    "now",
    "input",
    "inputs",
    "debug",
    "stderr",
    "input_line_number",
];

/// Native jaq-std filters that read the clock, timezone, or environment, or that
/// perform I/O. They are removed from the compiled filter set by construction so
/// an expression is a pure function of its input (P1): a jaq-std upgrade cannot
/// silently reintroduce a leak because a removed name is simply undefined at
/// compile time. `input`/`inputs` are never chained in the first place (they live
/// in `jaq_std::input::funs`, which needs an inputs iterator this engine does not
/// provide), and `input_line_number`/`$ENV` are likewise never registered.
pub(crate) const IMPURE_FUNS: [&str; 6] = [
    "env",
    "now",
    "localtime",
    "strflocaltime",
    "debug_empty",
    "stderr_empty",
];

/// Standard-library definitions built on the impure native funs above (they do
/// stderr I/O), removed from the compiled definition set for the same reason so
/// the surviving defs never reference a fun that is no longer registered.
pub(crate) const IMPURE_DEFS: [&str; 3] = ["debug", "stderr", "halt_error"];

/// The one rendering `--output` names. Anything else is a usage error, because
/// the flag is a reading of the store rather than an open format negotiation.
const MARKDOWN_OUTPUT: &str = "markdown";

const Q_FLAGS: &[FlagSpec] = &[
    switch_short(
        "--compact-output",
        "-c",
        "accepted as a synonym of the default output, which is already one compact value per line",
    ),
    switch_short(
        "--raw-output",
        "-r",
        "emit string results as their raw contents, exactly as jq does",
    ),
    value(
        "--output",
        "render the selected modules' docs as one markdown envelope instead of JSON results",
    ),
    switch("--working-tree", "read the working tree's prompts instead of the committed records"),
    switch(
        "--shareable",
        "leave out every local-only record, such as an unshared draft, as napl serve does",
    ),
    WORKSPACE_FLAG,
];

const PROMPT_FLAGS: &[FlagSpec] = &[
    switch("--allow-stale", "materialize even where the mapping reads stale"),
    switch("--bytes", "emit the selected bytes alone, without the surrounding prose"),
    switch("--no-laws", "omit the module's standing laws from the materialized prompt"),
    switch("--working-tree", "read the working tree's prompts instead of the committed records"),
    WORKSPACE_FLAG,
];

const CHECK_FLAGS: &[FlagSpec] = &[
    switch(
        "--lines",
        "also list the body lines claims count by, with the number promptLines uses and the file line",
    ),
    WORKSPACE_FLAG,
];

/// The command table the `query` module contributes to the derived registry.
///
/// Each entry declares its summary, exact usage line, and closed flag table, so
/// the dispatch loop can answer help and refuse undeclared flags without the
/// query commands parsing arguments of their own.
pub fn commands() -> &'static [CommandSpec] {
    &[
        CommandSpec {
            name: "q",
            example: "napl q '.modules[].name'",
            summary: "evaluate a jq expression over the canonical document",
            usage: "napl q <expression> [<input-file>|-] [-c|--compact-output] [-r|--raw-output] [--output=markdown] [--working-tree] [--shareable]",
            flags: Q_FLAGS,
            passthrough: false,
            run: run_q,
        },
        CommandSpec {
            name: "prompt",
            example: "napl q '.modules[] | select(.name==\"leaf\")' | napl prompt",
            summary: "materialize the specification prose and pinned cases a selection names",
            usage: "napl prompt [--no-laws] [--allow-stale] [--working-tree] [--bytes] < selection",
            flags: PROMPT_FLAGS,
            passthrough: false,
            run: crate::promptbuild::run_prompt,
        },
        CommandSpec {
            name: "p",
            example: "napl q '.modules[] | select(.name==\"leaf\")' | napl p",
            summary: "the short spelling of napl prompt",
            usage: "napl p [--no-laws] [--allow-stale] [--working-tree] [--bytes] < selection",
            flags: PROMPT_FLAGS,
            passthrough: false,
            run: crate::promptbuild::run_prompt,
        },
        CommandSpec {
            name: "check",
            example: "napl check crates/leaf/leaf.napl",
            summary: "report what would stop a prompt file from being added",
            usage: "napl check <prompt-path> [--lines]",
            flags: CHECK_FLAGS,
            passthrough: false,
            run: crate::check::run_check,
        },
    ]
}

/// Where `napl q` reads its input.
enum Input {
    Stdin,
    File(PathBuf),
}

fn run_q(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let (expr, input) = match parse_argv(args) {
        Ok(parsed) => parsed,
        Err(msg) => return Ok(fail(2, "usage", &msg)),
    };
    if let Some(builtin) = refused_builtin(&expr) {
        return Ok(fail(
            3,
            "expression",
            &format!("impure builtin {builtin:?} is not permitted"),
        ));
    }
    let markdown = match flag(args, "--output")? {
        Some(rendering) if rendering == MARKDOWN_OUTPUT => true,
        Some(rendering) => {
            return Ok(fail(
                2,
                "usage",
                &format!("unknown output rendering {rendering:?}: --output names {MARKDOWN_OUTPUT}"),
            ))
        }
        None => false,
    };
    if markdown {
        if input.is_some() {
            return Ok(fail(2, "usage", MARKDOWN_READS_THE_STORE));
        }
        let workspace = resolve_workspace(cwd, args)?;
        let working_tree = has_switch(args, "--working-tree");
        let document = build_document_for(&workspace, working_tree, audience(args))?;
        return run_markdown(&workspace, &expr, &document, working_tree);
    }
    let input_bytes = match &input {
        None => {
            let workspace = resolve_workspace(cwd, args)?;
            let working_tree = has_switch(args, "--working-tree");
            canonical_bytes(&build_document_for(
                &workspace,
                working_tree,
                audience(args),
            )?)
        }
        Some(Input::Stdin) => {
            let mut buf = Vec::new();
            if std::io::stdin().read_to_end(&mut buf).is_err() {
                return Ok(fail(4, "input", "could not read stdin"));
            }
            buf
        }
        Some(Input::File(path)) => match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) => return Ok(fail(4, "input", &format!("{}: {e}", path.display()))),
        },
    };
    let raw = has_switch(args, "--raw-output");
    match evaluate(&expr, &input_bytes, raw) {
        Ok(out) => Ok(CliResult {
            stdout: out,
            exit_code: 0,
        }),
        Err((code, kind, msg)) => Ok(fail(code, kind, &msg)),
    }
}

fn audience(args: &[String]) -> Audience {
    if has_switch(args, "--shareable") {
        Audience::Shared
    } else {
        Audience::Local
    }
}

/// The detail a markdown invocation carrying an input operand is refused with:
/// rendering docs is a reading of the store, never a jq transformation of bytes
/// somebody piped in.
const MARKDOWN_READS_THE_STORE: &str =
    "--output=markdown renders the canonical document and takes no input operand: it is a reading of the store, not a transformation of stdin or a file";

/// Render the docs envelope for whatever the expression selects, resolving fence
/// anchors against the same bytes the document was read from.
fn run_markdown(
    workspace: &Path,
    expr: &str,
    document: &Value,
    working_tree: bool,
) -> Result<CliResult> {
    let bytes = canonical_bytes(document);
    let values = match evaluate_values(expr, &bytes) {
        Ok(values) => values,
        Err((code, kind, msg)) => return Ok(fail(code, kind, &msg)),
    };
    let selected = match crate::docs::select_modules(&values) {
        Ok(selected) => selected,
        Err(msg) => return Ok(fail(2, "usage", &msg)),
    };
    let envelope =
        crate::docs::build_envelope(workspace, &document["head"], &selected, working_tree)?;
    Ok(CliResult {
        stdout: canonical_bytes(&envelope),
        exit_code: 0,
    })
}

/// The detail an expression that imports or includes a module or a data file is
/// refused with: loading one would read a file the caller chose.
const NO_MODULES: &str =
    "import and include are not permitted: napl q evaluates the expression alone and reads no file";

/// The compiled filter for one expression, with every impure builtin removed
/// from the definition and function sets by construction.
fn compile_filter<'a>(
    expr: &'a str,
    arena: &'a Arena,
) -> std::result::Result<
    jaq_core::Filter<data::JustLut<Val>>,
    (i32, &'static str, String),
> {
    let defs = jaq_core::defs()
        .chain(jaq_std::defs().filter(|d| !IMPURE_DEFS.contains(&d.name)))
        .chain(jaq_json::defs());
    let funs = jaq_core::funs()
        .chain(jaq_std::funs().filter(|f| !IMPURE_FUNS.contains(&f.0)))
        .chain(jaq_json::funs());
    let loader = Loader::new(defs);
    let modules = loader
        .load(arena, File { code: expr, path: () })
        .map_err(|errs| {
            let loads = errs.iter().any(|(_, err)| matches!(err, LoadError::Io(_)));
            if loads {
                (3, "expression", NO_MODULES.to_string())
            } else {
                (3, "expression", format!("invalid expression: {errs:?}"))
            }
        })?;
    jaq_core::load::import(&modules, |_| Err(String::new()))
        .map_err(|_| (3, "expression", NO_MODULES.to_string()))?;
    Compiler::default()
        .with_funs(funs)
        .compile(modules)
        .map_err(|errs| (3, "expression", format!("invalid expression: {errs:?}")))
}

/// Evaluate the expression and collect its results as JSON values, the shape the
/// envelope classifies rather than re-parses out of emitted bytes.
fn evaluate_values(
    expr: &str,
    input_bytes: &[u8],
) -> std::result::Result<Vec<Value>, (i32, &'static str, String)> {
    let arena = Arena::default();
    let filter = compile_filter(expr, &arena)?;
    let mut out: Vec<Value> = Vec::new();
    for input in jaq_json::read::parse_many(input_bytes) {
        let input = input.map_err(|e| (4, "input", format!("invalid input: {e:?}")))?;
        let ctx = Ctx::<data::JustLut<Val>>::new(&filter.lut, Vars::new([]));
        for result in filter.id.run((ctx, input)).map(unwrap_valr) {
            let value = result.map_err(|e| (5, "runtime", format!("runtime error: {e:?}")))?;
            let mut buf: Vec<u8> = Vec::new();
            let _ = jaq_json::write::write(&mut buf, &jaq_json::write::Pp::default(), 0, &value);
            out.push(serde_json::from_slice(&buf).unwrap_or(Value::Null));
        }
    }
    Ok(out)
}

/// Evaluate the expression over one JSON value or a stream of values, emitting
/// each result canonically, one per line, under the output ceiling.
fn evaluate(
    expr: &str,
    input_bytes: &[u8],
    raw: bool,
) -> std::result::Result<Vec<u8>, (i32, &'static str, String)> {
    let arena = Arena::default();
    let filter = compile_filter(expr, &arena)?;

    let mut out: Vec<u8> = Vec::new();
    for input in jaq_json::read::parse_many(input_bytes) {
        let input = input.map_err(|e| (4, "input", format!("invalid input: {e:?}")))?;
        let ctx = Ctx::<data::JustLut<Val>>::new(&filter.lut, Vars::new([]));
        for result in filter.id.run((ctx, input)).map(unwrap_valr) {
            let value =
                result.map_err(|e| (5, "runtime", format!("runtime error: {e:?}")))?;
            let line = serialize(&value, raw);
            if out.len() + line.len() > OUTPUT_CEILING_BYTES {
                return Err((23, "resource-limit", "output exceeds the 64 MiB ceiling".into()));
            }
            out.extend_from_slice(&line);
        }
    }
    Ok(out)
}

/// Canonically serialize one jaq value: sorted keys, one trailing newline. jaq's
/// own writer emits valid JSON; re-parsing it and re-emitting canonically pins
/// the bytes.
///
/// Under `--raw-output` a string result emits its contents instead of its JSON
/// spelling, exactly as jq does, so a shell pipeline never needs a dequoting
/// round trip. Every non-string result is unaffected, because there is no raw
/// form of an object for the flag to invent.
///
/// The newline is a separator, not an appendix: exactly one between results and
/// one at the end. A raw string that already ends in a newline supplies its own,
/// so nothing is added, and a raw result diffs clean against the file it came
/// from instead of gaining a blank line the source never had.
fn serialize(value: &Val, raw: bool) -> Vec<u8> {
    let mut buf: Vec<u8> = Vec::new();
    let _ = jaq_json::write::write(&mut buf, &jaq_json::write::Pp::default(), 0, value);
    let parsed: Value = serde_json::from_slice(&buf).unwrap_or(Value::Null);
    if raw {
        if let Value::String(text) = &parsed {
            let mut out = text.clone().into_bytes();
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
            return out;
        }
    }
    canonical_bytes(&parsed)
}

/// The first impure builtin the expression references, or `None`. A field
/// access such as `.input` is not a builtin call; a string literal never is.
fn refused_builtin(expr: &str) -> Option<String> {
    let bytes = expr.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'"' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                if bytes[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            i += 1;
            continue;
        }
        if c == b'$' {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if &expr[start..j] == "ENV" {
                return Some("$ENV".to_string());
            }
            i = j.max(i + 1);
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            let prev = if i > 0 { Some(bytes[i - 1]) } else { None };
            let mut j = i;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            let name = &expr[i..j];
            if prev != Some(b'.') && IMPURE_BUILTINS.contains(&name) {
                return Some(name.to_string());
            }
            i = j;
            continue;
        }
        i += 1;
    }
    None
}

/// The usage detail a missing expression reports. It teaches `.` as the explicit
/// spelling of identity rather than accepting a bare invocation, because the
/// primary caller is a language-model session and a whole-document dump is a
/// context bomb; jq demands its filter the same way.
const MISSING_EXPRESSION: &str =
    "no expression given: napl q takes a filter exactly as jq does, so identity is spelled explicitly, as in napl q '.' or napl q '.modules[].name'";

/// Parse the jq-style argv: `q <expr> [--] [input]`. More than one input is a
/// usage error; `--` is accepted before a path starting with a dash; the
/// expression is always required and there is deliberately no shorthand for
/// identity anywhere, so a bare `napl q`, with or without switches, is a usage
/// error rather than a whole-document dump into a model's context.
fn parse_argv(args: &[String]) -> std::result::Result<(String, Option<Input>), String> {
    let mut operands: Vec<String> = Vec::new();
    let mut seen_command = false;
    let mut past_dashdash = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if !seen_command {
            if arg == "--workspace" {
                i += 2;
                continue;
            }
            if arg.starts_with("--") {
                i += 1;
                continue;
            }
            seen_command = true;
            i += 1;
            continue;
        }
        if arg == "--" && !past_dashdash {
            past_dashdash = true;
            i += 1;
            continue;
        }
        if !past_dashdash && Q_SWITCHES.contains(&arg.as_str()) {
            i += 1;
            continue;
        }
        if !past_dashdash && (arg == "--workspace" || arg == "--output") {
            i += 2;
            continue;
        }
        operands.push(arg.clone());
        i += 1;
    }
    let Some(expr) = operands.first().cloned() else {
        return Err(MISSING_EXPRESSION.to_string());
    };
    let inputs = &operands[1..];
    if inputs.len() > 1 {
        return Err("more than one input given".to_string());
    }
    let input = inputs.first().map(|token| {
        if token == "-" {
            Input::Stdin
        } else {
            Input::File(PathBuf::from(token))
        }
    });
    Ok((expr, input))
}

/// Write a canonical error payload to stderr and return the pinned exit code.
fn fail(code: i32, kind: &str, detail: &str) -> CliResult {
    let payload = json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "detail": detail,
        "kind": kind,
        "outcome": "query-error",
    });
    let bytes = canonical_bytes(&payload);
    let stderr = std::io::stderr();
    let mut lock = stderr.lock();
    let _ = lock.write_all(&bytes);
    let _ = lock.flush();
    CliResult {
        stdout: Vec::new(),
        exit_code: code,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type D = data::JustLut<Val>;

    fn std_fun_names() -> Vec<&'static str> {
        let mut names: Vec<&'static str> = jaq_std::funs::<D>().map(|f| f.0).collect();
        names.sort_unstable();
        names
    }

    fn std_def_names() -> Vec<&'static str> {
        let mut names: Vec<&'static str> = jaq_std::defs().map(|d| d.name).collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn every_filtered_impure_fun_is_a_real_jaq_std_name() {
        let names = std_fun_names();
        for impure in IMPURE_FUNS {
            assert!(
                names.contains(&impure),
                "jaq-std no longer registers native fun {impure:?}; the reachability filter is stale and must be re-derived"
            );
        }
    }

    #[test]
    fn every_filtered_impure_def_is_a_real_jaq_std_name() {
        let names = std_def_names();
        for impure in IMPURE_DEFS {
            assert!(
                names.contains(&impure),
                "jaq-std no longer defines {impure:?}; the reachability filter is stale and must be re-derived"
            );
        }
    }

    #[test]
    fn the_compiled_fun_set_excludes_every_impure_builtin() {
        let filtered: Vec<&'static str> = jaq_std::funs::<D>()
            .filter(|f| !IMPURE_FUNS.contains(&f.0))
            .map(|f| f.0)
            .collect();
        for impure in IMPURE_FUNS {
            assert!(
                !filtered.contains(&impure),
                "impure fun {impure:?} is still reachable in the compiled set"
            );
        }
    }

    #[test]
    fn the_compiled_def_set_excludes_every_impure_definition() {
        let filtered: Vec<&'static str> = jaq_std::defs()
            .filter(|d| !IMPURE_DEFS.contains(&d.name))
            .map(|d| d.name)
            .collect();
        for impure in IMPURE_DEFS {
            assert!(
                !filtered.contains(&impure),
                "impure def {impure:?} is still reachable in the compiled set"
            );
        }
    }

    #[test]
    fn the_jaq_std_fun_roster_is_frozen_so_a_new_builtin_trips_this_test() {
        let expected: Vec<&'static str> = FROZEN_STD_FUNS.to_vec();
        assert_eq!(
            std_fun_names(),
            expected,
            "jaq-std's native filter roster changed: classify each added or renamed name (pure -> add to FROZEN_STD_FUNS, clock/timezone/env/randomness/io -> add to IMPURE_FUNS) before shipping the upgrade"
        );
    }

    /// The complete native-filter roster jaq-std registers, frozen at the pinned
    /// version so any upgrade that adds or renames a filter fails the test above.
    const FROZEN_STD_FUNS: [&str; 96] = [
        "acos", "acosh", "ascii_downcase", "ascii_upcase", "asin", "asinh", "atan", "atan2",
        "atanh", "cbrt", "ceil", "copysign", "cos", "cosh", "debug_empty", "decode_base64",
        "decode_uri", "encode_base64", "encode_uri", "endswith", "env", "erf", "erfc",
        "escape_html", "escape_sh", "exp", "exp10", "exp2", "explode", "expm1", "fabs", "fdim",
        "floor", "fma", "fmax", "fmin", "fmod", "frexp", "fromdateiso8601", "gmtime", "group_by",
        "halt", "hypot", "ilogb", "implode", "j0", "j1", "jn", "ldexp", "lgamma", "localtime",
        "log", "log10", "log1p", "log2", "ltrim", "ltrimstr", "matches", "max_by_or_empty",
        "min_by_or_empty", "mktime", "modf", "nearbyint", "nextafter", "now", "pow", "remainder",
        "reverse", "rint", "round", "rtrim", "rtrimstr", "scalbln", "sin", "sinh", "sort",
        "sort_by", "split_", "split_matches", "sqrt", "startswith", "stderr_empty",
        "strflocaltime", "strftime", "strptime", "tan", "tanh", "tgamma", "todateiso8601", "trim",
        "trunc", "unescape_html", "utf8bytelength", "y0", "y1", "yn",
    ];
}
