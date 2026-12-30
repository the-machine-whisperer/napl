//! `napl add`: stage a module state; `napl commit --staged`: install what add staged.
//!
//! Git parity is the mental model: add stages, commit installs. The staged
//! record is the internal receipt between them, never a user-facing noun. It is
//! transient coordination state, disposable litter by the git-state law: never
//! promoted to history, safely deletable, and re-creatable by re-running add.
//! Add ingests the staged bytes into an immutable copy and every later step
//! reads that copy, so tampering with the source files after add cannot change
//! what commit installs. That holds for all three sources equally, because all
//! three become a list of scanned entries before ingestion sees them.
//!
//! The working tree is the default source, exactly as in git. `napl add <path>`
//! names files and stages the owning module's committed output with those files
//! overlaid; `napl add --module <name>` stages the module's whole owned tree as
//! it sits on disk; `napl add <candidate-dir> --module <name>` stages explicit
//! bytes, for the rare case where what must be staged is not the working tree.
//!
//! Attribution transports rather than being demanded. Add diffs the committed
//! output against the staged bytes and the committed prompt body against the
//! pending one, and carries every recorded claim through those diffs. A claim the
//! diff proves survives; a claim it does not prove is asked for, never invented.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::attribution::{self, dropped_claim, Attribution, ClaimEdit, Entry, SuppliedMap};
use crate::authoring::draft_receipt_for;
use crate::candidate::{default_limits, ingest, Candidate, EntryKind, ScannedEntry};
use crate::commit::{commit_judged, AttributionMode, CommitReport};
use crate::compile::{head_states, state_of};
use crate::disk::{self, Store};
use crate::error::{error, error_payload, OutcomeCode, Result};
use crate::kinds::ModuleKind;
use crate::objects::{read_module_state, snapshot_states};
use crate::receipt::parse_receipt;
use crate::source::{check_names, SourceModule};
use crate::store_view::{flatten_tree, get_blob, has_object, ObjectSource};
use crate::target::{
    builtin_target, entry_file_paths, is_manifest_path, is_owned_path, owned_globs, placement_root,
    projection_owned_paths, TargetDef,
};
use crate::transaction::{
    check_candidate_shape, check_hand_over, check_one_owner, derive_releases, handed_over_json,
    held_by_others, holders_of, shell_word, taken_paths, HandOver,
};
use crate::transport::{
    refusal_detail, refusal_payload, transport_attribution, TransportInputs, TransportOutcome,
};
use crate::workspace::{
    covered_files, covers_path, discover_sources, scan_candidate, vanished, write_file,
};

/// The disposable staging area for `add`, workspace-relative.
pub const STAGING_DIR: &str = ".napl/staging";

/// Where the bytes `add` stages come from.
///
/// Three sources, one pipeline: each resolves to a list of scanned entries, and
/// from ingestion onward nothing downstream can tell them apart.
#[derive(Debug, Clone)]
pub enum AddSource {
    /// Explicit candidate bytes in a directory: the exception, not the routine.
    CandidateDir(PathBuf),
    /// The module's whole owned tree, as it sits in the working tree.
    WorkingTree,
    /// The module's committed output with exactly these workspace-relative paths
    /// overlaid from the working tree.
    Overlay(Vec<String>),
    /// A module never recorded: what its whole owned tree holds, with these
    /// workspace-relative paths added.
    NewModule(Vec<String>),
}

/// What `--take` asks of one `add`: nothing, the files this invocation names or
/// every file of a candidate directory, or what a staged record already asks.
#[derive(Debug, Clone, Default)]
pub enum Take {
    #[default]
    No,
    Asked,
    Held(HandOver),
}

/// The files this record takes from other modules, as `take` asks.
fn hand_over_of(
    store: &Store,
    states: &BTreeMap<(String, String), String>,
    own: &(String, String),
    source: &AddSource,
    candidate: &Candidate,
    take: &Take,
) -> Result<HandOver> {
    Ok(match take {
        Take::No => HandOver::default(),
        Take::Held(held) => held.clone(),
        Take::Asked => match source {
            AddSource::Overlay(paths) | AddSource::NewModule(paths) => HandOver {
                files: holders_of(store, states, own, paths.iter())?,
                supplied: false,
            },
            AddSource::CandidateDir(_) => HandOver {
                files: taken_paths(store, states, own, candidate.manifest.keys())?,
                supplied: true,
            },
            AddSource::WorkingTree => {
                return Err(crate::cli::usage(
                    "--take takes the files you name: `napl add <path>... --module <name> --take`, or the files of a candidate directory",
                ))
            }
        },
    })
}

/// Stage one module state from any of the three sources.
///
/// Ingest the staged bytes into immutable blobs, validate against the slice,
/// resolve attribution by transport or affirmation, attach usage evidence, then
/// write the staged record. Validation failures surface here with the same
/// outcome classes commit uses.
#[allow(clippy::too_many_arguments)]
pub fn add(
    workspace: &Path,
    target_name: &str,
    module: &str,
    source: &AddSource,
    attribution_path: Option<&Path>,
    usage_path: Option<&Path>,
    no_verify: bool,
    check: bool,
    take: &Take,
) -> Result<Value> {
    let target = builtin_target(target_name)?;
    let sources = crate::scrub::sources(workspace)?;
    let prompt = sources.iter().find(|s| s.module == module).ok_or_else(|| {
        error(
            OutcomeCode::MappingIntegrity,
            format!("module {module:?} has no prompt file in the workspace"),
        )
    })?;
    check_working_names(workspace, prompt)?;
    let store = disk::open(workspace);
    if prompt.kind != ModuleKind::Generated {
        if !matches!(take, Take::No) {
            return Err(takes_no_file(prompt));
        }
        let unowned = unowned_files(workspace, &store, &target, &sources)?;
        let mut record = add_landing(
            workspace,
            prompt,
            source,
            attribution_path,
            usage_path,
            no_verify,
            check,
        )?;
        record["unownedFiles"] = json!(unowned);
        crate::scrub::warn_spec(workspace, &prompt.path, &mut record);
        return Ok(record);
    }
    let root = placement_root(prompt);

    let entries = scan_source(workspace, &store, &target, module, &sources, source)?;
    let candidate = ingest(&entries, default_limits())?;
    check_candidate_shape(&target, &root, &candidate)?;
    let own = (target_name.to_string(), module.to_string());
    let states = head_states(&store, store.head()?.as_deref())?;
    let hand_over = hand_over_of(&store, &states, &own, source, &candidate, take)?;
    let releases = derive_releases(&store, &states, &own, &root, &hand_over)?;
    check_one_owner(
        &store,
        &states,
        target_name,
        module,
        candidate.manifest.keys(),
        &releases,
    )?;
    check_hand_over(
        workspace,
        &store,
        &states,
        &own,
        &candidate.files,
        &hand_over,
    )?;
    if let Err(err) = crate::surface::parse_gate(&target, &root, &candidate.files) {
        let mut data = match err.data {
            Some(Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        };
        data.insert("module".into(), json!(module));
        data.insert("notJudged".into(), not_judged());
        data.insert(
            "validations".into(),
            validations_run(attribution_path.is_some()),
        );
        return Err(crate::error::error_with(
            err.code,
            err.detail,
            Value::Object(data),
        ));
    }

    let receipt = draft_receipt_for(workspace, target_name, module, &candidate, usage_path)?;

    let resolved = resolve_attribution(
        workspace,
        &store,
        &target,
        &root,
        module,
        prompt,
        &candidate,
        attribution_path,
        no_verify,
    )?;
    let mut unowned = unowned_files(workspace, &store, &target, &sources)?;
    unowned.retain(|path| !candidate.files.contains_key(path));
    let handed = handed_over_json(&releases);
    let answered = |mut answer: Value| {
        crate::scrub::warn_spec(workspace, &prompt.path, &mut answer);
        if !handed.is_empty() {
            answer["handedOver"] = json!(handed);
        }
        resolved.answered(answer)
    };

    if check {
        return Ok(answered(json!({
            "checked": true,
            "contractVersion": crate::version::CONTRACT_VERSION,
            "module": module,
            "notJudged": not_judged(),
            "outcome": "would-stage",
            "staged": false,
            "target": target_name,
            "unownedFiles": unowned,
            "validations": validations_run(attribution_path.is_some()),
        })));
    }

    sweep_docs_records(workspace, module, target_name)?;
    let record_dir = record_dir(workspace, module, &candidate.tree_hash);
    if record_dir.exists() {
        std::fs::remove_dir_all(&record_dir).map_err(|e| disk::io(&record_dir, &e))?;
    }
    let staged_dir = record_dir.join("candidate");
    for (path, bytes) in &candidate.files {
        write_file(&staged_dir.join(path), bytes)?;
    }

    write_file(
        &record_dir.join("receipt.json"),
        &crate::canon::canonical_bytes(&receipt),
    )?;
    let prompt_path = workspace.join(&prompt.path);
    write_file(
        &record_dir.join(DOCS_PROMPT_FILE),
        &std::fs::read(&prompt_path).map_err(|e| disk::io(&prompt_path, &e))?,
    )?;
    let attribution_present = match &resolved.record {
        Some(bytes) => {
            write_file(&record_dir.join("attribution.yaml"), bytes)?;
            true
        }
        None => false,
    };
    let mut record = record_body(
        module,
        target_name,
        &candidate.tree_hash,
        attribution_present,
        if no_verify {
            AttributionMode::Escape
        } else {
            AttributionMode::Prove
        },
    );
    if !hand_over.files.is_empty() {
        record["take"] = hand_over.json();
    }
    write_record_body(&record_dir, &record)?;

    Ok(answered(json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "module": module,
        "outcome": "staged",
        "record": display_path(workspace, &record_dir),
        "target": target_name,
        "unownedFiles": unowned,
    })))
}

/// The refusal of `--take` for a module that holds no file.
fn takes_no_file(prompt: &SourceModule) -> crate::error::CompilerError {
    crate::cli::usage(&format!(
        "module {:?} is a module of `kind: {}`, which holds no file, so it takes none: drop --take",
        prompt.module,
        prompt.kind.as_str()
    ))
}

/// Refuse to stage a prompt of the working tree whose names break the rule.
fn check_working_names(workspace: &Path, prompt: &SourceModule) -> Result<()> {
    let path = workspace.join(&prompt.path);
    let text = std::fs::read_to_string(&path).map_err(|err| disk::io(&path, &err))?;
    check_names(&prompt.path, &text)
}

