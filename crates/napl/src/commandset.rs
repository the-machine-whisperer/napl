use std::io::Write as _;
use std::path::Path;

use serde_json::{json, Value};

use crate::authoring::apply_fix;
use crate::canon::canonical_bytes;
use crate::cli::{
    clap_root, emit_prerequisite, flag, has_switch, ok, positional, positionals_from,
    repeated_flag, require_flag, resolve_workspace, switch, usage, value, CliResult, CommandSpec,
    FlagSpec, USAGE_EXIT_CODE, WORKSPACE_FLAG,
};
use crate::commit::recover;
use crate::disk;
use crate::error::{outcome_exit_code, OutcomeCode, Result};
use crate::lint::{is_auto_fixable, lint_json, refusal_json, Analysis};
use crate::mv::relocate_module;
use crate::porcelain::{
    add_note, blame_path, cat_file, cost, diff, fsck_store, gc, lint_workspace, log, module_plan,
    restore, show, status, surface_of,
};

/// Only `--workspace`: the command reads the workspace and nothing else.
const STATUS_PREVIEW_CHARS: usize = 120;

const WORKSPACE_ONLY: &[FlagSpec] = &[WORKSPACE_FLAG];

const ADD_FLAGS: &[FlagSpec] = &[
    value(
        "--attribution",
        "path to a map affirming the claims the transport listed; entries may spell an endpoint `whole`, and entries naming `claim: <index>` replace, `drop: true` or add claim by claim, and `edits: true` at the top reads it that way with no claim named. An anchored module takes a JSON array of claims {sentence, path, lines} instead",
    ),
    switch(
        "--check",
        "run the whole pipeline including the transport verdict and write nothing at all",
    ),
    value("--module", "the module the candidate is output for"),
    switch("--no-verify", "stage without the acceptance verification pass"),
    switch(
        "--take",
        "take the named files, or a candidate directory's files, from the modules that hold them, in the same landing; needs --module",
    ),
    value("--target", "the target to stage for, default rust"),
    value("--usage", "path to the usage envelope recorded as provenance"),
    WORKSPACE_FLAG,
];

const COMMIT_FLAGS: &[FlagSpec] = &[
    value(
        "--staged",
        "path to one staged record `napl add` reported; without it every staged record installs in wave order",
    ),
    switch(
        "--drop",
        "discard the record --staged names instead of installing it",
    ),
    WORKSPACE_FLAG,
];

const STATUS_FLAGS: &[FlagSpec] = &[
    value(
        "--module",
        "report one module's plan, live state, and derived entry-file projection instead of the workspace",
    ),
    switch(
        "--human",
        "print the harnesses as a table ahead of the rest of the report",
    ),
    WORKSPACE_FLAG,
];

const LOG_FLAGS: &[FlagSpec] = &[
    value("--module", "limit the history to one module"),
    WORKSPACE_FLAG,
];

const MODULE_FLAGS: &[FlagSpec] = &[value("--module", "the module to read"), WORKSPACE_FLAG];

const LINT_FLAGS: &[FlagSpec] = &[
    switch(
        "--fix",
        "apply the auto-fixable findings through the guarded commit path",
    ),
    WORKSPACE_FLAG,
];

const COST_FLAGS: &[FlagSpec] = &[
    value("--file", "an extra receipt file to price, repeatable"),
    value(
        "--session",
        "price one session's calls from the log, repeatable",
    ),
    WORKSPACE_FLAG,
];

const APPLY_FLAGS: &[FlagSpec] = &[
    switch("--apply", "apply the plan instead of only reporting it"),
    WORKSPACE_FLAG,
];

const GC_FLAGS: &[FlagSpec] = &[
    switch("--apply", "apply the plan instead of only reporting it"),
    switch(
        "--drop-tips",
        "also sweep the snapshots HEAD's history does not hold, which are kept otherwise",
    ),
    WORKSPACE_FLAG,
];

const NOTES_FLAGS: &[FlagSpec] = &[
    value("--note", "the note text to attach"),
    value("--to", "the transition the note attaches to"),
    WORKSPACE_FLAG,
];

const MV_FLAGS: &[FlagSpec] = &[
    value(
        "--target",
        "the target the module is placed for, default rust",
    ),
    WORKSPACE_FLAG,
];