/// The same rule over the prompt a staged record would install: its own copy, or
/// the working-tree file when it carries none. A record that does not read is
/// left to the commit, which says so.
fn check_staged_names(workspace: &Path, record: &Path) -> Result<()> {
    let Ok(dir) = record_directory(record) else {
        return Ok(());
    };
    let Ok(meta) = record_meta(&dir) else {
        return Ok(());
    };
    let module = meta["module"].as_str().unwrap_or_default();
    let staged = dir.join(DOCS_PROMPT_FILE);
    let working = || {
        discover_sources(workspace)
            .ok()?
            .into_iter()
            .find(|source| source.module == module)
            .map(|source| source.path)
    };
    let path = meta["promptPath"]
        .as_str()
        .map(str::to_string)
        .or_else(working);
    let shown = path.unwrap_or_else(|| display_path(workspace, &staged));
    let read = if staged.is_file() {
        staged
    } else {
        workspace.join(&shown)
    };
    match std::fs::read_to_string(read) {
        Ok(text) => check_names(&shown, &text),
        Err(_) => Ok(()),
    }
}

/// `napl add` for a module that owns no output. There is no candidate, no usage
/// to meter and nothing to leave unproven, so a flag that means one is refused
/// rather than ignored, and the module lands whole against the working tree.
fn add_landing(
    workspace: &Path,
    prompt: &SourceModule,
    source: &AddSource,
    claims: Option<&Path>,
    usage_path: Option<&Path>,
    no_verify: bool,
    check: bool,
) -> Result<Value> {
    let whole = match source {
        AddSource::WorkingTree => true,
        AddSource::Overlay(paths) => paths.iter().all(|path| path == &prompt.path),
        AddSource::CandidateDir(_) | AddSource::NewModule(_) => false,
    };
    if !whole || usage_path.is_some() || no_verify {
        return Err(crate::cli::usage(&format!(
            "module {:?} is a module of `kind: {}`, so napl records its prompt and its claims and never its code: `napl add --module {} [--attribution <claims.json>] [--check]` takes no path, no --usage and no --no-verify",
            prompt.module,
            prompt.kind.as_str(),
            prompt.module
        )));
    }
    crate::kinds::stage(workspace, prompt, claims, check)
}

/// The validations `--check` actually ran, in the order the pipeline runs them.
///
/// Every one of these is a fact about the record: where the bytes may live, what
/// shape the ingest accepts, whether the recorded claims still point at
/// something, and whether the supplied evidence validates. None of them is a
/// fact about whether the code works.
fn validations_run(attribution_supplied: bool) -> Value {
    json!([
        {
            "detail": "every staged path lies inside the module's placement root and its owned globs, no path is a user-owned manifest, and no path is a derived entry-file projection",
            "judged": true,
            "name": "placement",
        },
        {
            "detail": "the staged bytes ingest into content-addressed blobs: no links or devices, no duplicate normalized paths, no absolute or parent-escaping path, nothing over the compiled-in size bounds",
            "judged": true,
            "name": "ingest",
        },
        {
            "detail": "every staged file the target claims as source parsed under the target's pinned tree-sitter grammar; a parse tree carrying an error node refuses as invalid-candidate naming the file, the first error's line, and the malformed region",
            "judged": true,
            "name": "parse gate",
            "scope": crate::surface::SOURCE_SYNTAX_SCOPE,
        },
        {
            "detail": if attribution_supplied {
                "every recorded claim was carried through the committed-to-staged and committed-to-pending diffs, and the supplied --attribution map was layered over the transported remainder and revalidated"
            } else {
                "every recorded claim was carried through the committed-to-staged and committed-to-pending diffs, and any claim the diffs do not prove is listed with both endpoints' verdicts"
            },
            "judged": true,
            "name": "attribution transport",
        },
        {
            "detail": "any supplied usage envelope was validated by its media type's registered validator and checked against the compiled-in evidence bounds",
            "judged": true,
            "name": "evidence",
        },
    ])
}

/// What `--check` deliberately did not judge.
///
/// The dry run answers a question about staging and about syntax. Whether the
/// code type checks, borrow checks, or passes its tests is the acceptance
/// battery's question, and this command never ran it, so `would-stage` means the
/// record is sound and the syntax parses, never that the code is correct.
fn not_judged() -> Value {
    json!([
        {
            "detail": "whether the staged bytes compile, type check, borrow check, or pass their tests is the acceptance battery's job and nothing here ran it; the parse gate judged syntax and only syntax, so would-stage means the record is sound and the syntax parses, never that the code is correct",
            "judged": false,
            "name": "everything past syntax",
        },
    ])
}

/// `napl add <path> [<path>...]`: stage one record per owning module.
///
/// Each path resolves to its owning module through the committed output manifest,
/// which is unique by the commit invariant that two modules never claim one path,
/// so no `--module` is needed. A path no module owns is a usage error that names
/// the owned globs which do exist, because the useful answer to "this is not
/// owned" is "here is what is".
///
/// `napl add <path> --module <name>` is the same form with the resolution
/// declared instead of derived: a file that is new in a crate several modules
/// share matches every one of their identical globs and is committed by none of
/// them, so neither the manifest nor the globs can name an owner. The author
/// names it, and the form exists precisely so that answer is sayable.
#[allow(clippy::too_many_arguments)]
pub fn add_working_tree_paths(
    workspace: &Path,
    cwd: &Path,
    target_name: &str,
    given: &[String],
    explicit_module: Option<&str>,
    attribution_path: Option<&Path>,
    usage_path: Option<&Path>,
    no_verify: bool,
    check: bool,
    take: bool,
) -> Result<Value> {
    if take && explicit_module.is_none() {
        return Err(crate::cli::usage(
            "--take needs --module <name>, the module that takes the files: `napl add <path>... --module <name> --take`",
        ));
    }
    let target = builtin_target(target_name)?;
    let sources = crate::scrub::sources(workspace)?;
    let store = disk::open(workspace);
    let ownership = committed_ownership(&store, target_name)?;

    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut prompts: Vec<SourceModule> = Vec::new();
    for raw in given {
        let path = workspace_relative(workspace, cwd, raw);
        if explicit_module.is_none() {
            if let Some(prompt) = sources.iter().find(|source| source.path == path) {
                prompts.push(prompt.clone());
                continue;
            }
        }
        let owner = match explicit_module {
            Some(named) => Some(named.to_string()),
            None => ownership
                .get(&path)
                .cloned()
                .or_else(|| sole_glob_owner(&target, &sources, &path, &ownership)),
        };
        let Some(owner) = owner else {
            return Err(covered_path(workspace, &sources, &path)?
                .unwrap_or_else(|| unowned_path(&target, &sources, &path)));
        };
        grouped.entry(owner).or_default().push(path);
    }

    prompts.retain(|prompt| !grouped.contains_key(&prompt.module));
    for source in sources
        .iter()
        .filter(|source| grouped.contains_key(&source.module))
        .chain(&prompts)
    {
        check_working_names(workspace, source)?;
    }

    let mut records: Vec<Value> = Vec::new();
    for prompt in &prompts {
        if prompt.kind != ModuleKind::Generated {
            let unowned = unowned_files(workspace, &store, &target, &sources)?;
            let mut record = add_landing(
                workspace,
                prompt,
                &AddSource::WorkingTree,
                attribution_path,
                usage_path,
                no_verify,
                check,
            )?;
            record["unownedFiles"] = json!(unowned);
            crate::scrub::warn_spec(workspace, &prompt.path, &mut record);
            records.push(record);
            continue;
        }
        if attribution_path.is_some() || usage_path.is_some() {
            return Err(crate::cli::usage(&format!(
                "{:?} is module {:?}'s prompt, and a prompt path records a docs edit: the new prompt bytes and nothing else, no attribution work and no usage. Drop --attribution and --usage, or stage code with `napl add --module {}`",
                prompt.path, prompt.module, prompt.module
            )));
        }
        let unowned = unowned_files(workspace, &store, &target, &sources)?;
        let mut record = add_docs(workspace, target_name, prompt, check)?;
        record["unownedFiles"] = json!(unowned);
        crate::scrub::warn_spec(workspace, &prompt.path, &mut record);
        records.push(record);
    }
    for (module, paths) in grouped {
        let never_recorded = explicit_module.is_some()
            && sources
                .iter()
                .any(|source| source.module == module && source.kind == ModuleKind::Generated)
            && crate::porcelain::committed_state(&store, target_name, &module)?.is_none();
        let source = if never_recorded {
            for path in &paths {
                if let Some(refusal) = covered_path(workspace, &sources, path)? {
                    return Err(refusal);
                }
            }
            AddSource::NewModule(paths)
        } else {
            AddSource::Overlay(paths)
        };
        records.push(add(
            workspace,
            target_name,
            &module,
            &source,
            attribution_path,
            usage_path,
            no_verify,
            check,
            &if take { Take::Asked } else { Take::No },
        )?);
    }
    Ok(staged_payload(target_name, records))
}

/// What one prompt file has done to the committed prompt it is judged against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptDrift {
    /// The two files are byte-identical, prose included. There is no docs edit
    /// to record.
    Unchanged,
    /// The file's bytes moved and neither the frontmatter nor the semantic body
    /// did: the one drift a docs record carries. Usually that is prose inside a
    /// docs fence, and it is deliberately not only that, because a line ending
    /// or a trailing space is also a byte the file moved and also nothing the
    /// module is keyed on. The verdict claims what it proved.
    DocsOnly,
    /// The module state names no prompt object, so the store holds no committed
    /// copy of the file. Nothing can be called drift against a baseline that does
    /// not exist, and the module's next ordinary commit records one.
    NoBaseline,
    /// The frontmatter moved. `deps`, `targets`, `roots` and `tests` all feed
    /// identities the module is keyed on, so this is a module change wearing a
    /// docs edit's clothes. The line is a line of the file, the coordinate an
    /// author can act on.
    Frontmatter {
        line: u32,
        committed: String,
        working: String,
    },
    /// The drift reached outside the docs fences. The line is the first semantic
    /// body line that moved, in the coordinate system attribution endpoints name.
    Semantic {
        line: u32,
        committed: String,
        working: String,
    },
}

/// Judge one prompt file against a committed baseline.
///
/// Two byte strings have to hold still for a docs edit to be a docs edit: the
/// frontmatter, because `deps` feeds the input key and `tests` feeds the case
/// set, and the semantic body, because it is what every identity derivation
/// consumes. Prose is what is left, and prose is all a docs record may move. The
/// judgment is a pure function of the two files, so `add`, the empty-commit
/// teacher, `status` and the install recheck can never disagree about it.
///
/// The two sides are read differently on purpose. The working file is what the
/// door is being asked to install, so the door judges it whole. The committed
/// file is history, so it is only split: bytes recorded under a grammar that has
/// since tightened still say what their semantic body was, and an edit that heals
/// them is exactly the edit a docs record carries.
pub fn judge_prompt(path: &str, committed: &str, working: &str) -> Result<PromptDrift> {
    if committed == working {
        return Ok(PromptDrift::Unchanged);
    }
    let committed_front = crate::source::frontmatter_text(path, committed)?;
    let working_front = crate::source::frontmatter_text(path, working)?;
    if committed_front != working_front {
        let (line, was, is) = first_difference(&committed_front, &working_front);
        return Ok(PromptDrift::Frontmatter {
            line: line + 1,
            committed: was,
            working: is,
        });
    }
    let committed_body = crate::source::semantic_body(path, committed)?;
    let working_body = crate::source::parse_source(path, working)?.normalized_body;
    if committed_body != working_body {
        let (line, was, is) = first_difference(&committed_body, &working_body);
        return Ok(PromptDrift::Semantic {
            line,
            committed: was,
            working: is,
        });
    }
    Ok(PromptDrift::DocsOnly)
}