const REMOVE_FLAGS: &[FlagSpec] = &[
    value(
        "--target",
        "the target the module's tenancy is ended for, default rust",
    ),
    WORKSPACE_FLAG,
];

const EDIT_FLAGS: &[FlagSpec] = &[
    value("--new-string", "the replacement text"),
    value("--old-string", "the exact text to replace"),
    value(
        "--ref",
        "a single JSON object recording one reference: direction (code_to_prompt or prompt_to_code), module, file, lines, promptLines, and an optional note",
    ),
    switch("--replace-all", "replace every occurrence instead of requiring exactly one"),
    value("--session", "the session window recorded as provenance"),
    WORKSPACE_FLAG,
];

const WRITE_FLAGS: &[FlagSpec] = &[
    switch("--empty", "authorize writing a zero-byte file, which empty stdin alone never does"),
    value(
        "--ref",
        "a single JSON object recording one reference: direction (code_to_prompt or prompt_to_code), module, file, lines, promptLines, and an optional note",
    ),
    value("--session", "the session window recorded as provenance"),
    WORKSPACE_FLAG,
];

/// The shells `napl completions` generates for.
pub const COMPLETION_SHELLS: [&str; 3] = ["bash", "zsh", "fish"];

/// The command table the core toolchain exposes to the derived registry.
///
/// Every entry declares its full grammar: a one-line summary, the exact usage
/// line, and the closed table of flags it accepts with each flag's arity and
/// meaning. The dispatch loop answers help and refuses undeclared flags from
/// these tables, so no command parses its own arguments ad hoc.
pub fn commands() -> &'static [CommandSpec] {
    &[
        CommandSpec {
            name: "add",
            example: "napl add --module leaf",
            summary: "stage working-tree files, a module's whole owned tree, or an explicit candidate directory",
            usage: "napl add <path>... | napl add <path>... --module <name> | napl add --module <name> | napl add <candidate-dir> --module <name> [--check] [--target <name>] [--attribution <path>] [--usage <path>] [--no-verify] [--take]",
            flags: ADD_FLAGS,
            passthrough: false,
            run: run_add,
        },
        CommandSpec {
            name: "blame",
            example: "napl blame crates/leaf/src/greet.rs",
            summary: "trace a generated file's lines back through the transitions that wrote them, or a covered file's lines back to the sentences that claim them",
            usage: "napl blame <path>",
            flags: WORKSPACE_ONLY,
            passthrough: false,
            run: run_blame,
        },
        CommandSpec {
            name: "cat-file",
            example: "napl cat-file 3f1c0a7e5b2d49c8a1e6f0b3d7c25948e0a1b2c3d4e5f60718293a4b5c6d7e8f",
            summary: "print one stored object's raw bytes",
            usage: "napl cat-file <hash>",
            flags: WORKSPACE_ONLY,
            passthrough: false,
            run: run_cat_file,
        },
        CommandSpec {
            name: "commit",
            example: "napl commit",
            summary: "install every staged record in wave order, or one named record, through the one guarded transaction",
            usage: "napl commit [--staged <record> [--drop]]",
            flags: COMMIT_FLAGS,
            passthrough: false,
            run: run_commit,
        },
        CommandSpec {
            name: "completions",
            example: "napl completions zsh",
            summary: "emit a shell completion script generated from the command registry",
            usage: "napl completions <shell>",
            flags: &[],
            passthrough: false,
            run: run_completions,
        },
        CommandSpec {
            name: "cost",
            example: "napl cost --session s1",
            summary: "price an explicit receipt set under a pinned pricing table",
            usage: "napl cost [<module>...] [--file <path>]... [--session <id>]...",
            flags: COST_FLAGS,
            passthrough: false,
            run: run_cost,
        },
        CommandSpec {
            name: "diff",
            example: "napl diff rust",
            summary: "render drift between committed outputs and the working tree",
            usage: "napl diff <target-name>",
            flags: WORKSPACE_ONLY,
            passthrough: false,
            run: run_diff,
        },
        CommandSpec {
            name: "edit",
            example: "napl edit crates/leaf/src/greet.rs --old-string 'let name' --new-string 'let who'",
            summary: "replace exact text in a file and capture the change as a record",
            usage: "napl edit <path> --old-string <text> --new-string <text> [--replace-all] [--ref {direction, module, file, lines, promptLines, note}] [--session <id>]",
            flags: EDIT_FLAGS,
            passthrough: false,
            run: crate::capture::run_edit,
        },
        CommandSpec {
            name: "fsck",
            example: "napl fsck",
            summary: "verify envelope hashes, kind validity, and causal parent links",
            usage: "napl fsck",
            flags: WORKSPACE_ONLY,
            passthrough: false,
            run: run_fsck,
        },
        CommandSpec {
            name: "gc",
            example: "napl gc --apply",
            summary: "report, or with --apply sweep, objects no named head reaches and the staged records beside them",
            usage: "napl gc [--apply] [--drop-tips]",
            flags: GC_FLAGS,
            passthrough: false,
            run: run_gc,
        },
        CommandSpec {
            name: "lint",
            example: "napl lint rust",
            summary: "diagnose the module graph and scan the target's source files for syntax the pinned grammar cannot parse",
            usage: "napl lint <target-name> [--fix]",
            flags: LINT_FLAGS,
            passthrough: false,
            run: run_lint,
        },
        CommandSpec {
            name: "log",
            example: "napl log --module leaf",
            summary: "read the store's history, per module or workspace wide",
            usage: "napl log [--module <name>]",
            flags: LOG_FLAGS,
            passthrough: false,
            run: run_log,
        },
        CommandSpec {
            name: "lsp",
            example: "napl lsp",
            summary: "serve the language server over stdio for editor extensions",
            usage: "napl lsp",
            flags: &[],
            passthrough: false,
            run: run_lsp,
        },
        CommandSpec {
            name: "mv",
            example: "napl mv leaf crates/greeting",
            summary: "relocate a module's installed files through the guarded commit path",
            usage: "napl mv <module> <destination> [--target <name>]",
            flags: MV_FLAGS,
            passthrough: false,
            run: run_mv,
        },
        CommandSpec {
            name: "notes",
            example: "napl notes add --to <transition> --note 'reviewed by hand'",
            summary: "attach a note to a recorded transition",
            usage: "napl notes add --to <transition> --note <text>",
            flags: NOTES_FLAGS,
            passthrough: false,
            run: run_notes,
        },
        CommandSpec {
            name: "recover",
            example: "napl recover",
            summary: "replay the persisted markers a crash left, deterministically",
            usage: "napl recover",
            flags: WORKSPACE_ONLY,
            passthrough: false,
            run: run_recover,
        },
        CommandSpec {
            name: "remove",
            example: "napl remove leaf",
            summary: "end a module's tenancy: drop its state, delete its files, re-derive the projections",
            usage: "napl remove <module> [--target <name>]",
            flags: REMOVE_FLAGS,
            passthrough: false,
            run: run_remove,
        },
        CommandSpec {
            name: "restore",
            example: "napl restore rust --apply",
            summary: "derive, or with --apply install, a repair plan from persisted evidence",
            usage: "napl restore <target> [--apply]",
            flags: APPLY_FLAGS,
            passthrough: false,
            run: run_restore,
        },
        CommandSpec {
            name: "show",
            example: "napl show <transition>",
            summary: "inspect one stored object as canonical JSON",
            usage: "napl show <object>",
            flags: WORKSPACE_ONLY,
            passthrough: false,
            run: run_show,
        },
        CommandSpec {
            name: "status",
            example: "napl status --module leaf",
            summary: "classify what needs doing, observationally and with zero mutation",
            usage: "napl status [<target>] [--module <name>] [--human]",
            flags: STATUS_FLAGS,
            passthrough: false,
            run: run_status,
        },
        CommandSpec {
            name: "surface",
            example: "napl surface rust --module leaf",
            summary: "print a module's recorded public surface",
            usage: "napl surface <target> --module <name>",
            flags: MODULE_FLAGS,
            passthrough: false,
            run: run_surface,
        },
        CommandSpec {
            name: "write",
            example: "napl write crates/leaf/src/greet.rs < greet.rs",
            summary: "write a file's full content from stdin and capture it as a record",
            usage: "napl write <path> [--empty] [--ref {direction, module, file, lines, promptLines, note}] [--session <id>] < content-on-stdin",
            flags: WRITE_FLAGS,
            passthrough: false,
            run: crate::capture::run_write,
        },
    ]
}

/// `napl add`, whose default source is the working tree exactly as in git.
///
/// The three forms are told apart by what they name, not by a mode flag. Operands
/// with no `--module` are working-tree paths, each resolving to its owning module.
/// A `--module` with no operand is that module's whole owned tree. A `--module`
/// with one operand that is a directory is the explicit candidate form, which
/// stays legal unchanged for the case where the bytes to stage are not the working
/// tree; a `--module` with operands that are files is the explicit-module path
/// form, the spelling for a file that is new in a crate several modules share and
/// that neither the committed manifest nor the identical globs can attribute.
///
/// `--check` composes with every form: the pipeline runs whole, the transport
/// verdict and refusal listing included, and nothing is written.
fn run_add(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let operands = positionals_from(args, 1);
    let module = flag(args, "--module")?;
    let target = flag(args, "--target")?.unwrap_or_else(|| "rust".to_string());
    let attribution = flag(args, "--attribution")?;
    let usage_path = flag(args, "--usage")?;
    let attribution = attribution.as_deref().map(Path::new);
    let usage_path = usage_path.as_deref().map(Path::new);
    let no_verify = has_switch(args, "--no-verify");
    let check = has_switch(args, "--check");
    let take = has_switch(args, "--take");

    let Some(module) = module else {
        if operands.is_empty() {
            return Err(usage(
                "napl add needs working-tree paths, or --module <name> to stage a module's whole owned tree",
            ));
        }
        return ok(&crate::staging::add_working_tree_paths(
            &workspace,
            cwd,
            &target,
            &operands,
            None,
            attribution,
            usage_path,
            no_verify,
            check,
            take,
        )?);
    };
    let candidate_dir = match operands.as_slice() {
        [only] => resolve_operand(cwd, &workspace, only).is_dir(),
        _ => false,
    };
    if !operands.is_empty() && !candidate_dir {
        return ok(&crate::staging::add_working_tree_paths(
            &workspace,
            cwd,
            &target,
            &operands,
            Some(&module),
            attribution,
            usage_path,
            no_verify,
            check,
            take,
        )?);
    }
    let source = match operands.as_slice() {
        [] => crate::staging::AddSource::WorkingTree,
        [only] => crate::staging::AddSource::CandidateDir(std::path::PathBuf::from(only)),
        _ => unreachable!("more than one operand never resolves to a candidate directory"),
    };
    let record = crate::staging::add(
        &workspace,
        &target,
        &module,
        &source,
        attribution,
        usage_path,
        no_verify,
        check,
        &if take {
            crate::staging::Take::Asked
        } else {
            crate::staging::Take::No
        },
    )?;
    ok(&crate::staging::staged_payload(&target, vec![record]))
}