/// Judge the working-tree prompt of one module against its committed state,
/// answering the verdict beside the state key the verdict was reached against.
///
/// That key is the base a docs record names. Reading it here and carrying it on
/// the record is what makes the install recheck a real one: a transition names
/// its base and fails on mismatch rather than recalculating a base from whatever
/// the head happens to be when commit runs.
fn prompt_drift(
    store: &Store,
    target_name: &str,
    prompt: &SourceModule,
) -> Result<(PromptDrift, String)> {
    let Some((base_state_key, state)) =
        crate::porcelain::committed_state_at(store, target_name, &prompt.module)?
    else {
        return Err(error(
            OutcomeCode::InvalidCandidate,
            format!(
                "module {:?} has no committed state for target {target_name:?}, so there is no committed prompt for a docs edit to differ from; commit the module first with `napl add --module {}`",
                prompt.module, prompt.module
            ),
        ));
    };
    let Some(object) = &state.prompt else {
        return Ok((PromptDrift::NoBaseline, base_state_key));
    };
    let committed = committed_prompt(store, object, &prompt.module)?;
    let working = std::fs::read_to_string(store.workspace.join(&prompt.path))
        .map_err(|e| disk::io(&store.workspace.join(&prompt.path), &e))?;
    Ok((
        judge_prompt(&prompt.path, &committed, &working)?,
        base_state_key,
    ))
}

/// The committed prompt file a state's prompt object names.
pub fn committed_prompt(store: &Store, object: &str, module: &str) -> Result<String> {
    String::from_utf8(get_blob(store, object)?).map_err(|_| {
        error(
            OutcomeCode::StoreIntegrity,
            format!("the committed prompt of module {module:?} is not valid UTF-8"),
        )
    })
}

/// The first line two bodies disagree on, one-based, beside both spellings.
///
/// A body that is a prefix of the other disagrees at the first line past the
/// shorter one, so a pure insertion or deletion names a line rather than nothing.
fn first_difference(committed: &str, working: &str) -> (u32, String, String) {
    let left: Vec<&str> = committed.lines().collect();
    let right: Vec<&str> = working.lines().collect();
    for index in 0..left.len().max(right.len()) {
        let a = left.get(index).copied().unwrap_or_default();
        let b = right.get(index).copied().unwrap_or_default();
        if a != b {
            return (index as u32 + 1, a.to_string(), b.to_string());
        }
    }
    (
        left.len().max(right.len()) as u32,
        String::new(),
        String::new(),
    )
}

/// `napl add <prompt-path>`: stage a docs record.
///
/// The record is the new prompt bytes and nothing else: no candidate tree, no
/// attribution work, no usage. Commit installs it by writing the new prompt
/// object and re-pointing the module's prompt at it, and every derived fact
/// holds. Drift that reaches outside the docs fences refuses here rather than at
/// commit, naming the first semantic line that moved, because a docs record that
/// smuggled a semantic edit would be an unreviewed module change.
fn add_docs(
    workspace: &Path,
    target_name: &str,
    prompt: &SourceModule,
    check: bool,
) -> Result<Value> {
    let store = disk::open(workspace);
    if let Some(carrier) = module_record_for(workspace, &prompt.module, target_name)? {
        return Err(crate::error::error_with(
            OutcomeCode::InvalidCandidate,
            format!(
                "module {:?} already has a staged record at {carrier} that carries {:?}, docs fences included, so there is nothing for a docs record to add; commit that record, or re-stage it with `napl add --module {}` to pick up this edit",
                prompt.module, prompt.path, prompt.module
            ),
            json!({
                "module": prompt.module,
                "promptPath": prompt.path,
                "reason": "already-carried",
                "record": carrier,
                "teaches": format!("napl add --module {}", prompt.module),
            }),
        ));
    }
    let (drift, base_state_key) = prompt_drift(&store, target_name, prompt)?;
    match drift {
        PromptDrift::Unchanged => {
            return Err(error(
                OutcomeCode::InvalidCandidate,
                format!(
                    "{:?} matches the committed prompt of module {:?} byte for byte, so there is no docs edit to record",
                    prompt.path, prompt.module
                ),
            ));
        }
        PromptDrift::NoBaseline => {
            return Err(error(
                OutcomeCode::InvalidCandidate,
                format!(
                    "module {:?} names no committed prompt object, so the store holds no copy of {:?} to prove a docs edit against; its next ordinary commit records that baseline and the docs door opens",
                    prompt.module, prompt.path
                ),
            ));
        }
        PromptDrift::Frontmatter {
            line,
            committed,
            working,
        } => {
            return Err(crate::error::error_with(
                OutcomeCode::InvalidCandidate,
                format!(
                    "{:?} changed module {:?} in its frontmatter: file line {line} moved from {committed:?} to {working:?}. The frontmatter declares dependencies, targets, roots and cases, every one of which the module is keyed on, so this is not a docs edit; stage a real change with `napl add --module {}`",
                    prompt.path, prompt.module, prompt.module
                ),
                json!({
                    "committedLine": committed,
                    "frontmatterLine": line,
                    "module": prompt.module,
                    "promptPath": prompt.path,
                    "teaches": format!("napl add --module {}", prompt.module),
                    "workingLine": working,
                }),
            ));
        }
        PromptDrift::Semantic {
            line,
            committed,
            working,
        } => {
            return Err(crate::error::error_with(
                OutcomeCode::InvalidCandidate,
                format!(
                    "{:?} changed module {:?} outside its docs fences: semantic body line {line} moved from {committed:?} to {working:?}. A prompt path records a docs edit and nothing else; stage a real change with `napl add --module {}`",
                    prompt.path, prompt.module, prompt.module
                ),
                json!({
                    "committedLine": committed,
                    "module": prompt.module,
                    "promptPath": prompt.path,
                    "semanticLine": line,
                    "teaches": format!("napl add --module {}", prompt.module),
                    "workingLine": working,
                }),
            ));
        }
        PromptDrift::DocsOnly => {}
    }

    let bytes = std::fs::read(workspace.join(&prompt.path))
        .map_err(|e| disk::io(&workspace.join(&prompt.path), &e))?;
    if check {
        return Ok(json!({
            "checked": true,
            "contractVersion": crate::version::CONTRACT_VERSION,
            "kind": DOCS_RECORD,
            "module": prompt.module,
            "notJudged": not_judged(),
            "outcome": "would-stage",
            "promptPath": prompt.path,
            "staged": false,
            "target": target_name,
            "validations": docs_validations(),
        }));
    }

    let object =
        napl_store::store_hash::object_name(napl_store::store_hash::ObjectKind::Blob, &bytes);
    sweep_docs_records(workspace, &prompt.module, target_name)?;
    let record_dir = record_dir(workspace, &prompt.module, &object);
    if record_dir.exists() {
        std::fs::remove_dir_all(&record_dir).map_err(|e| disk::io(&record_dir, &e))?;
    }
    write_file(&record_dir.join(DOCS_PROMPT_FILE), &bytes)?;
    let record = json!({
        "baseStateKey": base_state_key,
        "kind": DOCS_RECORD,
        "module": prompt.module,
        "prompt": object,
        "promptPath": prompt.path,
        "receiptVersion": crate::receipt::RECEIPT_VERSION,
        "target": target_name,
    });
    write_file(
        &record_dir.join("record.json"),
        &crate::canon::canonical_bytes(&record),
    )?;
    Ok(json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "kind": DOCS_RECORD,
        "module": prompt.module,
        "outcome": "staged",
        "promptPath": prompt.path,
        "record": display_path(workspace, &record_dir),
        "target": target_name,
    }))
}

/// The staged module record for one module and target, if one is staged.
///
/// A module record is any staged record that is not a docs record: it carries a
/// candidate tree and, with it, the prompt file the commit will install.
fn module_record_for(workspace: &Path, module: &str, target_name: &str) -> Result<Option<String>> {
    for record in staged_records(workspace)? {
        if record.module != module || record.target != target_name {
            continue;
        }
        if record_meta(&record.path)?["kind"].as_str() == Some(DOCS_RECORD) {
            continue;
        }
        return Ok(Some(record.relative));
    }
    Ok(None)
}

/// Remove every staged docs record for one module and target.
fn sweep_docs_records(workspace: &Path, module: &str, target_name: &str) -> Result<()> {
    for record in staged_records(workspace)? {
        if record.module != module || record.target != target_name {
            continue;
        }
        if record_meta(&record.path)?["kind"].as_str() != Some(DOCS_RECORD) {
            continue;
        }
        sweep_record(workspace, &record.path)?;
    }
    Ok(())
}

/// The `kind` a docs record carries, the one spelling commit branches on.
pub const DOCS_RECORD: &str = "docs";

/// The staged prompt file inside a docs record directory.
pub const DOCS_PROMPT_FILE: &str = "prompt.napl";

/// The validations a docs record's dry run actually ran.
fn docs_validations() -> Value {
    json!([
        {
            "detail": "the working-tree prompt parses, and its docs fences validate under the docs vocabulary",
            "judged": true,
            "name": "prompt grammar",
        },
        {
            "detail": "the prompt file's bytes moved while its frontmatter and its semantic body stayed byte-identical to the committed ones, so no identity the module is keyed on moved",
            "judged": true,
            "name": "docs-only drift",
        },
    ])
}

/// The payload every `add` form reports.
///
/// `records` is the whole truth, one entry per staged module. A single-record
/// invocation also states its module and record at the top level, because that is
/// what a caller pipes straight into `commit --staged`.
pub fn staged_payload(target_name: &str, mut records: Vec<Value>) -> Value {
    let mut payload = serde_json::Map::new();
    if let Some(unowned) = take_unowned(&mut records) {
        payload.insert("unownedFiles".into(), unowned);
    }
    payload.insert(
        "contractVersion".into(),
        json!(crate::version::CONTRACT_VERSION),
    );
    let checked = records
        .iter()
        .all(|record| record["checked"].as_bool().unwrap_or(false));
    payload.insert(
        "outcome".into(),
        json!(if checked && !records.is_empty() {
            "would-stage"
        } else {
            "staged"
        }),
    );
    payload.insert("staged".into(), json!(!checked || records.is_empty()));
    payload.insert("target".into(), json!(target_name));
    if records.len() == 1 {
        payload.insert("target".into(), records[0]["target"].clone());
        payload.insert("module".into(), records[0]["module"].clone());
        if let Some(record) = records[0].get("record") {
            payload.insert("record".into(), record.clone());
        }
        for key in [
            "validations",
            "notJudged",
            "droppedClaims",
            "handedOver",
            "findings",
        ] {
            if let Some(value) = records[0].get(key) {
                payload.insert(key.into(), value.clone());
            }
        }
    }
    payload.insert("records".into(), Value::Array(records));
    Value::Object(payload)
}

/// The files no module owns once every record of this answer is counted: each
/// record lists what is left beside its own candidate, so what every list names
/// is what the invocation leaves unowned.
fn take_unowned(records: &mut [Value]) -> Option<Value> {
    let mut left: Option<BTreeSet<String>> = None;
    for record in records {
        let Some(Value::Array(listed)) = record
            .as_object_mut()
            .and_then(|members| members.remove("unownedFiles"))
        else {
            continue;
        };
        let listed: BTreeSet<String> = listed
            .iter()
            .filter_map(|path| path.as_str().map(str::to_string))
            .collect();
        left = Some(match left {
            Some(earlier) => earlier.intersection(&listed).cloned().collect(),
            None => listed,
        });
    }
    left.filter(|paths| !paths.is_empty())
        .map(|paths| json!(paths))
}

/// Resolve a path as the caller spelled it to a workspace-relative path.
///
/// A path already spelled relative to the workspace wins, so the spelling every
/// napl payload uses round-trips. Otherwise it is resolved against the working
/// directory, which is what a shell completion produces.
fn workspace_relative(workspace: &Path, cwd: &Path, given: &str) -> String {
    let normalized = given.replace('\\', "/");
    let direct = normalized.trim_start_matches("./").to_string();
    if workspace.join(&direct).exists() {
        return direct;
    }
    let absolute = if Path::new(given).is_absolute() {
        PathBuf::from(given)
    } else {
        cwd.join(given)
    };
    match absolute.strip_prefix(workspace) {
        Ok(rest) => rest.to_string_lossy().replace('\\', "/"),
        Err(_) => direct,
    }
}

/// The committed `path -> module` ownership map for one target.
fn committed_ownership(store: &Store, target_name: &str) -> Result<BTreeMap<String, String>> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    let Some(head) = store.head()? else {
        return Ok(out);
    };
    for ((state_target, module), hash) in snapshot_states(store, &head)? {
        if state_target != target_name {
            continue;
        }
        let state = read_module_state(store, &hash)?;
        if !crate::store_view::has_object(store, &state.output_tree) {
            continue;
        }
        for path in flatten_tree(store, &state.output_tree)?.into_keys() {
            out.insert(path, module.clone());
        }
    }
    Ok(out)
}

/// The module a not-yet-committed path belongs to, when exactly one module's
/// owned globs match it and no module has committed it.
///
/// Where several prompts share one crate their owned globs are identical, so this
/// answers `None` rather than picking one: a new file in a shared crate is a
/// declaration the author has to make, through `--module` or an explicit
/// candidate directory.
fn sole_glob_owner(
    target: &TargetDef,
    sources: &[SourceModule],
    path: &str,
    ownership: &BTreeMap<String, String>,
) -> Option<String> {
    if ownership.contains_key(path) {
        return None;
    }
    let mut matched: Vec<&SourceModule> = sources
        .iter()
        .filter(|source| source.targets.iter().any(|t| t == &target.name))
        .filter(|source| is_owned_path(target, &placement_root(source), path))
        .collect();
    matched.dedup_by(|a, b| a.module == b.module);
    match matched.as_slice() {
        [only] => Some(only.module.clone()),
        _ => None,
    }
}

/// The refusal a covered path earns, naming the anchored module that describes it,
/// or `None` when no anchored module covers it.
fn covered_path(
    workspace: &Path,
    sources: &[SourceModule],
    path: &str,
) -> Result<Option<crate::error::CompilerError>> {
    for source in sources {
        if source.kind == ModuleKind::Anchored
            && crate::workspace::covered_files(workspace, &source.covers)?.contains_key(path)
        {
            return Ok(Some(crate::cli::usage(&format!(
                "{path:?} is code the anchored module {:?} covers, and napl never stages covered code; `napl add --module {}` records the module's claims against it",
                source.module, source.module
            ))));
        }
    }
    Ok(None)
}

/// The refusal a path no module owns earns: a usage error that lists the owned
/// globs which do exist, so the reader learns the shape of what is ownable
/// instead of only that this was not.
fn unowned_path(
    target: &TargetDef,
    sources: &[SourceModule],
    path: &str,
) -> crate::error::CompilerError {
    let mut globs: BTreeSet<String> = BTreeSet::new();
    for source in sources {
        if !source.targets.iter().any(|t| t == &target.name) {
            continue;
        }
        for glob in owned_globs(target, &placement_root(source)) {
            globs.insert(glob);
        }
    }
    let listed: Vec<String> = globs.into_iter().collect();
    crate::cli::usage(&format!(
        "no module owns {path:?}, so there is nothing to stage it as. The owned globs that exist are: {}",
        listed.join(", ")
    ))
}

/// Turn one add source into the entry list ingestion judges.
fn scan_source(
    workspace: &Path,
    store: &Store,
    target: &TargetDef,
    module: &str,
    sources: &[SourceModule],
    source: &AddSource,
) -> Result<Vec<ScannedEntry>> {
    match source {
        AddSource::CandidateDir(dir) => scan_candidate(dir),
        AddSource::Overlay(paths) => {
            let mut staged = committed_output(store, &target.name, module)?;
            if staged.is_empty()
                && crate::porcelain::committed_state(store, &target.name, module)?.is_none()
            {
                return Err(error(
                    OutcomeCode::InvalidCandidate,
                    format!(
                        "module {module:?} has no committed output to overlay onto; stage the whole tree with --module {module} or an explicit candidate directory"
                    ),
                ));
            }
            for path in paths {
                match std::fs::read(workspace.join(path)) {
                    Ok(bytes) => {
                        staged.insert(path.clone(), bytes);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        staged.remove(path);
                    }
                    Err(e) => return Err(disk::io(&workspace.join(path), &e)),
                }
            }
            Ok(entries_from(&staged))
        }
        AddSource::WorkingTree => {
            let staged = working_tree_output(workspace, store, target, module, sources)?;
            if staged.is_empty() {
                return Err(nothing_stageable(
                    workspace, store, target, module, sources,
                )?);
            }
            Ok(entries_from(&staged))
        }
        AddSource::NewModule(paths) => {
            let mut staged = working_tree_output(workspace, store, target, module, sources)?;
            for path in paths {
                let full = workspace.join(path);
                let bytes = std::fs::read(&full).map_err(|e| disk::io(&full, &e))?;
                staged.insert(path.clone(), bytes);
            }
            Ok(entries_from(&staged))
        }
    }
}