/// An operand as a path on disk, resolved the way `add` resolves working-tree
/// paths: workspace-relative first, then relative to the working directory.
fn resolve_operand(cwd: &Path, workspace: &Path, given: &str) -> std::path::PathBuf {
    let direct = workspace.join(given);
    if direct.exists() {
        return direct;
    }
    cwd.join(given)
}

/// `napl commit`: every staged record in wave order, or one named by `--staged`.
fn run_commit(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let drop = has_switch(args, "--drop");
    let Some(record) = flag(args, "--staged")? else {
        if drop {
            return Err(usage(
                "--drop discards one staged record, so name it with --staged <record>",
            ));
        }
        let named = flag(args, "--workspace")?;
        let (payload, exit_code) = crate::staging::commit_all(&workspace, named.as_deref())?;
        return Ok(CliResult {
            stdout: canonical_bytes(&payload),
            exit_code,
        });
    };
    let record_path = if Path::new(&record).is_absolute() {
        std::path::PathBuf::from(&record)
    } else {
        workspace.join(&record)
    };
    if drop {
        return ok(&crate::staging::drop_staged(&workspace, &record_path)?);
    }
    let report = crate::staging::commit_staged(&workspace, &record_path);
    Ok(CliResult {
        stdout: canonical_bytes(&report.payload),
        exit_code: outcome_exit_code(report.outcome),
    })
}

fn run_status(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let target = positional(args, 1).unwrap_or_else(|_| "rust".to_string());
    let mut report = match flag(args, "--module")? {
        Some(module) => module_plan(&workspace, &target, &module)?,
        None => {
            let mut report = status(&workspace, &target)?;
            add_capture_state(&workspace, &mut report);
            let harnesses = crate::installers::apply::set_up(&workspace);
            if !harnesses.is_empty() {
                report["harnesses"] = Value::Array(harnesses);
            }
            report
        }
    };
    if let (Some(pin), Some(members)) = (
        crate::requires::status_member(&workspace),
        report.as_object_mut(),
    ) {
        members.insert("pin".to_string(), pin);
    }
    if let (Some(notice), Some(members)) = (
        crate::porcelain::client_notice(&workspace),
        report.as_object_mut(),
    ) {
        members.insert("deprecation".to_string(), notice);
    }
    if has_switch(args, "--human") {
        let harnesses = report
            .as_object_mut()
            .and_then(|members| members.remove("harnesses"));
        let mut stdout = harnesses.as_ref().map_or_else(Vec::new, |rows| {
            harness_table(rows.as_array().map_or(&[], Vec::as_slice)).into_bytes()
        });
        stdout.extend(canonical_bytes(&report));
        return Ok(CliResult {
            stdout,
            exit_code: 0,
        });
    }
    ok(&report)
}

const CAPABILITY_FIELDS: [&str; 8] = [
    "installed",
    "captures",
    "digest",
    "promptNote",
    "subagentDigest",
    "stopReminder",
    "preToolGate",
    "approval",
];

fn harness_table(harnesses: &[Value]) -> String {
    let line = |label: &str, cell: &dyn Fn(&Value) -> String| {
        let cells: String = harnesses
            .iter()
            .map(|harness| format!("  {:<11}", cell(harness)))
            .collect();
        format!("{label:<14}{}\n", cells.trim_end())
    };
    let mut out = line("harness", &|harness| {
        harness["name"].as_str().unwrap_or_default().to_string()
    });
    for field in CAPABILITY_FIELDS {
        out.push_str(&line(field, &|harness| {
            let yes = harness[field] == Value::Bool(true);
            (if yes { "yes" } else { "no" }).to_string()
        }));
    }
    out.push('\n');
    out
}

fn add_capture_state(workspace: &Path, report: &mut Value) {
    let left = crate::event_store::links::open_and_aside(workspace).unwrap_or_default();
    if !left.open.is_empty() {
        report["undispositioned"] = left
            .open
            .iter()
            .map(|event| {
                json!({
                    "promptEventId": event.id,
                    "preview": crate::digest::preview(workspace, &event.prompt, STATUS_PREVIEW_CHARS),
                    "at": event.at,
                })
            })
            .collect();
    }
    if !left.aside.is_empty() {
        report["setAside"] = crate::digest::newest_aside(&left.aside)
            .iter()
            .map(|aside| crate::digest::aside_view(workspace, aside, STATUS_PREVIEW_CHARS))
            .collect();
    }
    let gaps = crate::event_store::links::capture_gaps(workspace).unwrap_or_default();
    if !gaps.is_empty() {
        report["captureGaps"] = gaps
            .into_iter()
            .map(|gap| crate::event_store::checkouts::shown(workspace, gap))
            .collect();
    }
    let others = crate::event_store::checkouts::others(workspace);
    if !others.is_empty() {
        report["otherCheckouts"] = others
            .iter()
            .map(|other| json!({"root": other.root, "drafts": other.drafts, "prompts": other.prompts}))
            .collect();
    }
}

fn run_log(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    ok(&log(&workspace, flag(args, "--module")?.as_deref())?)
}

fn run_show(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    ok(&show(&workspace, &positional(args, 1)?)?)
}

fn run_cat_file(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    Ok(CliResult {
        stdout: cat_file(&workspace, &positional(args, 1)?)?,
        exit_code: 0,
    })
}

fn run_surface(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let target = positional(args, 1)?;
    let module = require_flag(args, "--module")?;
    ok(&surface_of(&workspace, &target, &module)?)
}