/// A module's owned tree as it sits on disk: its committed paths that are still
/// there, and the files it owns by elimination or by name.
fn working_tree_output(
    workspace: &Path,
    store: &Store,
    target: &TargetDef,
    module: &str,
    sources: &[SourceModule],
) -> Result<BTreeMap<String, Vec<u8>>> {
    let committed = committed_output(store, &target.name, module)?;
    let mut staged: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for path in committed.keys() {
        match std::fs::read(workspace.join(path)) {
            Ok(bytes) => {
                staged.insert(path.clone(), bytes);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(disk::io(&workspace.join(path), &e)),
        }
    }
    for path in unclaimed_working_paths(workspace, store, target, module, sources)? {
        let bytes = std::fs::read(workspace.join(&path))
            .map_err(|e| disk::io(&workspace.join(&path), &e))?;
        staged.insert(path, bytes);
    }
    Ok(staged)
}

/// The refusal for a module whose owned tree holds nothing stageable.
///
/// The usual cause is that the only file under the crate's source directory is
/// the entry file, which is a derived projection this module may not own. A
/// refusal that says "owns nothing" while a file plainly sits there reads as a
/// bug, so it names which present paths are projections and what the first legal
/// file would be. The obvious wrong next move, hand-writing the entry file, is
/// warned against here rather than one rejection later.
fn nothing_stageable(
    workspace: &Path,
    store: &Store,
    target: &TargetDef,
    module: &str,
    sources: &[SourceModule],
) -> Result<crate::error::CompilerError> {
    let root = sources
        .iter()
        .find(|s| s.module == module)
        .map(placement_root)
        .unwrap_or_default();
    let present: Vec<Value> = crate::porcelain::projection_labels(target, &root)
        .into_iter()
        .filter(|label| {
            label["path"]
                .as_str()
                .is_some_and(|path| workspace.join(path).is_file())
        })
        .collect();
    let first = crate::porcelain::first_output(target, &root, module);
    let hint = match first["path"].as_str() {
        Some(path) => format!(
            "; the first legal file would be {path:?}, and the crate's entry file is not one of this module's to write"
        ),
        None => String::new(),
    };
    let held = recorded_or_covered(workspace, store, sources)?;
    let unowned = unowned_in_crate(workspace, target, &root, &held)?;
    let way_on = if unowned.is_empty() {
        "Write an owned file, or stage an explicit candidate directory".to_string()
    } else {
        format!(
            "No unowned file of its crate is named for it. Unowned files: {}. Add one with `napl add <path> --module {module}`",
            unowned.join(", ")
        )
    };
    let mut data = json!({
        "firstOutput": first,
        "ownedGlobs": owned_globs(target, &root),
        "placementRoot": root,
        "projectionsPresent": present,
    });
    if !unowned.is_empty() {
        data["unownedFiles"] = json!(unowned);
    }
    Ok(crate::error::error_with(
        OutcomeCode::InvalidCandidate,
        format!("module {module:?} owns nothing stageable in the working tree yet{hint}. {way_on}"),
        data,
    ))
}

/// Working-tree files under a module's owned globs that no module of any target
/// holds and no other module's globs also match, which this module owns by
/// elimination, and, for a module never recorded, the unowned files named for it.
/// Hidden and ignored files, manifests, entry files and the code an anchored
/// module covers are never taken. A source directory reached through a link is
/// walked too, where no ignore rule can be read for what lies behind it.
pub fn unclaimed_working_paths(
    workspace: &Path,
    store: &Store,
    target: &TargetDef,
    module: &str,
    sources: &[SourceModule],
) -> Result<Vec<String>> {
    let ownership = committed_ownership(store, &target.name)?;
    let Some(source) = sources.iter().find(|s| s.module == module) else {
        return Ok(Vec::new());
    };
    let root = placement_root(source);
    let src_dir = crate::paths::join_root(&root, &target.source_dir);
    let states = head_states(store, store.head()?.as_deref())?;
    let held = held_by_others(store, &states, &(target.name.clone(), module.to_string()))?;
    let mut covered: BTreeSet<String> = BTreeSet::new();
    hold_covered(workspace, sources, &mut covered)?;
    let entry_files = entry_file_paths(&root);
    let linked = Path::new(&src_dir)
        .ancestors()
        .any(|dir| !dir.as_os_str().is_empty() && workspace.join(dir).is_symlink());
    let mut out: Vec<String> = Vec::new();
    files_below(workspace, &src_dir, &mut out)?;
    out.retain(|path| {
        is_owned_path(target, &root, path)
            && !is_manifest_path(target, path)
            && !entry_files.contains(path)
            && !held.contains_key(path)
            && !covered.contains(path)
            && sole_glob_owner(target, sources, path, &ownership).as_deref() == Some(module)
            && (linked || is_source(workspace, &src_dir, path))
    });
    out.sort();
    if crate::porcelain::committed_state(store, &target.name, module)?.is_none() {
        let file = format!("{src_dir}/{module}.{}", target.source_extension);
        let below = format!("{src_dir}/{module}/");
        let recorded = recorded_or_covered(workspace, store, sources)?;
        out.extend(
            unowned_in_crate(workspace, target, &root, &recorded)?
                .into_iter()
                .filter(|path| *path == file || path.starts_with(&below)),
        );
        out.sort();
        out.dedup();
    }
    Ok(out)
}

/// Whether a file under a source directory is anybody's source: hidden and
/// ignored files, links and nested workspaces are not.
fn is_source(workspace: &Path, source_dir: &str, path: &str) -> bool {
    covers_path(workspace, &[format!("{source_dir}/**")], path)
}

/// The source files of the crates that hold recorded modules which no module
/// owns, sorted: not recorded by any target, not carried by a staged record
/// waiting for commit, and not covered by an anchored module.
pub(crate) fn unowned_files(
    workspace: &Path,
    store: &Store,
    target: &TargetDef,
    sources: &[SourceModule],
) -> Result<Vec<String>> {
    let mut committed = committed_trees(store)?;
    let mut roots: BTreeSet<String> = sources.iter().map(placement_root).collect();
    roots.extend(committed.iter().filter_map(|tree| {
        let prompt = tree.prompt_path.as_deref()?;
        Some(
            prompt
                .rsplit_once('/')
                .map_or_else(String::new, |(dir, _)| dir.to_string()),
        )
    }));
    roots.retain(|root| {
        let src_dir = crate::paths::join_root(root, &target.source_dir);
        committed
            .iter()
            .filter(|tree| tree.target == target.name)
            .flat_map(|tree| &tree.paths)
            .any(|path| crate::paths::is_under(path, &src_dir))
    });
    if roots.is_empty() {
        return Ok(Vec::new());
    }
    let mut held: BTreeSet<String> = committed
        .iter_mut()
        .flat_map(|tree| std::mem::take(&mut tree.paths))
        .collect();
    hold_covered(workspace, sources, &mut held)?;
    for record in staged_records(workspace)? {
        let candidate = record.path.join("candidate");
        let mut carried: Vec<String> = Vec::new();
        files_below(&candidate, "", &mut carried)?;
        held.extend(carried);
    }
    let mut out: BTreeSet<String> = BTreeSet::new();
    for root in roots {
        out.extend(unowned_in_crate(workspace, target, &root, &held)?);
    }
    Ok(out.into_iter().collect())
}

/// What one committed state owns.
struct CommittedTree {
    target: String,
    paths: Vec<String>,
    prompt_path: Option<String>,
}

fn committed_trees(store: &Store) -> Result<Vec<CommittedTree>> {
    let Some(head) = store.head()? else {
        return Ok(Vec::new());
    };
    let mut out: Vec<CommittedTree> = Vec::new();
    for ((target, _), hash) in snapshot_states(store, &head)? {
        let state = read_module_state(store, &hash)?;
        let paths = if has_object(store, &state.output_tree) {
            flatten_tree(store, &state.output_tree)?
                .into_keys()
                .collect()
        } else {
            Vec::new()
        };
        out.push(CommittedTree {
            target,
            paths,
            prompt_path: state.prompt_path,
        });
    }
    Ok(out)
}

/// Every path a module of any target has committed, with the code every anchored
/// module covers.
fn recorded_or_covered(
    workspace: &Path,
    store: &Store,
    sources: &[SourceModule],
) -> Result<BTreeSet<String>> {
    let mut out: BTreeSet<String> = committed_trees(store)?
        .into_iter()
        .flat_map(|tree| tree.paths)
        .collect();
    hold_covered(workspace, sources, &mut out)?;
    Ok(out)
}

fn hold_covered(
    workspace: &Path,
    sources: &[SourceModule],
    held: &mut BTreeSet<String>,
) -> Result<()> {
    for source in sources {
        if source.kind == ModuleKind::Anchored {
            held.extend(covered_files(workspace, &source.covers)?.into_keys());
        }
    }
    Ok(())
}

/// The files under one crate's source directory that are not held: every file a
/// module could own, the entry file, `main.rs` and manifests aside. Hidden and
/// ignored files are nobody's source.
fn unowned_in_crate(
    workspace: &Path,
    target: &TargetDef,
    root: &str,
    held: &BTreeSet<String>,
) -> Result<Vec<String>> {
    let src_dir = crate::paths::join_root(root, &target.source_dir);
    let mut found: Vec<String> = Vec::new();
    files_below(workspace, &src_dir, &mut found)?;
    let entry_files = projection_owned_paths(target, root);
    let main = format!("{src_dir}/main.{}", target.source_extension);
    found.retain(|path| {
        !held.contains(path)
            && !entry_files.contains(path)
            && *path != main
            && !is_manifest_path(target, path)
            && is_source(workspace, &src_dir, path)
    });
    found.sort();
    Ok(found)
}

/// The files under `base`/`dir`, named from `base`. A directory that cannot be
/// read ends the walk with its error.
fn files_below(base: &Path, dir: &str, out: &mut Vec<String>) -> Result<()> {
    let full = base.join(dir);
    let entries = match std::fs::read_dir(&full) {
        Ok(entries) => entries,
        Err(e) if vanished(&e) => return Ok(()),
        Err(e) => return Err(disk::io(&full, &e)),
    };
    for entry in entries {
        let entry = entry.map_err(|e| disk::io(&full, &e))?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        let path = crate::paths::join_root(dir, &name);
        let kind = entry.file_type().map_err(|e| disk::io(&entry.path(), &e))?;
        if kind.is_dir() {
            files_below(base, &path, out)?;
        } else if kind.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn entries_from(files: &BTreeMap<String, Vec<u8>>) -> Vec<ScannedEntry> {
    files
        .iter()
        .map(|(path, bytes)| ScannedEntry {
            path: path.clone(),
            kind: EntryKind::File,
            bytes: bytes.clone(),
        })
        .collect()
}

/// A module's committed output as `path -> bytes`.
fn committed_output(
    store: &Store,
    target_name: &str,
    module: &str,
) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut out: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let Some(state) = crate::porcelain::committed_state(store, target_name, module)? else {
        return Ok(out);
    };
    if !crate::store_view::has_object(store, &state.output_tree) {
        return Ok(out);
    }
    for (path, (blob, _mode)) in flatten_tree(store, &state.output_tree)? {
        out.insert(path, get_blob(store, &blob)?);
    }
    Ok(out)
}

/// The wire spelling of an attribution mode on a staged record.
pub fn mode_slug(mode: AttributionMode) -> &'static str {
    match mode {
        AttributionMode::Prove => "prove",
        AttributionMode::PreProven => "pre-proven",
        AttributionMode::Escape => "escape",
    }
}

/// Write the staged record's metadata: what commit needs to find the pieces and
/// to know how the attribution update was meant to be judged.
///
/// The mode rides the record rather than the command line so that a staged
/// record commits the same way whoever picks it up. A record written before
/// modes existed carries only `noVerify` and reads as `escape` or `prove`.
pub fn write_record(
    record_dir: &Path,
    module: &str,
    target_name: &str,
    tree_hash: &str,
    attribution_present: bool,
    mode: AttributionMode,
) -> Result<()> {
    write_record_body(
        record_dir,
        &record_body(module, target_name, tree_hash, attribution_present, mode),
    )
}

fn record_body(
    module: &str,
    target_name: &str,
    tree_hash: &str,
    attribution_present: bool,
    mode: AttributionMode,
) -> Value {
    json!({
        "attribution": attribution_present,
        "candidateTreeHash": tree_hash,
        "mode": mode_slug(mode),
        "module": module,
        "noVerify": mode == AttributionMode::Escape,
        "receiptVersion": crate::receipt::RECEIPT_VERSION,
        "target": target_name,
    })
}

fn write_record_body(record_dir: &Path, record: &Value) -> Result<()> {
    write_file(
        &record_dir.join("record.json"),
        &crate::canon::canonical_bytes(record),
    )
}

/// The workspace-relative directory a staged record for one candidate lives in.
pub fn record_dir(workspace: &Path, module: &str, tree_hash: &str) -> PathBuf {
    workspace.join(STAGING_DIR).join(format!(
        "{}-{}",
        crate::paths::encode_name(module),
        &tree_hash[..16]
    ))
}

/// The workspace-relative spelling of a path, the form `add` reports and
/// `commit --staged` accepts.
pub fn relative_record(workspace: &Path, path: &Path) -> String {
    display_path(workspace, path)
}

/// What attribution resolution hands `add`: the record to stage, and the
/// recorded claims a claim map removed.
struct Resolved {
    record: Option<Vec<u8>>,
    dropped: Vec<Value>,
}

impl Resolved {
    fn of(record: Option<Vec<u8>>) -> Resolved {
        Resolved {
            record,
            dropped: Vec::new(),
        }
    }

    /// The answer of `add`, saying what was dropped when anything was.
    fn answered(&self, mut answer: Value) -> Value {
        if !self.dropped.is_empty() {
            answer["droppedClaims"] = json!(self.dropped);
        }
        answer
    }
}

/// Resolve the attribution update that rides this stage.
///
/// The order is transport first, affirmation second, refusal last. When the
/// diffs carry every recorded claim, nothing is asked for: the paperwork updates
/// itself as a consequence of the diff already being content-addressed on both
/// sides. When they do not, the listed claims are what `--attribution` affirms,
/// and an explicit map that covers the whole record still wins whole, because an
/// author reshaping a mapping is allowed to say so outright. A map whose entries
/// name claims edits the record claim by claim instead, and a staged record's own
/// map is already the whole resolved map, so it is taken as it stands.
#[allow(clippy::too_many_arguments)]
fn resolve_attribution(
    workspace: &Path,
    store: &Store,
    target: &TargetDef,
    root: &str,
    module: &str,
    prompt: &SourceModule,
    candidate: &Candidate,
    attribution_path: Option<&Path>,
    no_verify: bool,
) -> Result<Resolved> {
    let body_lines = prompt.normalized_body.lines().count() as u32;
    let transport = || transport_for(workspace, store, target, module, prompt, candidate);
    let Some(path) = attribution_path else {
        if no_verify {
            return Ok(Resolved::of(None));
        }
        let Some((_, outcome)) = transport()? else {
            let whole = attribution::whole_map(module, &target.name, &candidate.files);
            attribution::validate(target, root, module, &candidate.files, body_lines, &whole)?;
            return Ok(Resolved::of(Some(attribution::to_yaml(&whole))));
        };
        let (outcome, affirmed) = self_affirm(outcome, &candidate.files, &prompt.normalized_body);
        if !outcome.complete() {
            let mut payload = refusal_payload(module, &outcome.refusals);
            if let Some(object) = payload.as_object_mut() {
                object.insert("affirmedFromReferenceRecord".into(), json!(affirmed));
            }
            return Err(crate::error::error_with(
                OutcomeCode::InvalidCandidate,
                refusal_detail(module, &outcome.refusals),
                payload,
            ));
        }
        let carried = outcome.record;
        attribution::validate(target, root, module, &candidate.files, body_lines, &carried)?;
        return Ok(Resolved::of(Some(attribution::to_yaml(&carried))));
    };

    let bytes = std::fs::read(path).map_err(|e| disk::io(path, &e))?;
    let supplied = match parse_map(&bytes) {
        Ok(supplied) => supplied,
        Err(_) if no_verify => return Ok(Resolved::of(Some(bytes))),
        Err(err) => return Err(err),
    };
    match supplied {
        SuppliedMap::Entries(_) if no_verify => Ok(Resolved::of(Some(bytes))),
        SuppliedMap::Entries(map) => {
            let Some((_, outcome)) = transport()? else {
                attribution::validate(target, root, module, &candidate.files, body_lines, &map)?;
                return Ok(Resolved::of(Some(bytes)));
            };
            let layered = if path.starts_with(workspace.join(STAGING_DIR)) {
                map
            } else {
                layer_affirmations(module, &outcome, &map)?
            };
            attribution::validate(target, root, module, &candidate.files, body_lines, &layered)?;
            Ok(Resolved::of(Some(attribution::to_yaml(&layered))))
        }
        SuppliedMap::Claims {
            module: named_module,
            target: named_target,
            edits,
        } => {
            let empty = || {
                let record = Attribution {
                    module: module.to_string(),
                    target: target.name.clone(),
                    stale: false,
                    entries: Vec::new(),
                };
                let outcome = TransportOutcome {
                    record: record.clone(),
                    refusals: Vec::new(),
                };
                (record, outcome)
            };
            let (recorded, outcome) = transport()?.unwrap_or_else(empty);
            let (outcome, affirmed) =
                self_affirm(outcome, &candidate.files, &prompt.normalized_body);
            let (entries, dropped) = layer_claims(module, &outcome, affirmed, edits)?;
            let layered = Attribution {
                module: named_module,
                target: named_target,
                stale: outcome.record.stale,
                entries,
            };
            if !no_verify {
                attribution::validate(
                    target,
                    root,
                    module,
                    &candidate.files,
                    body_lines,
                    &layered,
                )?;
            }
            Ok(Resolved {
                record: Some(attribution::to_yaml(&layered)),
                dropped: dropped
                    .into_iter()
                    .map(|index| dropped_claim(index, &recorded.entries[index]))
                    .collect(),
            })
        }
    }
}

/// Apply a claim map's edits to the transported record: replaced claims keep
/// their place, dropped ones leave, added ones follow, and every claim nobody
/// named is carried. Every listed claim has to be named, once.
fn layer_claims(
    module: &str,
    outcome: &TransportOutcome,
    affirmed: usize,
    edits: Vec<ClaimEdit>,
) -> Result<(Vec<Entry>, Vec<usize>)> {
    let recorded = outcome.record.entries.len();
    let mut named: BTreeMap<usize, Option<Entry>> = BTreeMap::new();
    let mut added: Vec<Entry> = Vec::new();
    let mut twice: BTreeSet<usize> = BTreeSet::new();
    for edit in edits {
        let (index, entry) = match edit {
            ClaimEdit::Replace(index, entry) => (index, Some(entry)),
            ClaimEdit::Drop(index) => (index, None),
            ClaimEdit::Add(entry) => {
                added.push(entry);
                continue;
            }
        };
        if named.insert(index, entry).is_some() {
            twice.insert(index);
        }
    }
    let out_of_range: Vec<usize> = named.keys().copied().filter(|i| *i >= recorded).collect();
    let left_out: Vec<usize> = outcome
        .refusals
        .iter()
        .map(|refusal| refusal.index)
        .filter(|index| !named.contains_key(index))
        .collect();
    if !twice.is_empty() || !out_of_range.is_empty() || !left_out.is_empty() {
        let twice: Vec<usize> = twice.into_iter().collect();
        let mut payload = refusal_payload(module, &outcome.refusals);
        payload["affirmedFromReferenceRecord"] = json!(affirmed);
        payload["claimsLeftOut"] = json!(left_out);
        payload["claimsNamedTwice"] = json!(twice);
        payload["claimsOutOfRange"] = json!(out_of_range);
        payload["recordedClaimCount"] = json!(recorded);
        return Err(crate::error::error_with(
            OutcomeCode::InvalidCandidate,
            format!(
                "the attribution update for module {module:?} names claims, so it must name every listed claim exactly once by an index below {recorded}: named twice {twice:?}, out of range {out_of_range:?}, listed and left out {left_out:?}"
            ),
            payload,
        ));
    }
    let mut entries = Vec::new();
    let mut dropped = Vec::new();
    for (index, entry) in outcome.record.entries.iter().enumerate() {
        match named.remove(&index) {
            Some(Some(replacement)) => entries.push(replacement),
            Some(None) => dropped.push(index),
            None => entries.push(entry.clone()),
        }
    }
    entries.extend(added);
    Ok((entries, dropped))
}

/// Transport the module's recorded attribution onto the staged bytes and the
/// pending prompt body, or `None` when nothing is recorded yet.
fn transport_for(
    workspace: &Path,
    store: &Store,
    target: &TargetDef,
    module: &str,
    prompt: &SourceModule,
    candidate: &Candidate,
) -> Result<Option<(Attribution, TransportOutcome)>> {
    let Some(state) = crate::porcelain::committed_state(store, &target.name, module)? else {
        return Ok(None);
    };
    let Some(recorded) = state.attribution.as_ref() else {
        return Ok(None);
    };
    if !crate::store_view::has_object(store, &recorded.record)
        || !crate::store_view::has_object(store, &recorded.prompt_hash)
    {
        return Ok(None);
    }
    let record_bytes = get_blob(store, &recorded.record)?;
    let Some(record) = attribution::parse(&String::from_utf8_lossy(&record_bytes)) else {
        return Ok(None);
    };
    let committed_body =
        String::from_utf8_lossy(&get_blob(store, &recorded.prompt_hash)?).into_owned();
    let committed_files: BTreeMap<String, String> = committed_output(store, &target.name, module)?
        .into_iter()
        .map(|(path, bytes)| (path, String::from_utf8_lossy(&bytes).into_owned()))
        .collect();
    let staged_files: BTreeMap<String, String> = candidate
        .files
        .iter()
        .map(|(path, bytes)| (path.clone(), String::from_utf8_lossy(bytes).into_owned()))
        .collect();
    let _ = workspace;
    let outcome = transport_attribution(
        &record,
        &TransportInputs {
            committed_body: &committed_body,
            pending_body: &prompt.normalized_body,
            committed_files: &committed_files,
            staged_files: &staged_files,
        },
    );
    Ok(Some((record, outcome)))
}

/// Affirm refused claims from the evidence a capture verb recorded.
///
/// A reference the verbs record carries the content hash of each endpoint's
/// post-edit bytes. When those hashes still match the staged bytes and the
/// pending body, the reference proves the current content is exactly what its
/// recorder wrote, so a claim landing in that region needs no hand-authored
/// affirmation: the record IS the affirmation. The claim keeps its recorded
/// coordinates, which the hashes prove are coordinates in these bytes.
///
/// Nothing here guesses. A reference whose hashes no longer match proves
/// nothing, affirms nothing, and its claim stays in the refusal list beside
/// every other.
fn self_affirm(
    outcome: TransportOutcome,
    staged_files: &BTreeMap<String, Vec<u8>>,
    pending_body: &str,
) -> (TransportOutcome, usize) {
    let body_lines = pending_body.lines().count() as u32;
    let mut evidence: BTreeMap<String, Vec<(u32, u32)>> = BTreeMap::new();
    for entry in &outcome.record.entries {
        let Some(file) = &entry.file else { continue };
        if !entry.self_affirming() {
            continue;
        }
        if !entry.hashes_match(staged_files.get(file).map(Vec::as_slice), pending_body) {
            continue;
        }
        evidence
            .entry(file.clone())
            .or_default()
            .push((entry.line_start, entry.line_end));
    }
    if evidence.is_empty() {
        return (outcome, 0);
    }

    let TransportOutcome { record, refusals } = outcome;
    let mut kept: Vec<crate::transport::ClaimRefusal> = Vec::new();
    let mut affirmed = 0usize;
    for refusal in refusals {
        let entry = &record.entries[refusal.index];
        let covered = entry
            .file
            .as_ref()
            .and_then(|file| evidence.get(file).map(|spans| (file.clone(), spans)))
            .map(|(file, spans)| {
                let lines = staged_files
                    .get(&file)
                    .map(|bytes| String::from_utf8_lossy(bytes).lines().count() as u32)
                    .unwrap_or(0);
                let in_bounds =
                    entry.whole_file || (entry.line_start >= 1 && entry.line_end <= lines);
                let prompt_in_bounds = entry.whole_prompt
                    || (entry.prompt_start >= 1 && entry.prompt_end <= body_lines);
                let overlaps = entry.whole_file
                    || spans
                        .iter()
                        .any(|(start, end)| entry.line_start <= *end && *start <= entry.line_end);
                in_bounds && prompt_in_bounds && overlaps
            })
            .unwrap_or(false);
        if covered {
            affirmed += 1;
            continue;
        }
        kept.push(refusal);
    }
    (
        TransportOutcome {
            record,
            refusals: kept,
        },
        affirmed,
    )
}

/// Layer affirmations over the transported remainder.
///
/// A map with one entry per listed claim affirms exactly those, in the order the
/// refusal listed them, and every carried claim is kept. A map covering the whole
/// record replaces it outright. Anything between is refused rather than guessed
/// at, because a partial map whose entries cannot be matched to claims is not an
/// affirmation of anything in particular.
fn layer_affirmations(
    module: &str,
    outcome: &TransportOutcome,
    supplied: &Attribution,
) -> Result<Attribution> {
    if outcome.complete() || supplied.entries.len() == outcome.record.entries.len() {
        return Ok(supplied.clone());
    }
    if supplied.entries.len() != outcome.refusals.len() {
        return Err(error(
            OutcomeCode::InvalidCandidate,
            format!(
                "the attribution update for module {module:?} carries {} entries, but the transport listed {} claims needing affirmation and the record holds {} in all; supply one entry per listed claim, in the order they were listed, or a complete map",
                supplied.entries.len(),
                outcome.refusals.len(),
                outcome.record.entries.len()
            ),
        ));
    }
    let mut layered = outcome.record.clone();
    for (affirmation, refusal) in supplied.entries.iter().zip(outcome.refusals.iter()) {
        layered.entries[refusal.index] = affirmation.clone();
    }
    Ok(layered)
}

/// Read a supplied `--attribution` map, answering a bad one with the whole
/// contract rather than a bare "not parseable".
///
/// The first refusal is the only one the author gets before they go rewrite the
/// file, so it carries every field, the closed vocabularies, and one complete
/// valid example. This is the same law the `--ref` payload already follows.
/// A map that fails mid-parse, or parses into no entries at all, is refused
/// naming the exact line and the construct that stopped the reader, beside the
/// full contract. A bare count of zero would describe the reader's outcome
/// rather than the author's document.
fn parse_map(bytes: &[u8]) -> Result<SuppliedMap> {
    let bad = |why: String, located: Option<&attribution::MapParseError>| {
        crate::error::error_with(
            OutcomeCode::InvalidCandidate,
            why,
            json!({
                "mapContract": attribution::map_contract(),
                "stoppedAt": match located {
                    Some(err) => json!({
                        "construct": err.construct,
                        "detail": err.detail,
                        "line": err.line,
                    }),
                    None => Value::Null,
                },
            }),
        )
    };
    let text = std::str::from_utf8(bytes).map_err(|_| {
        bad(
            "the --attribution file is not valid UTF-8".to_string(),
            None,
        )
    })?;
    let parsed = attribution::parse_supplied(text).map_err(|err| {
        bad(
            format!(
                "the --attribution file stopped being readable at line {}, reading a {}: {}",
                err.line, err.construct, err.detail
            ),
            Some(&err),
        )
    })?;
    let (module, target) = match &parsed {
        SuppliedMap::Entries(map) => (&map.module, &map.target),
        SuppliedMap::Claims { module, target, .. } => (module, target),
    };
    if module.is_empty() || target.is_empty() {
        return Err(bad(
            "the --attribution file names no module or no target".to_string(),
            None,
        ));
    }
    Ok(parsed)
}

/// Every staged record currently sitting in the staging directory, workspace
/// relative, with the module and target each one names.
///
/// This is a plain directory read: staged records are disposable litter by the
/// git-state law, so what is there is the whole truth and nothing indexes them.
pub fn staged_records(workspace: &Path) -> Result<Vec<StagedRecord>> {
    let dir = workspace.join(STAGING_DIR);
    let mut out: Vec<StagedRecord> = Vec::new();
    let listing = match std::fs::read_dir(&dir) {
        Ok(listing) => listing,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(disk::io(&dir, &e)),
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in listing {
        let entry = entry.map_err(|e| disk::io(&dir, &e))?;
        if entry.path().join("record.json").is_file() {
            paths.push(entry.path());
        }
    }
    paths.sort();
    for path in paths {
        let bytes = std::fs::read(path.join("record.json"))
            .map_err(|e| disk::io(&path.join("record.json"), &e))?;
        let meta: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        out.push(StagedRecord {
            module: meta["module"].as_str().unwrap_or_default().to_string(),
            target: meta["target"].as_str().unwrap_or("rust").to_string(),
            relative: display_path(workspace, &path),
            path,
        });
    }
    Ok(out)
}

/// One staged record as the staging directory holds it.
#[derive(Debug, Clone)]
pub struct StagedRecord {
    pub module: String,
    pub target: String,
    /// The workspace-relative spelling, which is what `--staged` accepts.
    pub relative: String,
    pub path: PathBuf,
}

/// `napl commit` with no arguments: install every staged record in dependency
/// wave order, one outcome reported per record.
///
/// A multi-module add followed by a bare commit is one command each. The
/// sequencing and the retry the decision table already defines belong to the
/// tool, so nobody hand-loops over records in wave order and gets it subtly
/// wrong. Each record still goes through exactly the same guarded transaction
/// `--staged` runs, and each reports its own outcome whatever the others did.
/// A record refused because the store moved under it is answered with the
/// command that drops it, spelled with the `--workspace` the caller gave.
pub fn commit_all(workspace: &Path, named: Option<&str>) -> Result<(Value, i32)> {
    let records = staged_records(workspace)?;
    let ordered = in_wave_order(workspace, records)?;
    let mut outcomes: Vec<Value> = Vec::new();
    let mut exit_code = 0;
    let mut head_moved = false;
    for record in &ordered {
        let mut report = commit_staged(workspace, &record.path);
        let mut retried = false;
        if head_moved
            && retryable_against_a_moved_head(report.outcome)
            && rederive_against_head(workspace, record).is_ok()
        {
            retried = true;
            report = commit_staged(workspace, &record.path);
        }
        if report.outcome != OutcomeCode::Success && exit_code == 0 {
            exit_code = crate::error::outcome_exit_code(report.outcome);
        }
        if report.outcome == OutcomeCode::Success {
            head_moved = true;
        }
        let stale = refused_as_stale(&report);
        let mut entry = json!({
            "module": record.module,
            "outcome": report.payload["outcome"].clone(),
            "record": record.relative,
            "report": report.payload,
            "retried": retried,
            "target": record.target,
        });
        if stale {
            entry["dropCommand"] = json!(drop_command(&record.relative, named));
        }
        outcomes.push(entry);
    }
    let mut payload = json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "installed": outcomes.len() as u64,
        "order": ordered
            .iter()
            .map(|record| json!(record.module))
            .collect::<Vec<Value>>(),
        "outcomes": outcomes,
    });
    if ordered.is_empty() {
        let drifted = drifted_modules(workspace)?;
        let docs_drifted = docs_drifted_prompts(workspace)?;
        if let Some(object) = payload.as_object_mut() {
            object.insert("stagedRecords".to_string(), json!(0));
            object.insert(
                "detail".to_string(),
                json!(match (drifted.is_empty(), docs_drifted.is_empty()) {
                    (true, true) => "zero records were staged and no module carries working-tree drift, so there was nothing to install".to_string(),
                    (true, false) => format!(
                        "zero records were staged; {} prompt(s) carry docs-only drift and are listed with the exact `napl add <prompt-path>` that would record each",
                        docs_drifted.len()
                    ),
                    (false, true) => format!(
                        "zero records were staged; {} module(s) carry working-tree drift and are listed with the exact `napl add` invocation that would stage each",
                        drifted.len()
                    ),
                    (false, false) => format!(
                        "zero records were staged; {} module(s) carry working-tree drift and {} prompt(s) carry docs-only drift, each listed with the exact `napl add` invocation that would record it",
                        drifted.len(),
                        docs_drifted.len()
                    ),
                }),
            );
            object.insert("docsDriftedPrompts".to_string(), Value::Array(docs_drifted));
            object.insert("driftedModules".to_string(), Value::Array(drifted));
        }
    }
    if let Some(object) = payload.as_object_mut() {
        match crate::proposals::pending_view(workspace) {
            Ok(pending) => object.insert("pendingProposals".to_string(), pending),
            Err(err) => object.insert(
                "pendingProposalsRefused".to_string(),
                Value::String(err.detail),
            ),
        };
    }
    Ok((payload, exit_code))
}