/// `napl completions <shell>`: a completion script generated from the registry.
///
/// The script is derived from the same `clap::Command` tree parsing and help are
/// built from, so a completion can never offer a flag the grammar does not
/// declare. It is a pure read on stdout: no workspace is resolved, no store is
/// opened, nothing is written. An unknown shell name is a usage error under the
/// command line contract, naming the shells that exist.
fn run_completions(_cwd: &Path, args: &[String]) -> Result<CliResult> {
    let shell = positional(args, 1).map_err(|_| {
        usage(&format!(
            "napl completions needs a shell name, one of {}",
            COMPLETION_SHELLS.join(", ")
        ))
    })?;
    let generator = match shell.as_str() {
        "bash" => clap_complete::Shell::Bash,
        "zsh" => clap_complete::Shell::Zsh,
        "fish" => clap_complete::Shell::Fish,
        other => {
            return Err(usage(&format!(
                "unknown shell {other:?}: napl completions generates {}",
                COMPLETION_SHELLS.join(", ")
            )))
        }
    };
    let mut root = clap_root(&crate::registry());
    let mut script: Vec<u8> = Vec::new();
    clap_complete::generate(generator, &mut root, "napl", &mut script);
    Ok(CliResult {
        stdout: script,
        exit_code: 0,
    })
}

/// `napl diff`, which means nothing without a committed baseline to compare
/// against. A headless workspace gets the prerequisite sequence, and a target no
/// committed module owns anything under answers `tracked: false` with its reason
/// rather than the empty patch that would read as "no drift".
///
/// The operand is a target name and the usage line spells it `<target-name>`. An
/// operand that is not one — a module name, a file path — is a usage error that
/// names the target names which exist, so the argument teaches its own
/// vocabulary instead of being reverse engineered from a store-integrity code.
fn run_diff(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let given = positional(args, 1)?;
    let known = crate::target::builtin_target_names();
    if !known.contains(&given) {
        return Err(usage(&format!(
            "{given:?} is not a target name; the target names that exist are {}",
            known.join(", ")
        )));
    }
    if !crate::porcelain::has_committed_head(&workspace)? {
        return Ok(emit_prerequisite("napl diff"));
    }
    ok(&diff(&workspace, &given)?)
}

/// `napl blame`, under the same rule: no head means the prerequisite sequence, and
/// a path no committed module owns is untracked rather than a file with no
/// ancestry.
fn run_blame(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    if !crate::porcelain::has_committed_head(&workspace)? {
        return Ok(emit_prerequisite("napl blame"));
    }
    ok(&blame_path(&workspace, &positional(args, 1)?)?)
}

/// `napl lint`, whose reachability analysis has one prerequisite it will not
/// guess. With no declared roots the refusal is loud: canonical JSON naming the
/// missing prerequisite and the exact declaration that satisfies it, exit 2, and
/// no `findings` field at all, because an empty findings list under exit 0 would
/// read as "nothing is wrong" when the truth is "nothing was checked".
///
/// The source-syntax scope sets the exit code of a target lint: any finding is a
/// fact about bytes that do not parse, so it exits 1 and a clean scan exits 0.
/// The graph scope stays advisory, its findings being proposals rather than
/// facts.
fn run_lint(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let target = positional(args, 1)?;
    let source_scan = crate::porcelain::source_syntax_scan(&workspace, &target)?;
    let source_findings = source_scan["findings"]
        .as_array()
        .map(|findings| findings.len())
        .unwrap_or(0);
    let source_exit_code = if source_findings > 0 { 1 } else { 0 };
    let (_, report, mut value) = lint_workspace(&workspace, &target)?;
    if let Some(object) = value.as_object_mut() {
        object.insert("sourceSyntax".to_string(), source_scan.clone());
        object.insert(
            "scopes".to_string(),
            json!([
                crate::lint::GRAPH_SCOPE,
                crate::surface::SOURCE_SYNTAX_SCOPE
            ]),
        );
    }
    if report.unreachable_analysis == Analysis::Refused {
        let mut refusal = refusal_json(source_scan);
        let covers: Vec<Value> = report
            .findings
            .iter()
            .filter(|finding| crate::lint::is_covers_warning(finding))
            .map(crate::lint::finding_json)
            .collect();
        if !covers.is_empty() {
            refusal["coversWarnings"] = Value::Array(covers);
        }
        let bytes = canonical_bytes(&refusal);
        let stderr = std::io::stderr();
        let mut lock = stderr.lock();
        let _ = lock.write_all(&bytes);
        let _ = lock.flush();
        return Ok(CliResult {
            stdout: Vec::new(),
            exit_code: USAGE_EXIT_CODE,
        });
    }
    if !has_switch(args, "--fix") {
        return Ok(CliResult {
            stdout: canonical_bytes(&value),
            exit_code: source_exit_code,
        });
    }
    let mut applied: Vec<Value> = Vec::new();
    let mut exit_code = source_exit_code;
    for finding in report.findings.iter().filter(|f| is_auto_fixable(f)) {
        let outcome = apply_fix(&workspace, &target, finding)?;
        if outcome.outcome != OutcomeCode::Success {
            exit_code = outcome_exit_code(outcome.outcome);
        }
        applied.push(outcome.payload);
    }
    Ok(CliResult {
        stdout: canonical_bytes(&json!({
            "applied": applied,
            "contractVersion": crate::version::CONTRACT_VERSION,
            "report": lint_json(&report),
        })),
        exit_code,
    })
}

fn run_cost(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let names = positionals_from(args, 1);
    let files = repeated_flag(args, "--file");
    let sessions = repeated_flag(args, "--session");
    ok(&cost(&workspace, &names, &files, &sessions)?)
}

fn run_gc(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    ok(&gc(
        &workspace,
        has_switch(args, "--apply"),
        has_switch(args, "--drop-tips"),
    )?)
}

/// `napl remove <module>`: end one module's tenancy through the guarded door.
fn run_remove(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let module = positional(args, 1)?;
    let target = flag(args, "--target")?.unwrap_or_else(|| "rust".to_string());
    let report = crate::remove::remove_module(&workspace, &target, &module);
    Ok(CliResult {
        stdout: canonical_bytes(&report.payload),
        exit_code: outcome_exit_code(report.outcome),
    })
}

fn run_fsck(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let (healthy, value) = fsck_store(&workspace)?;
    Ok(CliResult {
        stdout: canonical_bytes(&value),
        exit_code: if healthy {
            0
        } else {
            outcome_exit_code(OutcomeCode::StoreIntegrity)
        },
    })
}

fn run_restore(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let target = positional(args, 1)?;
    ok(&restore(&workspace, &target, has_switch(args, "--apply"))?)
}

fn run_recover(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let store = disk::init(&workspace)?;
    ok(&json!({
        "applied": recover(&store)?,
        "contractVersion": crate::version::CONTRACT_VERSION,
        "outcome": "success",
    }))
}

/// `napl notes add`, the third command whose meaning requires a committed head:
/// a note attaches to a recorded transition, and a workspace with no head has
/// none to attach to. The headless-prerequisite set is exactly `diff`, `blame`,
/// and `notes add`; `log` and `show` keep their committed contracts and answer
/// empty honestly.
fn run_notes(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    if positional(args, 1)? != "add" {
        return Err(usage("notes takes the subcommand `add`"));
    }
    if !crate::porcelain::has_committed_head(&workspace)? {
        return Ok(emit_prerequisite("napl notes add"));
    }
    let transition = require_flag(args, "--to")?;
    let note = require_flag(args, "--note")?;
    ok(&add_note(&workspace, &transition, &note)?)
}

fn run_mv(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let module = positional(args, 1)?;
    let dest = positional(args, 2)?;
    let target = flag(args, "--target")?.unwrap_or_else(|| "rust".to_string());
    let report = relocate_module(&workspace, &target, &module, &dest);
    Ok(CliResult {
        stdout: canonical_bytes(&report.payload),
        exit_code: outcome_exit_code(report.outcome),
    })
}

fn run_lsp(_cwd: &Path, _args: &[String]) -> Result<CliResult> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    crate::lsp::serve(&mut stdin.lock(), &mut stdout.lock());
    Ok(CliResult {
        stdout: Vec::new(),
        exit_code: 0,
    })
}