/// Whether a refusal says the record was staged against a store that has moved
/// since: its identities no longer stand, or another module holds a file of it.
fn refused_as_stale(report: &CommitReport) -> bool {
    let moved = [
        OutcomeCode::StaleInput,
        OutcomeCode::BaseOutputChanged,
        OutcomeCode::WriteConflict,
        OutcomeCode::InvalidReceipt,
    ]
    .map(crate::error::outcome_slug);
    report.payload["outcome"]
        .as_str()
        .is_some_and(|outcome| moved.contains(&outcome))
        || report.payload.get("heldPaths").is_some()
}

/// The command that drops one staged record.
fn drop_command(record: &str, named: Option<&str>) -> String {
    let workspace = named.map_or_else(String::new, |dir| {
        format!(" --workspace {}", shell_word(dir))
    });
    format!(
        "napl commit --staged {} --drop{workspace}",
        shell_word(record)
    )
}

/// Discard one staged record, whatever it holds. Nothing else in the store, the
/// staging area or the working tree moves.
pub fn drop_staged(workspace: &Path, record: &Path) -> Result<Value> {
    let staging = workspace.join(STAGING_DIR);
    let named = record_directory(record)?;
    let found = named.canonicalize().map_err(|e| disk::io(&named, &e))?;
    let inside = staging.canonicalize().ok();
    let (true, Some(name)) = (found.parent() == inside.as_deref(), found.file_name()) else {
        return Err(error(
            OutcomeCode::InvalidReceipt,
            format!("no staged record at {}", record.display()),
        ));
    };
    let dir = staging.join(name);
    let meta = record_meta(&dir)?;
    sweep_record(workspace, &dir)?;
    Ok(json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "dropped": display_path(workspace, &dir),
        "module": meta["module"],
        "outcome": "success",
        "target": meta["target"],
    }))
}

/// Every module whose committed output the working tree has moved away from,
/// beside the exact `napl add` invocation that stages it.
///
/// This is the same drift `status` and `diff` report, read straight off the
/// committed output trees, so the empty bare commit can never disagree with the
/// query surface about what is waiting.
fn drifted_modules(workspace: &Path) -> Result<Vec<Value>> {
    let store = disk::open(workspace);
    let Some(head) = store.head()? else {
        return Ok(Vec::new());
    };
    let mut listed: Vec<Value> = Vec::new();
    for ((target, module), state_hash) in snapshot_states(&store, &head)? {
        let state = read_module_state(&store, &state_hash)?;
        if !crate::store_view::has_object(&store, &state.output_tree) {
            continue;
        }
        let mut paths: Vec<String> = Vec::new();
        for (path, (blob, _mode)) in flatten_tree(&store, &state.output_tree)? {
            let bytes = std::fs::read(workspace.join(&path)).ok();
            if attribution::code_drifted(Some(blob.as_str()), bytes.as_deref()) {
                paths.push(path);
            }
        }
        if paths.is_empty() {
            continue;
        }
        listed.push(json!({
            "addCommand": format!("napl add --module {module}"),
            "driftedPaths": paths,
            "module": module,
            "target": target,
        }));
    }
    listed.extend(crate::kinds::awaiting_landing(
        workspace,
        &store,
        &snapshot_states(&store, &head)?,
    )?);
    Ok(listed)
}

/// Every module whose prompt carries docs-only drift, keyed by `(target,
/// module)`.
///
/// One reader answers this question for everybody: the empty-commit teacher, so
/// it names the work that is waiting, and `status`, so a clean status and a
/// silent teacher can never disagree about whether anything is waiting. A prompt
/// whose drift reaches the frontmatter or the semantic body is not docs drift and
/// is not here: that module reads as source-changed everywhere else, and naming
/// the docs door beside it would teach the invocation that refuses.
pub fn docs_drift(workspace: &Path) -> Result<BTreeSet<(String, String)>> {
    let store = disk::open(workspace);
    let mut out: BTreeSet<(String, String)> = BTreeSet::new();
    if store.head()?.is_none() {
        return Ok(out);
    }
    let staged = staged_prompts(workspace)?;
    for source in discover_sources(workspace)? {
        let written = std::fs::read(workspace.join(&source.path)).ok();
        for target in &source.targets {
            if staged.get(&(target.clone(), source.module.clone())) == written.as_ref() {
                continue;
            }
            if matches!(
                prompt_drift(&store, target, &source),
                Ok((PromptDrift::DocsOnly, _))
            ) {
                out.insert((target.clone(), source.module.clone()));
            }
        }
    }
    Ok(out)
}

/// The prompt bytes every staged record carries, keyed by `(target, module)`.
///
/// Both kinds of record carry one: a docs record is the prompt, and a module
/// record captured it at add time.
fn staged_prompts(workspace: &Path) -> Result<BTreeMap<(String, String), Vec<u8>>> {
    let mut out: BTreeMap<(String, String), Vec<u8>> = BTreeMap::new();
    for record in staged_records(workspace)? {
        let Ok(bytes) = std::fs::read(record.path.join(DOCS_PROMPT_FILE)) else {
            continue;
        };
        out.insert((record.target.clone(), record.module.clone()), bytes);
    }
    Ok(out)
}

/// The docs-drifted prompts the empty-commit teacher names, one entry per prompt
/// file beside the `napl add <prompt-path>` that records it.
///
/// A module declaring several targets is one prompt file and one invocation, so
/// it is listed once with the targets it drifted for rather than once per target
/// with the same command repeated.
fn docs_drifted_prompts(workspace: &Path) -> Result<Vec<Value>> {
    let drifted = docs_drift(workspace)?;
    let mut by_path: BTreeMap<String, (String, BTreeSet<String>)> = BTreeMap::new();
    for source in discover_sources(workspace)? {
        for (target, module) in &drifted {
            if module != &source.module {
                continue;
            }
            by_path
                .entry(source.path.clone())
                .or_insert_with(|| (source.module.clone(), BTreeSet::new()))
                .1
                .insert(target.clone());
        }
    }
    Ok(by_path
        .into_iter()
        .map(|(path, (module, targets))| {
            json!({
                "addCommand": format!("napl add {path}"),
                "module": module,
                "promptPath": path,
                "targets": targets.into_iter().collect::<Vec<String>>(),
            })
        })
        .collect())
}

/// The two outcomes an earlier record in the same invocation can cause: the
/// head moved under this record, and moving it is what this invocation did.
///
/// `base-output-changed` is deliberately not here. It says the module's *own*
/// committed output moved, which no other module's commit can do, so it is a
/// genuine report to the caller rather than self-inflicted sequencing.
fn retryable_against_a_moved_head(outcome: OutcomeCode) -> bool {
    matches!(
        outcome,
        OutcomeCode::WriteConflict | OutcomeCode::StaleInput
    )
}

/// Re-derive a staged record against the current head, in place, only while the
/// module's own committed state is the one the staged receipt names: a newer
/// recording of the module is never replaced by an older candidate.
///
/// The record's ingested candidate bytes are the immutable truth of what was
/// staged, whichever of the three sources produced them, so re-running the add
/// pipeline over them is exactly re-running add: the receipt is re-drafted
/// against the head that just moved, the attribution transport is recomputed,
/// and the resolved map already in the record rides back in as affirmations.
/// The record directory is keyed by the candidate tree hash, which the bytes did
/// not change, so the record rewrites itself at the same path.
fn rederive_against_head(workspace: &Path, record: &StagedRecord) -> Result<()> {
    let (receipt_path, candidate_dir, attribution_path, mode, hand_over) = resolve(&record.path)?;
    let read = || std::fs::read(&receipt_path).map_err(|e| disk::io(&receipt_path, &e));
    let staged = read()?;
    let named = parse_receipt(&staged)?.base_state_key;
    let moved = || {
        error(
            OutcomeCode::BaseOutputChanged,
            format!(
                "module {:?} was recorded again after this record was staged",
                record.module
            ),
        )
    };
    let store = disk::open(workspace);
    let states = head_states(&store, store.head()?.as_deref())?;
    let target = builtin_target(&record.target)?;
    if state_of(&store, &states, &target, &record.module)?.1 != named {
        return Err(moved());
    }
    add(
        workspace,
        &record.target,
        &record.module,
        &AddSource::CandidateDir(candidate_dir),
        attribution_path.as_deref(),
        None,
        mode == AttributionMode::Escape,
        false,
        &Take::Held(hand_over),
    )?;
    if parse_receipt(&read()?)?.base_state_key != named {
        write_file(&receipt_path, &staged)?;
        return Err(moved());
    }
    Ok(())
}

/// Remove one staged record directory.
pub(crate) fn sweep_record(workspace: &Path, record: &Path) -> Result<()> {
    let dir = if record.join("record.json").is_file() {
        record.to_path_buf()
    } else if record.file_name().and_then(|n| n.to_str()) == Some("record.json") {
        match record.parent() {
            Some(parent) => parent.to_path_buf(),
            None => return Ok(()),
        }
    } else {
        return Ok(());
    };
    if !dir.starts_with(workspace.join(STAGING_DIR)) {
        return Ok(());
    }
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(disk::io(&dir, &e)),
    }
}

/// Sort staged records into dependency wave order, the order commit installs in.
///
/// A module the graph does not place sorts after every placed one rather than
/// blocking the whole batch: its own commit will say what is wrong with it, and
/// refusing to sequence is not the same as refusing to install. A spec module
/// installs before everything else, so a module that satisfies one of its sections
/// lands against the text committed with it.
fn in_wave_order(workspace: &Path, records: Vec<StagedRecord>) -> Result<Vec<StagedRecord>> {
    let sources = discover_sources(workspace)?;
    let mut keyed: Vec<(usize, String, StagedRecord)> = Vec::new();
    for record in records {
        let wave = if record.target == ModuleKind::Spec.as_str() {
            0
        } else {
            crate::compile::graph_for(&sources, &record.target)
                .ok()
                .and_then(|graph| crate::graph::topological_levels(&graph).ok())
                .and_then(|levels| levels.get(&record.module).copied())
                .map_or(usize::MAX, |level| level + 1)
        };
        keyed.push((wave, record.relative.clone(), record));
    }
    keyed.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    Ok(keyed.into_iter().map(|(_, _, record)| record).collect())
}

/// Install what add staged: read the staged record and run the one guarded
/// commit over the immutable staged copy.
///
/// A record that installs is swept. It has become history, and leaving it in the
/// staging directory would make the next bare commit re-attempt an installed
/// transition against a head that has already moved past it. Nobody should ever
/// hand-edit `.napl` to be rid of one, and nobody should have to.
pub fn commit_staged(workspace: &Path, record: &Path) -> CommitReport {
    if let Err(err) = check_staged_names(workspace, record) {
        return CommitReport {
            outcome: err.code,
            payload: error_payload(&err, false, false),
        };
    }
    let report = match record_kind(record) {
        Ok(Some(kind)) if kind == DOCS_RECORD => crate::commit::commit_docs(workspace, record),
        Ok(Some(kind)) if kind == crate::kinds::LANDING_RECORD => {
            crate::kinds::commit_record(workspace, record)
        }
        Ok(_) => match resolve(record) {
            Ok((receipt_path, candidate_dir, attribution_path, mode, hand_over)) => {
                let staged_prompt = candidate_dir
                    .parent()
                    .map(|dir| dir.join(DOCS_PROMPT_FILE))
                    .filter(|path| path.is_file());
                commit_judged(
                    workspace,
                    &receipt_path,
                    &candidate_dir,
                    attribution_path.as_deref(),
                    mode,
                    staged_prompt.as_deref(),
                    &hand_over,
                    None,
                )
            }
            Err(err) => CommitReport {
                outcome: err.code,
                payload: error_payload(&err, false, false),
            },
        },
        Err(err) => CommitReport {
            outcome: err.code,
            payload: error_payload(&err, false, false),
        },
    };
    if report.outcome == OutcomeCode::Success {
        if let Err(err) = sweep_record(workspace, record) {
            return CommitReport {
                outcome: err.code,
                payload: error_payload(&err, true, true),
            };
        }
    }
    report
}

/// The directory a `--staged` argument names, whether the caller spelled the
/// directory or the `record.json` inside it.
pub fn record_directory(record: &Path) -> Result<PathBuf> {
    if record.join("record.json").is_file() {
        Ok(record.to_path_buf())
    } else if record.file_name().and_then(|n| n.to_str()) == Some("record.json") {
        Ok(record
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")))
    } else {
        Err(error(
            OutcomeCode::InvalidReceipt,
            format!("no staged record at {}", record.display()),
        ))
    }
}

/// The metadata a staged record declares.
pub fn record_meta(record_dir: &Path) -> Result<Value> {
    let bytes = std::fs::read(record_dir.join("record.json"))
        .map_err(|e| disk::io(&record_dir.join("record.json"), &e))?;
    serde_json::from_slice(&bytes).map_err(|e| {
        error(
            OutcomeCode::InvalidReceipt,
            format!("staged record is not JSON: {e}"),
        )
    })
}

/// The `kind` a staged record declares. An ordinary candidate record declares
/// none, so a record written before docs records existed reads as `None`.
fn record_kind(record: &Path) -> Result<Option<String>> {
    let dir = record_directory(record)?;
    Ok(record_meta(&dir)?["kind"].as_str().map(str::to_string))
}

/// The receipt, candidate, claim map, attribution mode and hand-over of one
/// staged record.
type Resolution = (PathBuf, PathBuf, Option<PathBuf>, AttributionMode, HandOver);

fn resolve(record: &Path) -> Result<Resolution> {
    let record_dir = record_directory(record)?;
    let meta = record_meta(&record_dir)?;
    let no_verify = meta["noVerify"].as_bool().unwrap_or(false);
    let mode = match meta["mode"].as_str() {
        Some("pre-proven") => AttributionMode::PreProven,
        Some("escape") => AttributionMode::Escape,
        Some("prove") => AttributionMode::Prove,
        _ if no_verify => AttributionMode::Escape,
        _ => AttributionMode::Prove,
    };
    let attribution_path = if meta["attribution"].as_bool().unwrap_or(false) {
        Some(record_dir.join("attribution.yaml"))
    } else {
        None
    };
    Ok((
        record_dir.join("receipt.json"),
        record_dir.join("candidate"),
        attribution_path,
        mode,
        HandOver::read(&meta["take"]),
    ))
}

pub(crate) fn display_path(workspace: &Path, path: &Path) -> String {
    path.strip_prefix(workspace)
        .map(|rest| rest.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.to_string_lossy().into_owned())
}
